//! The `af` binary: thin CLI over the agentflow library.

use agentflow::campaign;
use agentflow::config::{self, Settings};
use agentflow::run::{self, RunOptions};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
af — parallel LLM task execution on isolated git worktrees

USAGE:
  af run       [--once] [--dry-run] [--allow-dirty-base] [--worker NAME] [--task ID] [--poll SECS] [--tasks FILE] [--workers FILE]
  af status    [--json]
  af api       status [--json] | results --task ID
  af attach    ID
  af cost      [--task ID] [--last] [--since DATE|UNIX_TS] [--export PATH|-]
  af evidence  --task ID [--out PATH]
  af decisions decision-layer report: per question bands, top answers, realized outcomes
  af clean     [--dry-run] [--all]
  af stop      [--campaign NAME]  signal the running orchestrator and request a drain
  af resume    resume an interrupted run (alias for `af run`)
  af recover   --task ID [--attempt N] [--dry-run]
  af validate  [--worker NAME] [--tasks FILE] [--workers FILE]
  af remote-work  (host side of a `host` worker - runs the agent loop here, prompt
                 on stdin, pushes the attempt branch to the exchange remote)
  af campaign  new <name> [--repos FILE] | ls [--json] | rm <name> [--force]
               | migrate <state-dir> [--name <name>]
               (campaign home: $XDG_DATA_HOME/agentflow/campaigns/<name>/,
                state:      $XDG_STATE_HOME/agentflow/campaigns/<name>/)
  af --help | --version

COST REPORT WINDOWS (af cost):
  --last                aggregate only the most recent receipt per task:
                        the one with the greatest ts, ties broken by the
                        greater attempt number — retries are not
                        double-counted. ATTEMPTS is 1 per task.
  --since DATE|UNIX_TS  aggregate only receipts with ts >= the instant;
                        DATE is YYYY-MM-DD (UTC midnight) or a bare unix
                        timestamp. Applied before --last, so
                        `--last --since D` = the latest attempt per task
                        since D.
  --export PATH|-       write the selected receipts as schema-v1 JSON
                        Lines (exactly one JSON object per line, in a
                        pinned key order) to PATH instead of printing the
                        report; PATH is replaced atomically, `-` writes
                        the records to standard output and the summary
                        line to standard error.
  The windows compose with each other and with --task ID (which narrows
  the table rows); the TOTAL line and the per-worker trust block are
  always computed over the selected receipts only. Plain `af cost`
  totals every attempt of every task.

ENV: AF_REPO_DIR, AF_STATE_DIR, AF_MAX_PARALLEL, AF_BRANCH_PREFIX, AF_POLL,
     AF_GATE_ENV, AF_TASKS_JSON, AF_WORKERS_JSON, AF_AGENT_TIMEOUT_S
     (legacy TF_* names still work but are deprecated; use AF_*)
     AF_STATE_DIR unset → $XDG_STATE_HOME/agentflow/<repo-basename>/
     (XDG_STATE_HOME unset → ~/.local/state); an explicit AF_STATE_DIR is
     honored exactly as given.";

#[derive(Debug)]
struct Args {
    cmd: String,
    once: bool,
    dry_run: bool,
    /// `af clean --all`: sweep finished campaign state dirs + stale
    /// `/tmp/<campaign>-launch.pid` files on top of the orphan sweep.
    all: bool,
    detach: bool,
    worker: Option<String>,
    task: Option<String>,
    poll: Option<u64>,
    /// `--no-director`: never consult the director this run.
    no_director: bool,
    json: bool,
    tasks_file: Option<PathBuf>,
    workers_file: Option<PathBuf>,
    repos_file: Option<PathBuf>,
    last: bool,
    since: Option<u64>,
    /// `af cost --export PATH|-`: write the selected receipts as schema-v1
    /// JSON Lines to PATH instead of printing the text report. `-` writes
    /// the records to standard output.
    export: Option<PathBuf>,
    /// `af evidence --task ID --out PATH`: write the evidence pack to PATH
    /// (replaced atomically) instead of printing it to standard output.
    out: Option<PathBuf>,
    /// `--allow-dirty-base`: relax the launch preflight's dirty-merge-target
    /// hard error to a warning (dispatch parks on merge, as it did before the
    /// preflight existed).
    allow_dirty_base: bool,
    attempt: Option<u32>,
    /// `af campaign rm --force`: skip the confirmation prompt.
    force: bool,
    /// `af campaign migrate --name NAME`.
    name: Option<String>,
    /// `af stop --campaign NAME`: write the stop flag (and signal the pid)
    /// in the NAMED campaign's pinned state dir. Without it, `af stop` keys
    /// the state dir off the operator's shell env — which does not carry the
    /// launcher's AF_STATE_DIR, so the flag landed where no running af polled
    /// (incident 2026-12-14: the campaign drained only after the flag was
    /// hand-touched into the real state dir).
    campaign: Option<String>,
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut a = Args {
        cmd: String::new(),
        once: false,
        dry_run: false,
        all: false,
        detach: false,
        worker: None,
        task: None,
        poll: None,
        no_director: false,
        json: false,
        tasks_file: None,
        workers_file: None,
        repos_file: None,
        last: false,
        since: None,
        export: None,
        out: None,
        allow_dirty_base: false,
        attempt: None,
        force: false,
        name: None,
        campaign: None,
    };
    let mut it = argv.iter();
    a.cmd = it.next().cloned().unwrap_or_default();
    // `resume` is an alias for `run` (P1.8): an explicit "continue from
    // where we left off" entry point. `af run` already resumes stale tasks
    // via the startup heal, but `resume` makes the intent unambiguous.
    if a.cmd == "resume" {
        a.cmd = "run".to_string();
    }
    // `api` collapses into its subcommand: "status" | "results"
    if a.cmd == "api" {
        let sub = it
            .next()
            .ok_or("af api requires a subcommand: status | results")?;
        a.cmd = format!("api-{sub}");
    }
    // `campaign` collapses the same way: new | ls | rm | migrate. The
    // subcommand's positional (name / state dir) lands in `task` via the
    // bare-positional arm below, like `af attach <id>`.
    if a.cmd == "campaign" {
        let sub = it
            .next()
            .ok_or("af campaign requires a subcommand: new | ls | rm | migrate")?;
        if !matches!(sub.as_str(), "new" | "ls" | "rm" | "migrate") {
            return Err(format!("unknown af campaign subcommand: {sub}"));
        }
        a.cmd = format!("campaign-{sub}");
    }
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--once" => a.once = true,
            "--dry-run" => a.dry_run = true,
            "--all" => a.all = true,
            "--no-director" => a.no_director = true,
            "--detach" => a.detach = true,
            "--json" => a.json = true,
            "--worker" => a.worker = Some(it.next().ok_or("--worker needs a value")?.clone()),
            "--task" => a.task = Some(it.next().ok_or("--task needs a value")?.clone()),
            "--campaign" => a.campaign = Some(it.next().ok_or("--campaign needs a value")?.clone()),
            "--poll" => {
                a.poll = Some(
                    it.next()
                        .ok_or("--poll needs a value")?
                        .parse()
                        .map_err(|_| "--poll must be an integer")?,
                )
            }
            "--tasks" => {
                a.tasks_file = Some(PathBuf::from(it.next().ok_or("--tasks needs a value")?))
            }
            "--workers" => {
                a.workers_file = Some(PathBuf::from(it.next().ok_or("--workers needs a value")?))
            }
            "--repos" => {
                a.repos_file = Some(PathBuf::from(it.next().ok_or("--repos needs a value")?))
            }
            "--last" => a.last = true,
            "--export" => {
                a.export = Some(PathBuf::from(it.next().ok_or("--export needs a value")?))
            }
            "--out" => a.out = Some(PathBuf::from(it.next().ok_or("--out needs a value")?)),
            "--allow-dirty-base" => a.allow_dirty_base = true,
            "--force" => a.force = true,
            "--name" => a.name = Some(it.next().ok_or("--name needs a value")?.clone()),
            "--attempt" => {
                a.attempt = Some(
                    it.next()
                        .ok_or("--attempt needs a value")?
                        .parse()
                        .map_err(|_| "--attempt must be an integer")?,
                )
            }
            "--since" => {
                let v = it.next().ok_or("--since needs a value")?;
                a.since = Some(run::parse_since(v).map_err(|e| format!("--since: {e}"))?);
            }
            other if other.starts_with('-') => return Err(format!("unknown flag: {other}")),
            other => {
                // bare positional (e.g. `af attach <id>`)
                if a.task.is_none() {
                    a.task = Some(other.to_string());
                } else {
                    return Err(format!("unexpected argument: {other}"));
                }
            }
        }
    }
    Ok(a)
}

/// Crash log (feedback §6.3): a panic in the run loop appends one line to
/// `<state dir>/crash.log` — timestamp, thread, message, location — so an
/// unattended death is diagnosable afterwards. Chains to the default hook:
/// the panic's stderr output is preserved verbatim. Installed only for
/// commands that operate on a state dir (`af run`).
fn install_crash_log(state_dir: &std::path::Path) {
    use std::sync::OnceLock;
    static CRASH_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    if CRASH_DIR.set(state_dir.to_path_buf()).is_err() {
        return; // already installed for this process
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        if let Some(dir) = CRASH_DIR.get() {
            let location = info
                .location()
                .map(|l| l.to_string())
                .unwrap_or_else(|| "?".into());
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".into());
            let line = format!(
                "{} panic thread={:?} at {location}: {msg}\n",
                agentflow::state::now_ts(),
                std::thread::current().name().unwrap_or("<unnamed>"),
            );
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("crash.log"))
                .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        }
    }));
}

fn load_cfg(args: &Args) -> Result<(config::Config, Settings), String> {
    load_cfg_inner(args, false)
}

fn load_cfg_status(args: &Args) -> Result<(config::Config, Settings), String> {
    load_cfg_inner(args, true)
}

fn load_cfg_inner(
    args: &Args,
    allow_missing_tasks: bool,
) -> Result<(config::Config, Settings), String> {
    let mut st = Settings::from_env();
    let tasks = args
        .tasks_file
        .clone()
        .unwrap_or_else(|| st.tasks_file.clone());
    let workers = args
        .workers_file
        .clone()
        .unwrap_or_else(|| st.workers_file.clone());
    // Dogfood-r1 operator finding: run/loop.rs's hot-reload mtime gate and
    // the af-run.meta writer watch `st.tasks_file`/`st.workers_file`. A run
    // started as `af run --tasks <campaign>/tasks.json` left them at the
    // env/meta/default resolution (often the nonexistent `config/tasks.json`),
    // so `cfg_files_mtime()` silently stat-failed and hot-reload never fired
    // for the whole run (0 reloads in 13 h, no warning). The CLI flags must
    // win in Settings exactly as they already win for the initial load above.
    if let Some(t) = &args.tasks_file {
        st.tasks_file = t.clone();
    }
    if let Some(w) = &args.workers_file {
        st.workers_file = w.clone();
    }
    // §6.1: status does not need workers; if the workers file is missing,
    // fall back to an empty worker list so the operator can still inspect.
    // GitHub #4: remember that the `_status` worker is af's own scaffolding,
    // so its validation warnings (no cost basis) can be dropped below — they
    // describe the display config, not the campaign.
    let synth_workers = allow_missing_tasks && !workers.exists();
    let workers = if synth_workers {
        let tmp = st.state_dir.join(".status-workers.json");
        // A first inspection may not have a state dir yet (fresh checkout,
        // real tasks file, no workers file): create it so the fallback file
        // below actually lands instead of failing the load silently.
        let _ = std::fs::create_dir_all(&st.state_dir);
        let _ = std::fs::write(
            &tmp,
            r#"{"defaults":{},"workers":[{"name":"_status","provider":"x","model":"x","enabled":true,"cli":"builtin","api_base":"http://localhost"}]}"#,
        );
        tmp
    } else {
        workers
    };
    // Multi-repo (ADR-11): --repos > AF_REPOS_JSON > <tasks dir>/repos.json;
    // missing file = single-repo mode.
    let repos_override = args
        .repos_file
        .clone()
        .or_else(|| config::af_var("AF_REPOS_JSON").map(PathBuf::from));
    // §6.1: `af status` should render from the state dir without requiring a
    // tasks file. When the tasks file is missing, fall back to the task IDs
    // recorded in run-state.json so the operator can inspect a running
    // campaign without supplying AF_TASKS_JSON.
    let mut synth_tasks = false;
    let cfg = if allow_missing_tasks && !tasks.exists() {
        let rs_path = st.state_dir.join("run-state.json");
        if let Ok(body) = std::fs::read_to_string(&rs_path) {
            let map: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let mut ids: Vec<String> = map
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            ids.sort();
            // Build a minimal config with empty workers (status doesn't need
            // them) and one task per recorded id.
            let tasks_json = serde_json::json!({
                "tasks": ids.iter().map(|id| serde_json::json!({"id": id, "title": id})).collect::<Vec<_>>()
            });
            let tmp = st.state_dir.join(".status-tasks.json");
            let _ = std::fs::write(&tmp, tasks_json.to_string());
            let cfg = config::load_full(&tmp, &workers, repos_override)?;
            let _ = std::fs::remove_file(&tmp);
            let _ = std::fs::remove_file(st.state_dir.join(".status-workers.json"));
            synth_tasks = true;
            cfg
        } else {
            config::load_full(&tasks, &workers, repos_override)?
        }
    } else {
        config::load_full(&tasks, &workers, repos_override)?
    };
    let repo_warns = cfg.repo_warnings(&st.repo_dir);
    let mut cfg = cfg;
    // GitHub #4: a status run without a tasks/workers file displays a config
    // af synthesized itself — every warning it validates into existence ("no
    // acceptance gate" per synthetic task, "_status has no cost basis") is
    // noise about af's own scaffolding, not a campaign defect. Drop those;
    // warnings about the repository (real repo names) still print.
    if synth_tasks {
        cfg.warnings.clear();
    } else if synth_workers {
        cfg.warnings.retain(|w| !w.contains("_status"));
    }
    cfg.warnings.extend(repo_warns);
    for w in &cfg.warnings {
        eprintln!("warning: {w}");
    }
    Ok((cfg, st))
}

fn is_status_candidate(cmd: &str) -> bool {
    matches!(cmd, "status" | "api-status" | "run")
}

/// `af campaign new|ls|rm|migrate` — thin CLI over [`campaign`]. Exit 0 on
/// success, 1 with a one-line reason otherwise; no partial writes on failure
/// (the library guarantees that).
fn campaign_cmd(args: &Args) -> Result<String, String> {
    let lookup = |k: &str| std::env::var(k).ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    // Interactive confirmation (y/N on stderr + stdin); `--force` skips it.
    let confirm = |question: &str| -> bool {
        eprint!("{question} [y/N] ");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).is_ok() && line.trim().eq_ignore_ascii_case("y")
    };
    campaign_cmd_in(args, &lookup, &cwd, &confirm)
}

/// The body of `campaign_cmd` over injected env, cwd and confirmation — the
/// unit tests drive every branch without touching process-global state.
fn campaign_cmd_in(
    args: &Args,
    lookup: &dyn Fn(&str) -> Option<String>,
    cwd: &Path,
    confirm: &dyn Fn(&str) -> bool,
) -> Result<String, String> {
    let positional = || -> Result<String, String> {
        args.task.clone().ok_or_else(|| {
            format!(
                "af campaign {} requires a <name> / <state-dir> positional",
                args.cmd.trim_start_matches("campaign-")
            )
        })
    };
    match args.cmd.as_str() {
        "campaign-new" => {
            let name = positional()?;
            let repos = args.repos_file.clone();
            campaign::new(&name, repos.as_deref(), lookup, cwd)
                .map(|p| format!("created {}\n  state dir: {}\n  next: edit tasks.json + workers.json, then ./launch.sh --dry-run", p.home.display(), p.state_dir.display()))
        }
        "campaign-ls" => {
            let rows = campaign::ls(lookup)?;
            if args.json {
                Ok(serde_json::to_string_pretty(&rows).unwrap_or_else(|e| e.to_string()))
            } else if rows.is_empty() {
                Ok(format!(
                    "no campaigns (homes live under {})",
                    campaign::campaigns_root(lookup).display()
                ))
            } else {
                let mut s = String::new();
                for r in &rows {
                    s.push_str(&format!(
                        "{:<24} {:>3} task{}  last activity {}\n",
                        r.name,
                        r.tasks,
                        if r.tasks == 1 { "" } else { "s" },
                        r.last_activity
                    ));
                }
                Ok(s)
            }
        }
        "campaign-rm" => {
            let name = positional()?;
            // Confirmation is the CLI's job (the library never prompts).
            if !args.force && !confirm(&format!("remove campaign {name} and its state dir?")) {
                return Ok(format!("kept {name}"));
            }
            campaign::rm(&name, args.force, lookup).map(|_| format!("removed {name}"))
        }
        "campaign-migrate" => {
            let dir = positional()?;
            // A relative <state-dir> is resolved against the cwd, like --repos.
            let path = Path::new(&dir);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            campaign::migrate(&path, args.name.as_deref(), lookup).map(|p| {
                let launcher = match &p.legacy_launcher {
                    Some(l) => format!(
                        "\n  launcher: {} now delegates to {}/legacy-launch.sh (original text, AF_STATE_DIR rewritten)",
                        l.display(),
                        p.home.display()
                    ),
                    None => String::new(),
                };
                // Dir-by-dir summary: what actually left the source dir.
                let moved = if p.moved.is_empty() {
                    String::new()
                } else {
                    format!("\n  moved: {}", p.moved.join(", "))
                };
                format!(
                    "migrated {} → {}\n  home: {}{moved}{launcher}",
                    dir,
                    p.state_dir.display(),
                    p.home.display()
                )
            })
        }
        other => Err(format!("unknown campaign command {other}")),
    }
}

/// The subcommands `af <sub> --help` may name. Kept next to [`USAGE`] so the
/// two cannot drift silently; a name missing here keeps today's
/// unknown-command error even when `--help` follows it.
const SUBCOMMANDS: [&str; 14] = [
    "run",
    "resume",
    "status",
    "api",
    "attach",
    "cost",
    "evidence",
    "decisions",
    "clean",
    "stop",
    "recover",
    "validate",
    "campaign",
    "remote-work",
];

/// `af <subcommand> --help` / `-h` prints the usage and exits 0 without
/// loading a config (GitHub #14: only `argv[0] == "--help"` was
/// special-cased, so `af run --help` tried to load a config and failed).
///
/// The SUBCOMMAND is validated first: an unknown subcommand keeps today's
/// error even when `--help` follows it, so `af bogus --help` is still an
/// error naming `bogus`. Flags BEFORE the subcommand (`af --help run`) keep
/// the existing bare-help behaviour.
fn subcommand_help(argv: &[String]) -> Option<bool> {
    let first = argv.first()?;
    if !SUBCOMMANDS.contains(&first.as_str()) {
        return None;
    }
    // A help flag anywhere after the subcommand.
    Some(argv[1..].iter().any(|a| a == "--help" || a == "-h"))
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() || argv[0] == "--help" || argv[0] == "-h" {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if subcommand_help(&argv) == Some(true) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if argv[0] == "--version" || argv[0] == "-V" {
        println!(
            "af {}",
            option_env!("AF_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
        );
        return ExitCode::SUCCESS;
    }
    // `af remote-work ...` runs the agent loop on THIS box (the second dev host)
    // and parses its own flags (--task/--branch/--base/...) that the generic
    // Args parser does not know. Intercepted before parse() so it is not
    // rejected as an unknown flag; the prompt arrives on stdin.
    if argv[0] == "remote-work" {
        return agentflow::remote::run();
    }
    let args = match parse(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    // Validate required arguments BEFORE loading config so we don't
    // print "config error: read config/tasks.json" when the real issue
    // is a missing required arg. Usage goes to STDERR — the evidence CLI
    // contract (tests/evidence_cli.rs) requires stdout to stay empty on
    // error paths.
    match args.cmd.as_str() {
        "attach" | "evidence" | "recover" | "api-results" => {
            if args.task.is_none() {
                eprintln!(
                    "error: af {} requires --task ID",
                    args.cmd.trim_start_matches("api-")
                );
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
        "campaign-new" | "campaign-rm" | "campaign-migrate" if args.task.is_none() => {
            eprintln!(
                "error: af campaign {} requires a <name> / <state-dir> positional",
                args.cmd.trim_start_matches("campaign-")
            );
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        "campaign-new" | "campaign-rm" | "campaign-migrate" => {}
        // Campaign-ls has no required args, so no validation needed.
        // Other commands either have no required args or handle validation
        // within their command arm (e.g., run, cost, clean).
        _ => {}
    }

    // Campaign-home management needs no run config (and must work on a
    // machine that has no tasks.json yet) — dispatch it before anything
    // reads AF_STATE_DIR or a config file.
    if args.cmd.starts_with("campaign-") {
        return match campaign_cmd(&args) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(1)
            }
        };
    }

    // Legacy-layout hint (campaign spec): only when the state dir came from
    // the XDG default and the cwd still holds `state`/`state-*` entries. One
    // line, stderr, printed before config loading so it is seen even when
    // the command then fails on config — the clutter is the real problem.
    if is_status_candidate(&args.cmd)
        && config::state_dir_is_xdg_default(&|n| std::env::var(n).ok())
    {
        let dirs =
            campaign::legacy_state_entries(&std::env::current_dir().unwrap_or_else(|_| ".".into()));
        if !dirs.is_empty() {
            eprintln!("{}", campaign::legacy_hint_line(&dirs));
        }
    }

    // `af stop` needs NO run config: it writes the stop flag and signals the
    // pid in a state dir. It must work from any cwd — the incident it fixes
    // is exactly "operator outside the repo, no tasks.json in sight".
    // Dispatched here, like campaign- commands, before anything reads config.
    if args.cmd == "stop" {
        let mut st = Settings::from_env();
        match campaign::stop_state_dir(args.campaign.as_deref(), &|k: &str| std::env::var(k).ok()) {
            Ok(Some(dir)) => st.state_dir = dir,
            Ok(None) => {}
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        }
        let code = run::stop_cmd(&st);
        return ExitCode::from(u8::try_from(code.max(0)).unwrap_or(1));
    }

    let is_status = args.cmd == "status" || args.cmd == "api-status";
    let (cfg, st) = if is_status {
        match load_cfg_status(&args) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("config error: {e}");
                // Report the SAME path the run/status would have used.
                eprintln!(
                    "  (state dir: {})",
                    Settings::from_env().state_dir.display()
                );
                return ExitCode::from(2);
            }
        }
    } else {
        match load_cfg(&args) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("config error: {e}");
                return ExitCode::from(2);
            }
        }
    };

    // The campaign's `defaults.agent_timeout_s` applies where the
    // environment did not set it explicitly (spec:
    // config/environment-overrides). Applied at the `run` entry ONLY: the
    // timeout bounds an attempt, and `af status`/`af cost` never run one.
    let st = st.with_config_defaults(&cfg);

    let code = match args.cmd.as_str() {
        "run" => {
            // Launch preflight (spec: config/launch-preflight): validate the
            // launch environment BEFORE the campaign lock is taken and refuse
            // to start on hard errors — a dirty merge target (unless
            // --allow-dirty-base), a task referencing a repo absent from
            // repos.json, a relative AF_STATE_DIR/AF_REPO_DIR. Runs before
            // any state mutation (no lock file, no dir creation).
            if let Err(e) = run::preflight(&cfg, &st, args.allow_dirty_base) {
                eprintln!("preflight error: {e}");
                return ExitCode::from(2);
            }
            if args.detach {
                // Spawn a detached child process running `af run` (without
                // --detach) with output redirected to a log file in the state
                // dir. Print the pid + state dir so the caller can tail/join.
                let log_path = st.state_dir.join("af-run.log");
                let _ = std::fs::create_dir_all(&st.state_dir);
                let log_file = std::fs::File::create(&log_path).ok();
                let mut cmd = std::process::Command::new(
                    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("af")),
                );
                // Re-run without --detach, inheriting all other args/env.
                cmd.args(std::env::args().skip(1).filter(|a| a != "--detach"));
                // Own process group: a caller that kills its group (an editor's
                // or agent tool shell timing out) must not take the daemon down
                // mid-dispatch — that burns a task's attempt (wo-finish, 2026-12-02).
                // ponytail: same session still — a session-wide kill reaches it;
                // setsid() via libc only if that ever bites.
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    cmd.process_group(0);
                }
                if let Some(f) = log_file {
                    use std::process::Stdio;
                    cmd.stdout(Stdio::from(f.try_clone().unwrap()));
                    cmd.stderr(Stdio::from(f));
                    cmd.stdin(Stdio::null());
                }
                match cmd.spawn() {
                    Ok(child) => {
                        println!(
                            "detached: pid {} (state dir: {}, log: {})",
                            child.id(),
                            st.state_dir.display(),
                            log_path.display()
                        );
                        0
                    }
                    Err(e) => {
                        eprintln!("failed to detach: {e}");
                        2
                    }
                }
            } else {
                install_crash_log(&st.state_dir);
                let opts = RunOptions {
                    once: args.once,
                    dry_run: args.dry_run,
                    worker_filter: args.worker.clone(),
                    task_filter: args.task.clone(),
                    poll_secs: args.poll,
                    no_director: args.no_director,
                };
                if !args.dry_run {
                    // Stale-run reconciliation (spec:
                    // state/stale-run-reconciliation): when the previous
                    // orchestrator's pid is dead, reconcile its `running`
                    // tasks BEFORE the new run takes over (live/absent pid
                    // → no-op; run_loop's own startup self-heal + archived-
                    // branch reuse still run untouched).
                    run::reconcile_stale_run(&cfg, &st, cfg.defaults.max_attempts);
                }
                run::run_loop(&cfg, &st, &opts)
            }
        }
        "status" => {
            if args.json {
                println!("{}", run::status_json(&cfg, &st));
            } else {
                println!("{}", run::status_board(&cfg, &st));
            }
            0
        }
        "wait" => {
            // Block until every task in the state dir reaches a terminal state
            // (done or failed), polling every `--poll` seconds (default 15).
            let poll = args.poll.unwrap_or(st.poll_secs).max(1);
            loop {
                let store = agentflow::state::Store::new(st.state_dir.clone());
                let status = store.load();
                let all_terminal = cfg.tasks.iter().all(|t| {
                    status
                        .get(&t.id)
                        .map(|s| s.state.is_terminal())
                        .unwrap_or(false)
                });
                if all_terminal || cfg.tasks.is_empty() {
                    println!("{}", run::status_board(&cfg, &st));
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(poll));
            }
            0
        }
        "api-status" => {
            if args.json {
                println!("{}", run::status_json(&cfg, &st));
            } else {
                println!("{}", run::status_board(&cfg, &st));
            }
            0
        }
        "api-results" => {
            let id = match &args.task {
                Some(t) => t.clone(),
                None => {
                    eprintln!("error: af api results requires --task ID");
                    return ExitCode::from(2);
                }
            };
            print!("{}", run::results(&cfg, &st, &id));
            0
        }
        "attach" => {
            let id = match &args.task {
                Some(t) => t.clone(),
                None => {
                    eprintln!("error: af attach requires a task id (af attach <id>)");
                    return ExitCode::from(2);
                }
            };
            run::attach(&st, &id)
        }
        "cost" => {
            let filter = run::CostFilter {
                task: args.task.clone(),
                last: args.last,
                since: args.since,
            };
            match &args.export {
                Some(path) => match agentflow::export::export(&cfg, &st, &filter, path) {
                    Ok(count) => {
                        let summary = format!("exported {count} receipts to {}", path.display());
                        // `-` carries the records on stdout, so its summary
                        // line rides stderr; a file path reports on stdout.
                        if path.as_os_str() == "-" {
                            eprintln!("{summary}");
                        } else {
                            println!("{summary}");
                        }
                        0
                    }
                    Err(e) => {
                        eprintln!("error: af cost --export: {e}");
                        2
                    }
                },
                None => {
                    println!("{}", run::cost(&cfg, &st, &filter));
                    0
                }
            }
        }
        // spec: cli/decision-report — the decision journal as a report.
        "decisions" => {
            println!("{}", agentflow::decision::report_text(&st.state_dir));
            0
        }
        // The evidence pack (cli delta: requirement "Evidence pack") — ONE
        // JSON document: the task's declaration, receipts, journal and git
        // facts. An unknown id uses the neighbour convention: non-zero
        // exit, one stderr line naming the id, nothing on stdout.
        "evidence" => {
            let Some(id) = args.task.clone() else {
                eprintln!("error: af evidence requires --task ID");
                return ExitCode::from(2);
            };
            let result = match &args.out {
                Some(path) => agentflow::evidence::pack_to_path(&cfg, &st, &id, path).map(|_| ()),
                None => agentflow::evidence::pack(&cfg, &st, &id)
                    .inspect(|doc| println!("{doc}"))
                    .map(|_| ()),
            };
            match result {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("error: af evidence: {e}");
                    2
                }
            }
        }
        "clean" => run::clean(&cfg, &st, args.dry_run, args.all),
        "recover" => match &args.task {
            Some(id) => run::recover(&cfg, &st, id, args.attempt, args.dry_run),
            None => {
                eprintln!("error: af recover requires --task ID");
                2
            }
        },
        "validate" => {
            // Pre-flight only: load_cfg already loaded + validated the config
            // (hard errors exit 2 before dispatch) and printed its warnings.
            // Nothing is dispatched here — no scheduler, no agents, no state.
            if let Some(name) = &args.worker {
                if !cfg.workers.iter().any(|w| &w.name == name && w.enabled) {
                    eprintln!(
                        "error: unknown or disabled worker '{name}' (known workers: {})",
                        cfg.workers
                            .iter()
                            .map(|w| w.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    return ExitCode::from(2);
                }
            }
            // ADR-16 (code-graph-assisted task scoping): with a declared AND
            // parseable module map, warn when two tasks' scopes are
            // call-connected — semantic contention textual scope globs cannot
            // see. Best-effort: if the map becomes unreadable/invalid between
            // load and here the check silently degrades to a no-op
            // (config::load already warned about the stale declaration).
            let mut cfg = cfg;
            let contention = module_map_contention_warnings(&cfg);
            cfg.warnings.extend(contention.iter().cloned());
            for w in &contention {
                eprintln!("{w}");
            }
            let enabled = cfg.workers.iter().filter(|w| w.enabled).count();
            println!(
                "config OK: {} task(s), {} worker(s), {} enabled, {} warning(s)",
                cfg.tasks.len(),
                cfg.workers.len(),
                enabled,
                cfg.warnings.len()
            );
            0
        }
        other => {
            eprintln!("error: unknown command '{other}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    ExitCode::from(code.clamp(0, 255) as u8)
}

// ---------------------------------------------------------------------------
// ADR-16: semantic-contention check (module map consumed by `af validate`)
// ---------------------------------------------------------------------------

/// One directed call edge from the module map (file-level, see
/// docs/module-map.md). Direction matters: `(A → B)` is distinct from
/// `(B → A)`, but the contention check is symmetric over task pairs.
type CallEdge = (String, String);

/// Parse the call edges out of a module map (docs/module-map.md schema:
/// `{"files": [...], "functions": [...], "calls": [{"from","to"}, ...]}`).
/// Only `calls` is consumed here; `files`/`functions` are decorative for
/// validation. Entries missing either endpoint are skipped (a producer
/// bug must not crash a pre-flight check); duplicate edges are collapsed
/// downstream because the contention check treats edges as a set.
fn module_map_call_edges(path: &Path) -> Result<Vec<CallEdge>, String> {
    let body = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    let mut edges = Vec::new();
    if let Some(calls) = v.get("calls").and_then(|c| c.as_array()) {
        for c in calls {
            if let (Some(from), Some(to)) = (
                c.get("from").and_then(|f| f.as_str()),
                c.get("to").and_then(|t| t.as_str()),
            ) {
                edges.push((from.to_string(), to.to_string()));
            }
        }
    }
    Ok(edges)
}

/// True when `file` is allowed by any entry of `scope`. Uses the SAME
/// matcher as admission control and enforcement
/// (`agentflow::scheduler::scope_overlap` — the repo has exactly one glob
/// implementation, see `config::validate`'s touch-coverage rule). An EMPTY
/// `scope` means "any file" (existing semantics), so a scope-less task is
/// call-connected to everything the map knows about.
fn scope_hits(scope: &[String], file: &str) -> bool {
    scope
        .iter()
        .any(|s| agentflow::scheduler::scope_overlap(file, s))
}

/// ADR-16 semantic contention: for every unordered pair of tasks, a call
/// edge `(from → to)` connects them when one task's scope hits `from` and
/// the other's hits `to` (in either direction). Returns one warning line
/// per (pair, edge), sorted for deterministic output (pairs and edges are
/// visited in config order, but a campaign's module map is produced by an
/// external tool whose edge order is not guaranteed).
fn module_map_contention_warnings(cfg: &config::Config) -> Vec<String> {
    let Some(map_path) = &cfg.module_map else {
        return Vec::new();
    };
    let edges = match module_map_call_edges(map_path) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for (i, ti) in cfg.tasks.iter().enumerate() {
        for tj in cfg.tasks.iter().skip(i + 1) {
            for (from, to) in &edges {
                let forward = scope_hits(&ti.scope, from) && scope_hits(&tj.scope, to);
                let reverse = scope_hits(&ti.scope, to) && scope_hits(&tj.scope, from);
                if forward || reverse {
                    out.push(format!(
                        "warning: tasks '{}' and '{}' are call-connected via module map \
                         ({} -> {}): consider sequencing with deps",
                        ti.id, tj.id, from, to
                    ));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway XDG pair + a lookup closure over it, for campaign_cmd_in.
    fn xdg(tag: &str) -> (PathBuf, impl Fn(&str) -> Option<String>) {
        let d = std::env::temp_dir().join(format!(
            "af-main-campaign-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (data, state) = (d.join("data"), d.join("state"));
        let l = move |k: &str| match k {
            "XDG_DATA_HOME" => Some(data.to_string_lossy().to_string()),
            "XDG_STATE_HOME" => Some(state.to_string_lossy().to_string()),
            _ => None,
        };
        (d, l)
    }

    fn run(argv: &[&str], l: &dyn Fn(&str) -> Option<String>, cwd: &Path, yes: bool) -> String {
        run_res(argv, l, cwd, yes).unwrap()
    }

    fn run_res(
        argv: &[&str],
        l: &dyn Fn(&str) -> Option<String>,
        cwd: &Path,
        yes: bool,
    ) -> Result<String, String> {
        let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
        let a = parse(&argv).unwrap();
        campaign_cmd_in(&a, l, cwd, &|_| yes)
    }

    // spec: run/cli-config-flags-reach-settings (dogfood-r1 operator
    // finding: the hot-reload mtime gate and af-run.meta writer watch
    // Settings.tasks_file/workers_file — a `--tasks` that never landed
    // there silently disabled hot-reload for the whole run).
    #[test]
    fn load_cfg_inner_propagates_cli_tasks_workers_flags() {
        let d = std::env::temp_dir().join(format!(
            "af-main-cfg-flags-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let tasks = d.join("campaign-tasks.json");
        let workers = d.join("campaign-workers.json");
        std::fs::write(
            &tasks,
            r#"{ "tasks": [ { "id": "A", "title": "t", "scope": ["DONE.txt"], "accept": "test -f DONE.txt" } ] }"#,
        )
        .unwrap();
        std::fs::write(
            &workers,
            r#"{ "defaults": { "max_attempts": 1 }, "workers": [ { "name": "w1", "provider": "openai", "model": "gpt-4o", "enabled": true, "cli": "builtin", "api_base": "http://localhost:4000/v1" } ] }"#,
        )
        .unwrap();
        let argv: Vec<String> = [
            "run",
            "--tasks",
            tasks.to_str().unwrap(),
            "--workers",
            workers.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let a = parse(&argv).unwrap();
        let (_cfg, st) = load_cfg_inner(&a, false).unwrap();
        assert_eq!(
            st.tasks_file, tasks,
            "--tasks must reach Settings.tasks_file (hot-reload + af-run.meta watch it)"
        );
        assert_eq!(
            st.workers_file, workers,
            "--workers must reach Settings.workers_file"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // spec: campaign/campaign-home-layout#new-creates-the-layout
    #[test]
    fn campaign_cmd_new_ls_rm_round_trip() {
        let (d, l) = xdg("roundtrip");
        let cwd = d.clone();
        let out = run(&["campaign", "new", "demo"], &l, &cwd, false);
        assert!(out.contains("demo") && out.contains("launch.sh"), "{out}");
        assert!(d.join("data/agentflow/campaigns/demo/launch.sh").is_file());
        // Positional is mandatory, the message names the subcommand.
        let e = run_res(&["campaign", "new"], &l, &cwd, false).unwrap_err();
        assert!(e.contains("requires a <name>"), "{e}");
        // ls lists it.
        let out = run(&["campaign", "ls"], &l, &cwd, false);
        assert!(out.contains("demo"), "{out}");
        // rm without --force and a "n" answer keeps it.
        let out = run(&["campaign", "rm", "demo"], &l, &cwd, false);
        assert!(out.contains("kept demo"), "{out}");
        assert!(d.join("data/agentflow/campaigns/demo").is_dir());
        // rm --force removes it without asking.
        let out = run(&["campaign", "rm", "demo", "--force"], &l, &cwd, false);
        assert!(out.contains("removed demo"), "{out}");
        assert!(!d.join("data/agentflow/campaigns/demo").exists());
        // An unknown subcommand is rejected — and parse() already refuses
        // the ones that do not exist.
        let a = Args {
            cmd: "campaign-bogus".into(),
            ..parse(&["campaign".to_string(), "ls".to_string()]).unwrap()
        };
        let e = campaign_cmd_in(&a, &l, &cwd, &|_| true).unwrap_err();
        assert!(e.contains("unknown campaign command"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    // spec: run/stop-flag-reaches-a-campaign-launched-with-af-state-dir
    #[test]
    fn parse_accepts_stop_campaign_flag() {
        let a = parse(&[
            "stop".to_string(),
            "--campaign".to_string(),
            "wo-demo".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "stop");
        assert_eq!(a.campaign.as_deref(), Some("wo-demo"));
        // default stays None so every other command is untouched.
        let a = parse(&["status".to_string()]).unwrap();
        assert!(a.campaign.is_none());
        // a value is required — a bare flag must not silently mean "none".
        assert!(parse(&["stop".to_string(), "--campaign".to_string()]).is_err());
    }

    // spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
    #[test]
    fn campaign_cmd_migrate_reports_home_and_delegate() {
        let (d, l) = xdg("migrate");
        let cwd = d.clone();
        std::fs::create_dir_all(d.join("state-x/receipts")).unwrap();
        std::fs::write(
            d.join("state-x-launch.sh"),
            "#!/bin/bash\nexport AF_STATE_DIR=\"/old/state-x\"\naf run\n",
        )
        .unwrap();
        let out = run(&["campaign", "migrate", "state-x"], &l, &cwd, false);
        assert!(out.contains("migrated state-x"), "{out}");
        assert!(out.contains("now delegates to"), "delegate named: {out}");
        assert!(out.contains("home:"), "{out}");
        assert!(!d.join("state-x").exists());
        // --name renames; without a launcher no delegate line is printed.
        std::fs::create_dir_all(d.join("state-y/receipts")).unwrap();
        let out = run(
            &["campaign", "migrate", "state-y", "--name", "renamed"],
            &l,
            &cwd,
            false,
        );
        assert!(out.contains("campaigns/renamed"), "{out}");
        assert!(!out.contains("delegates to"), "{out}");
        // An ABSOLUTE state-dir positional is used as-is (no cwd join).
        let abs = d.join("state-abs").join("receipts");
        std::fs::create_dir_all(&abs).unwrap();
        let out = run(
            &["campaign", "migrate", d.join("state-abs").to_str().unwrap()],
            &l,
            &cwd,
            false,
        );
        assert!(
            out.contains("migrated") && out.contains("state-abs"),
            "{out}"
        );
        assert!(
            d.join("data/agentflow/campaigns/abs/launch.sh").is_file(),
            "home launch script exists: {out}"
        );
        let e = run_res(&["campaign", "migrate", "nowhere"], &l, &cwd, false).unwrap_err();
        assert!(e.contains("not a state dir"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn campaign_cmd_ls_json_and_rm_confirm_branches() {
        let (d, l) = xdg("lsjson");
        let cwd = d.clone();
        let out = run(&["campaign", "new", "demo"], &l, &cwd, false);
        assert!(out.contains("demo"), "{out}");
        // `ls --json` emits the machine table, not the human board.
        let out = run(&["campaign", "ls", "--json"], &l, &cwd, false);
        let v: serde_json::Value = serde_json::from_str(&out).expect("ls --json is JSON");
        let rows = v.as_array().expect("array");
        assert!(rows
            .iter()
            .any(|r| r.get("name").and_then(|x| x.as_str()) == Some("demo")));
        // `af campaign rm <name>` with a declining confirm keeps it.
        let out = run(&["campaign", "rm", "demo"], &l, &cwd, false);
        assert!(
            out.contains("kept demo"),
            "declined confirm keeps it: {out}"
        );
        assert!(d.join("data/agentflow/campaigns/demo").is_dir());
        // `rm --force` skips the prompt.
        let out = run(&["campaign", "rm", "demo", "--force"], &l, &cwd, false);
        assert!(out.contains("removed demo"), "{out}");
        // An empty ls falls into the `no campaigns` branch naming the root.
        let out = run(&["campaign", "ls"], &l, &cwd, false);
        assert!(out.contains("no campaigns"), "{out}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn module_map_call_edges_and_contentions() {
        let (d, _l) = xdg("mm");
        // Two tasks whose scopes are call-connected through the module map's
        // `calls` — the ADR-16 semantic-contention check must warn.
        std::fs::write(
            d.join("map.json"),
            r#"{ "files": ["a.rs", "b.rs"], "functions": [],
                 "calls": [ {"from": "a.rs", "to": "b.rs"} ] }"#,
        )
        .unwrap();
        let tasks = d.join("tasks.json");
        std::fs::write(
            &tasks,
            r#"{ "module_map": "map.json", "tasks": [
                {"id":"T1","title":"x","scope":["a.rs"],"accept":"true"},
                {"id":"T2","title":"y","scope":["b.rs"],"accept":"true"}
            ] }"#,
        )
        .unwrap();
        let workers = d.join("workers.json");
        std::fs::write(
            &workers,
            r#"{ "defaults": {}, "workers": [{"name":"w","provider":"x","model":"x","enabled":true,"cli":"builtin","api_base":"http://localhost"}] }"#,
        )
        .unwrap();
        let cfg = config::load(&tasks, &workers).expect("loads");
        let warns = module_map_contention_warnings(&cfg);
        assert_eq!(warns.len(), 1, "one (pair, edge) warning: {warns:?}");
        assert!(
            warns[0].contains("T1") && warns[0].contains("T2") && warns[0].contains("a.rs"),
            "names both tasks and the edge: {}",
            warns[0]
        );
        // An unreadable map degrades to no warning (best-effort pre-flight).
        std::fs::remove_file(d.join("map.json")).unwrap();
        let mut cfg2 = cfg;
        cfg2.module_map = Some(d.join("map.json"));
        assert_eq!(module_map_contention_warnings(&cfg2), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn is_status_candidate_covers_run_and_the_boards() {
        for c in ["run", "status", "api-status"] {
            assert!(is_status_candidate(c), "{c}");
        }
        for c in ["campaign-ls", "cost", "validate", ""] {
            assert!(!is_status_candidate(c), "{c}");
        }
    }

    #[test]
    fn parse_run_flags() {
        let argv = vec![
            "run".to_string(),
            "--once".to_string(),
            "--worker".to_string(),
            "w1".to_string(),
            "--poll".to_string(),
            "3".to_string(),
            "--no-director".to_string(),
        ];
        let a = parse(&argv).unwrap();
        assert_eq!(a.cmd, "run");
        assert!(a.once);
        assert_eq!(a.worker.as_deref(), Some("w1"));
        assert_eq!(a.poll, Some(3));
        assert!(
            a.no_director,
            "--no-director parsed (spec: director/director-can-be-disabled-per-run)"
        );
    }

    #[test]
    fn parse_resume_is_a_run_alias() {
        // `resume` collapses onto `run` (P1.8 “explicit continue”).
        let a = parse(&["resume".to_string(), "--once".to_string()]).unwrap();
        assert_eq!(a.cmd, "run", "resume is an alias for run");
        assert!(a.once);
        // The plain `run` flag set also parses through the alias.
        let a = parse(&["resume".to_string()]).unwrap();
        assert_eq!(a.cmd, "run");
    }

    #[test]
    fn parse_campaign_subcommands_collapse_and_reject_unknown() {
        let a = parse(&["campaign".to_string(), "ls".to_string()]).unwrap();
        assert_eq!(a.cmd, "campaign-ls");
        let a = parse(&[
            "campaign".to_string(),
            "rm".to_string(),
            "demo".to_string(),
            "--force".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "campaign-rm");
        assert_eq!(a.task.as_deref(), Some("demo"));
        assert!(a.force);
        // An unknown subcommand is a parse error (exit 2 by main()).
        let err = parse(&["campaign".to_string(), "bogus".to_string()]).unwrap_err();
        assert!(err.contains("unknown af campaign subcommand"), "{err}");
        // A missing subcommand is an error too.
        assert!(parse(&["campaign".to_string()]).is_err());
    }

    #[test]
    fn parse_tasks_workers_attempt_and_positional() {
        let a = parse(&[
            "run".to_string(),
            "--tasks".to_string(),
            "t.json".to_string(),
            "--workers".to_string(),
            "w.json".to_string(),
            "--attempt".to_string(),
            "2".to_string(),
        ])
        .unwrap();
        assert_eq!(
            a.tasks_file.as_deref(),
            Some(std::path::Path::new("t.json"))
        );
        assert_eq!(
            a.workers_file.as_deref(),
            Some(std::path::Path::new("w.json"))
        );
        assert_eq!(a.attempt, Some(2));
        // Missing values name the flag.
        assert_eq!(
            parse(&["run".to_string(), "--tasks".to_string()]).unwrap_err(),
            "--tasks needs a value"
        );
        assert_eq!(
            parse(&["run".to_string(), "--workers".to_string()]).unwrap_err(),
            "--workers needs a value"
        );
        assert_eq!(
            parse(&[
                "campaign".to_string(),
                "new".to_string(),
                "n".to_string(),
                "--repos".to_string()
            ])
            .unwrap_err(),
            "--repos needs a value"
        );
        // A second bare positional is an error.
        let err = parse(&["attach".to_string(), "A".to_string(), "B".to_string()]).unwrap_err();
        assert!(err.contains("unexpected argument"), "{err}");
    }

    #[test]
    fn parse_wait_poll_and_stop_flags() {
        let a = parse(&[
            "wait".to_string(),
            "--poll".to_string(),
            "7".to_string(),
            "--tasks".to_string(),
            "x.json".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "wait");
        assert_eq!(a.poll, Some(7));
        let a = parse(&["clean".to_string(), "--all".to_string()]).unwrap();
        assert!(a.all);
    }

    #[test]
    fn parse_api_subcommands() {
        let a = parse(&[
            "api".to_string(),
            "status".to_string(),
            "--json".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "api-status");
        assert!(a.json);
        let a = parse(&[
            "api".to_string(),
            "results".to_string(),
            "--task".to_string(),
            "X".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "api-results");
        assert_eq!(a.task.as_deref(), Some("X"));
    }

    #[test]
    fn parse_rejects_unknown_flag() {
        assert!(parse(&["run".to_string(), "--nope".to_string()]).is_err());
    }

    #[test]
    fn parse_attempt_flag() {
        // `--attempt N` is an optional u32 for `af recover`.
        let a = parse(&[
            "recover".to_string(),
            "--task".to_string(),
            "C".to_string(),
            "--attempt".to_string(),
            "3".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "recover");
        assert_eq!(a.task.as_deref(), Some("C"));
        assert_eq!(a.attempt, Some(3));
        assert_eq!(parse(&["recover".to_string()]).unwrap().attempt, None);

        // A missing or unparseable value is an error naming the flag.
        let err = parse(&["recover".to_string(), "--attempt".to_string()]).unwrap_err();
        assert_eq!(err, "--attempt needs a value");
        let err = parse(&[
            "recover".to_string(),
            "--attempt".to_string(),
            "nope".to_string(),
        ])
        .unwrap_err();
        assert!(err.starts_with("--attempt"), "{err}");
    }

    #[test]
    fn parse_cost_window_flags() {
        let a = parse(&[
            "cost".to_string(),
            "--last".to_string(),
            "--since".to_string(),
            "2024-01-01".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "cost");
        assert!(a.last);
        assert_eq!(a.since, Some(1_704_067_200), "YYYY-MM-DD is UTC midnight");

        let a = parse(&[
            "cost".to_string(),
            "--since".to_string(),
            "1700000000".to_string(),
        ])
        .unwrap();
        assert!(!a.last);
        assert_eq!(a.since, Some(1_700_000_000), "bare unix timestamp");
    }

    #[test]
    fn parse_cost_export_flag() {
        // `--export PATH` takes its value verbatim, including `-` (which
        // names standard output at dispatch time).
        let a = parse(&[
            "cost".to_string(),
            "--export".to_string(),
            "out.jsonl".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "cost");
        assert_eq!(a.export.as_deref(), Some(std::path::Path::new("out.jsonl")));
        let a = parse(&["cost".to_string(), "--export".to_string(), "-".to_string()]).unwrap();
        assert_eq!(a.export.as_deref(), Some(std::path::Path::new("-")));
        // The flag composes with the window flags.
        let a = parse(&[
            "cost".to_string(),
            "--task".to_string(),
            "A".to_string(),
            "--last".to_string(),
            "--export".to_string(),
            "-".to_string(),
        ])
        .unwrap();
        assert_eq!(a.task.as_deref(), Some("A"));
        assert!(a.last);
        assert_eq!(a.export.as_deref(), Some(std::path::Path::new("-")));
        // A missing value is an error naming the flag; without the flag
        // nothing is exported.
        assert_eq!(
            parse(&["cost".to_string(), "--export".to_string()]).unwrap_err(),
            "--export needs a value"
        );
        assert_eq!(parse(&["cost".to_string()]).unwrap().export, None);
    }

    #[test]
    fn parse_evidence_flags() {
        // `--task ID` is required at dispatch; `--out PATH` is optional.
        let a = parse(&[
            "evidence".to_string(),
            "--task".to_string(),
            "A".to_string(),
        ])
        .unwrap();
        assert_eq!(a.cmd, "evidence");
        assert_eq!(a.task.as_deref(), Some("A"));
        assert_eq!(a.out, None);
        let a = parse(&[
            "evidence".to_string(),
            "--task".to_string(),
            "A".to_string(),
            "--out".to_string(),
            "pack.json".to_string(),
        ])
        .unwrap();
        assert_eq!(a.out.as_deref(), Some(std::path::Path::new("pack.json")));
        // A missing value is an error naming the flag.
        assert_eq!(
            parse(&["evidence".to_string(), "--out".to_string()]).unwrap_err(),
            "--out needs a value"
        );
    }

    #[test]
    fn parse_rejects_bad_since_value() {
        // A missing value and an unparseable value are errors naming the
        // flag — surfaced as exit 2 by main(), never a panic.
        assert!(parse(&["cost".to_string(), "--since".to_string()]).is_err());
        let err = parse(&[
            "cost".to_string(),
            "--since".to_string(),
            "not-a-date".to_string(),
        ])
        .unwrap_err();
        assert!(err.starts_with("--since:"), "{err}");
        assert!(err.contains("not-a-date"), "{err}");
    }
    #[test]
    // spec: lifecycle/cooperative-stop-drains-in-flight-attempts#crash-log-captures-an-unexpected-panic
    fn crash_log_captures_a_panic() {
        let dir = std::env::temp_dir().join(format!(
            "af-crash-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        install_crash_log(&dir);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("boom-crash-log-probe");
        }));
        let log = std::fs::read_to_string(dir.join("crash.log")).expect("crash.log written");
        assert!(
            log.contains("boom-crash-log-probe"),
            "message captured: {log}"
        );
        assert!(log.contains("panic thread="), "structured line: {log}");
    }
}
