//! Contract: `af campaign` — the campaign home layout (spec:
//! state-layout-campaign-home, capability `campaign`). Every test runs in a
//! throwaway temp dir with `XDG_*` pointed there; nothing touches the real
//! home and nothing needs the network.

use agentflow::campaign::{self, Campaign};
use std::path::{Path, PathBuf};

fn scratch(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("af-campaign-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Homes {
    data: PathBuf,
    state: PathBuf,
}

impl Homes {
    fn new(tag: &str) -> Homes {
        let base = scratch(tag);
        Homes {
            data: base.join("data"),
            state: base.join("state"),
        }
    }
    /// The pure lookup every library call takes — keeps the tests free of
    /// process-env races.
    fn lookup(&self) -> impl Fn(&str) -> Option<String> + '_ {
        move |k: &str| match k {
            "XDG_DATA_HOME" => Some(self.data.to_string_lossy().to_string()),
            "XDG_STATE_HOME" => Some(self.state.to_string_lossy().to_string()),
            _ => None,
        }
    }
    fn campaigns_root(&self) -> PathBuf {
        self.data.join("agentflow/campaigns")
    }
}

// spec: campaign/campaign-home-layout#new-creates-the-layout
#[test]
fn new_creates_the_layout() {
    let h = Homes::new("layout");
    let cwd = scratch("cwd-unchanged");
    let before: Vec<_> = std::fs::read_dir(&cwd).unwrap().flatten().collect();
    let c = campaign::new("demo", None, &h.lookup(), &cwd).unwrap();
    assert_eq!(c.home, h.campaigns_root().join("demo"));
    assert_eq!(
        c.state_dir,
        h.state.join("agentflow/campaigns/demo"),
        "the state dir lives under XDG state, not under the home"
    );
    let home = &c.home;
    for f in ["launch.sh", "tasks.json", "workers.json", "README.md"] {
        assert!(home.join(f).is_file(), "{f} missing");
    }
    assert!(
        !home.join("repos.json").exists(),
        "repos.json only with --repos"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.join("launch.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "launch.sh must be executable");
    }
    let after: Vec<_> = std::fs::read_dir(&cwd).unwrap().flatten().collect();
    assert_eq!(before.len(), after.len(), "cwd must be untouched");
    // No temp dir left behind.
    let leftovers: Vec<_> = std::fs::read_dir(h.campaigns_root())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temp dir leaked: {leftovers:?}");
    // The scaffolds are well-formed and in af's schema SHAPE — and an empty
    // campaign is honestly refused by `load` until a worker is added (that is
    // the first thing the operator must do; the README stub says so).
    let t: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("tasks.json")).unwrap()).unwrap();
    assert!(t["tasks"].is_array() && t["_meta"]["campaign"] == "demo");
    let w: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("workers.json")).unwrap()).unwrap();
    assert!(w["workers"].is_array() && w["defaults"]["max_attempts"] == 3);
    let cfg = agentflow::config::load(&home.join("tasks.json"), &home.join("workers.json"));
    assert!(
        cfg.unwrap_err().contains("no enabled workers"),
        "empty scaffold is refused until a worker exists"
    );
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
    let _ = std::fs::remove_dir_all(&cwd);
}

// spec: campaign/campaign-home-layout#existing-name-is-refused
#[test]
fn existing_name_is_refused() {
    let h = Homes::new("exists");
    let cwd = scratch("cwd");
    campaign::new("demo", None, &h.lookup(), &cwd).unwrap();
    let err = campaign::new("demo", None, &h.lookup(), &cwd).unwrap_err();
    assert!(err.contains("demo"), "error names the campaign: {err}");
    let leftovers: Vec<_> = std::fs::read_dir(h.campaigns_root())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        leftovers,
        vec!["demo".to_string()],
        "no temp dir left behind"
    );
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
}

// spec: campaign/campaign-home-layout#path-separators-in-names-are-refused
#[test]
fn path_separators_in_names_are_refused() {
    let h = Homes::new("sep");
    let cwd = scratch("cwd");
    for bad in ["../escape", "a/b", "", ".", "..", "a\\b"] {
        assert!(
            campaign::new(bad, None, &h.lookup(), &cwd).is_err(),
            "{bad:?} must be refused"
        );
    }
    assert!(
        !h.campaigns_root().exists(),
        "a refused name must create nothing"
    );
    // Hyphens, dots inside, digits and underscores are fine.
    assert!(campaign::new("dogfood-22.v1_x", None, &h.lookup(), &cwd).is_ok());
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
}

// spec: campaign/generated-launcher-pins-the-campaign-environment#launcher-resolves-to-the-campaign-state-dir
#[test]
fn launcher_pins_state_dir_and_forwards_args() {
    let h = Homes::new("launcher");
    let cwd = scratch("cwd");
    let c = campaign::new("demo", None, &h.lookup(), &cwd).unwrap();
    let sh = std::fs::read_to_string(c.home.join("launch.sh")).unwrap();
    let want_state = h.state.join("agentflow/campaigns/demo");
    assert!(
        sh.contains(&format!("export AF_STATE_DIR=\"{}\"", want_state.display())),
        "launcher pins AF_STATE_DIR:\n{sh}"
    );
    assert!(sh.contains("--tasks"), "launcher passes --tasks");
    assert!(sh.contains("--workers"), "launcher passes --workers");
    assert!(sh.contains("\"$@\""), "launcher forwards arguments");
    assert!(
        !sh.contains(&format!("{}", cwd.display())),
        "launcher is location-independent"
    );
    // The launcher is a syntactically valid shell script.
    let out = std::process::Command::new("sh")
        .arg("-n")
        .arg(c.home.join("launch.sh"))
        .output()
        .expect("sh available");
    assert!(
        out.status.success(),
        "sh -n: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
}

// spec: campaign/campaign-listing-and-removal#list-reports-homes
#[test]
fn list_reports_homes() {
    let h = Homes::new("list");
    let cwd = scratch("cwd");
    let a = campaign::new("a", None, &h.lookup(), &cwd).unwrap();
    let b = campaign::new("b", None, &h.lookup(), &cwd).unwrap();
    std::fs::write(
        a.home.join("tasks.json"),
        r#"{"_meta":{},"tasks":[{"id":"t1","title":"a","deps":[],"scope":[""],"accept":"true"},{"id":"t2","title":"b","deps":[],"scope":[""],"accept":"true"}]}"#,
    )
    .unwrap();
    std::fs::write(
        b.home.join("tasks.json"),
        r#"{"_meta":{},"tasks":[{},{"id":"x"},{"id":"y"},{"id":"z"},{"id":"w"}]}"#,
    )
    .unwrap();
    let listed = campaign::ls(&h.lookup()).unwrap();
    let names: Vec<&str> = listed.iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"a") && names.contains(&"b"), "{names:?}");
    let a_row = listed.iter().find(|c| c.name == "a").unwrap();
    assert_eq!(a_row.tasks, 2);
    let b_row = listed.iter().find(|c| c.name == "b").unwrap();
    assert_eq!(
        b_row.tasks, 5,
        "counted from the tasks array, not from validity"
    );
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
}

// spec: campaign/campaign-listing-and-removal#rm-refuses-a-running-campaign
#[test]
fn rm_refuses_a_held_lock_and_names_the_pid() {
    let h = Homes::new("rm-lock");
    let cwd = scratch("cwd");
    let c = campaign::new("demo", None, &h.lookup(), &cwd).unwrap();
    // A live `af run` = a held state lock owned by THIS (alive) process.
    let store = agentflow::state::Store::new(c.state_dir.clone());
    let _guard = store.acquire_lock().unwrap();
    let err = campaign::rm("demo", true, &h.lookup()).unwrap_err();
    assert!(
        err.contains(&std::process::id().to_string()),
        "names the pid: {err}"
    );
    assert!(c.home.is_dir(), "home survives a refused rm");
    drop(_guard);
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
}

#[test]
fn rm_force_removes_home_and_state() {
    let h = Homes::new("rm-ok");
    let cwd = scratch("cwd");
    let c = campaign::new("demo", None, &h.lookup(), &cwd).unwrap();
    std::fs::create_dir_all(&c.state_dir).unwrap();
    std::fs::write(c.state_dir.join("run-state.json"), "{}").unwrap();
    campaign::rm("demo", true, &h.lookup()).unwrap();
    assert!(!c.home.exists(), "home removed");
    assert!(!c.state_dir.exists(), "state dir removed");
    assert!(campaign::ls(&h.lookup()).unwrap().is_empty());
    // rm of something absent is a clear error, not a panic.
    assert!(campaign::rm("demo", true, &h.lookup()).is_err());
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
}

// spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
#[test]
fn migrate_moves_state_and_rewrites_the_launcher() {
    let h = Homes::new("migrate");
    let root = scratch("legacy-root");
    let src = root.join("state-demo");
    std::fs::create_dir_all(src.join("receipts")).unwrap();
    std::fs::write(src.join("run-state.json"), "{\"A\":{\"state\":\"done\"}}").unwrap();
    let old = format!("export AF_STATE_DIR=\"{}\"", src.display());
    std::fs::write(
        root.join("state-demo-launch.sh"),
        format!("#!/bin/bash\n{old}\nexport AF_REPO_DIR=/x\naf run\n"),
    )
    .unwrap();
    let m = campaign::migrate(&src, None, &h.lookup()).unwrap();
    assert_eq!(m.name, "demo", "leading state- stripped");
    assert!(!src.exists(), "source moved, not left behind");
    assert!(
        m.state_dir.join("run-state.json").is_file(),
        "state arrived"
    );
    assert!(m.state_dir.join("receipts").is_dir(), "receipts arrived");
    let rewritten = std::fs::read_to_string(m.home.join("legacy-launch.sh")).unwrap();
    assert!(
        rewritten.contains(&format!(
            "export AF_STATE_DIR=\"{}\"",
            m.state_dir.display()
        )),
        "AF_STATE_DIR rewritten to the new location:\n{rewritten}"
    );
    assert!(!rewritten.contains(&old), "old path gone");
    assert!(
        rewritten.contains("export AF_REPO_DIR=/x"),
        "other lines intact"
    );
    // The sibling launcher in the old location becomes a thin delegate so
    // the root stops being cluttered AND the old invocation keeps working
    // (the original text lives on in the home as legacy-launch.sh).
    let delegate = std::fs::read_to_string(root.join("state-demo-launch.sh")).unwrap();
    assert!(
        delegate.contains(&format!("exec {}/legacy-launch.sh", m.home.display()))
            || delegate.contains(&format!("exec \"{}/legacy-launch.sh\"", m.home.display())),
        "delegate execs the home's legacy launcher: {delegate}"
    );
    assert!(
        !delegate.contains(&old),
        "delegate no longer pins the old path"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(root.join("state-demo-launch.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "delegate stays executable");
    }
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

// spec: campaign/legacy-state-directories-can-be-migrated#migrate-refuses-a-non-state-directory
#[test]
fn migrate_refuses_a_non_state_dir_and_an_occupied_target() {
    let h = Homes::new("migrate-bad");
    let plain = scratch("not-a-state-dir");
    std::fs::write(plain.join("hello.txt"), "x").unwrap();
    let err = campaign::migrate(&plain, None, &h.lookup()).unwrap_err();
    assert!(err.contains("not a state dir"), "{err}");
    assert!(plain.join("hello.txt").exists(), "nothing touched");

    // Occupied destination: the source must survive untouched.
    let root = scratch("occupied");
    let src = root.join("state-demo");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("run-state.json"), "{}").unwrap();
    let dest = h.state.join("agentflow/campaigns/demo");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("mine"), "keep").unwrap();
    let err = campaign::migrate(&src, None, &h.lookup()).unwrap_err();
    assert!(err.contains("exists"), "{err}");
    assert!(src.join("run-state.json").is_file(), "source not moved");
    assert_eq!(std::fs::read_to_string(dest.join("mine")).unwrap(), "keep");
    let _ = std::fs::remove_dir_all(h.data.parent().unwrap());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&plain);
}

#[test]
fn campaign_row_json_shape_is_stable() {
    let row = Campaign {
        name: "demo".into(),
        tasks: 3,
        last_activity: "2026-11-28T20:00:00Z".into(),
        home: PathBuf::from("/h/demo"),
        state_dir: PathBuf::from("/s/demo"),
    };
    let v = serde_json::to_value(&row).unwrap();
    assert_eq!(v["name"], "demo");
    assert_eq!(v["tasks"], 3);
    assert!(v["last_activity"].is_string());
    assert!(v["home"].is_string());
    assert!(v["state_dir"].is_string());
}

#[test]
fn rewrite_state_dir_line_only_touches_that_assignment() {
    let src = "#!/bin/bash\nexport AF_STATE_DIR=\"/old/state-x\"\necho \"AF_STATE_DIR=/old/state-x\"  # a log line\nexport OTHER=\"/old/state-x\"\n";
    let out = campaign::rewrite_state_dir(src, Path::new("/new/state-x"));
    assert!(
        out.contains("export AF_STATE_DIR=\"/new/state-x\""),
        "{out}"
    );
    assert!(
        out.contains("echo \"AF_STATE_DIR=/old/state-x\""),
        "non-assignment lines untouched"
    );
    assert!(out.contains("export OTHER=\"/old/state-x\""));
    let single = "export AF_STATE_DIR=state-x\n";
    assert!(campaign::rewrite_state_dir(single, Path::new("/new"))
        .contains("export AF_STATE_DIR=\"/new\""));
    // A launcher with no AF_STATE_DIR line gains one.
    let none = "#!/bin/bash\naf run\n";
    assert!(campaign::rewrite_state_dir(none, Path::new("/new"))
        .contains("export AF_STATE_DIR=\"/new\""));
}

// ---------------------------------------------------------------------------
// CLI: the real `af campaign …` binary. Env is scrubbed so the host's real
// HOME/XDG/AF_* can never leak into the test.
// ---------------------------------------------------------------------------

const AF: &str = env!("CARGO_BIN_EXE_af");

struct Cli {
    root: PathBuf,
    data: PathBuf,
    state: PathBuf,
}

impl Cli {
    fn new(tag: &str) -> Cli {
        let root = scratch(&format!("cli-{tag}"));
        let c = Cli {
            data: root.join("data"),
            state: root.join("state"),
            root,
        };
        std::fs::create_dir_all(&c.data).unwrap();
        std::fs::create_dir_all(&c.state).unwrap();
        c
    }
    /// Run `af <args>` in `dir` with ONLY the env this test intends.
    fn af_in(&self, dir: &Path, args: &[&str]) -> (i32, String, String) {
        let out = std::process::Command::new(AF)
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", &self.state)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .output()
            .expect("spawn af");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }
    fn af(&self, args: &[&str]) -> (i32, String, String) {
        self.af_in(&self.root, args)
    }
}

// spec: campaign/campaign-home-layout#new-creates-the-layout
// spec: cli/campaign-commands
// spec: cli/campaign-commands#ls-human-output
#[test]
fn cli_new_ls_rm_round_trip() {
    let c = Cli::new("roundtrip");
    let (code, out, err) = c.af(&["campaign", "new", "demo"]);
    assert_eq!(code, 0, "stdout={out} stderr={err}");
    assert!(
        out.contains("created") && out.contains("state dir:"),
        "{out}"
    );
    assert!(
        !err.contains("hint"),
        "no legacy hint in a clean cwd: {err}"
    );

    let (code, out, _) = c.af(&["campaign", "ls"]);
    assert_eq!(code, 0);
    assert!(out.starts_with("demo") && out.contains("0 tasks"), "{out}");

    let (code, out, _) = c.af(&["campaign", "ls", "--json"]);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["name"], "demo");
    assert_eq!(
        v[0]["state_dir"],
        c.state
            .join("agentflow/campaigns/demo")
            .to_string_lossy()
            .as_ref()
    );

    // Refused twice → non-zero, nothing else created.
    let (code, _, err) = c.af(&["campaign", "new", "demo"]);
    assert_eq!(code, 1);
    assert!(err.contains("already exists"), "{err}");
    let (code, _, err) = c.af(&["campaign", "rm", "nope", "--force"]);
    assert_eq!(code, 1);
    assert!(err.contains("not found"), "{err}");

    // rm --force removes; ls is empty.
    let (code, out, _) = c.af(&["campaign", "rm", "demo", "--force"]);
    assert_eq!(code, 0, "{out}");
    let (_, out, _) = c.af(&["campaign", "ls"]);
    assert!(out.contains("no campaigns"), "{out}");
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: campaign/campaign-listing-and-removal#rm-refuses-a-running-campaign
#[test]
fn cli_rm_refuses_a_live_run_naming_the_pid() {
    let c = Cli::new("rm-live");
    c.af(&["campaign", "new", "demo"]);
    // Hold the campaign's state lock from THIS process (alive) = a live run.
    let store = agentflow::state::Store::new(c.state.join("agentflow/campaigns/demo"));
    let _guard = store.acquire_lock().unwrap();
    let (code, _, err) = c.af(&["campaign", "rm", "demo", "--force"]);
    assert_eq!(code, 1);
    assert!(
        err.contains(&std::process::id().to_string()),
        "names the pid: {err}"
    );
    assert!(
        c.data.join("agentflow/campaigns/demo").is_dir(),
        "home intact"
    );
    drop(_guard);
    let _ = std::fs::remove_dir_all(&c.root);
}

#[test]
fn cli_rm_without_force_prompts_and_keeps_on_non_yes() {
    let c = Cli::new("rm-prompt");
    c.af(&["campaign", "new", "demo"]);
    // stdin is not a TTY and yields EOF → treated as "not y": kept.
    let mut out = std::process::Command::new(AF)
        .args(["campaign", "rm", "demo"])
        .current_dir(&c.root)
        .env_clear()
        .env("HOME", c.root.join("home"))
        .env("XDG_DATA_HOME", &c.data)
        .env("XDG_STATE_HOME", &c.state)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(out.stdin.take().unwrap()); // EOF
    let out = out.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("kept"),
        "{:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        c.data.join("agentflow/campaigns/demo").is_dir(),
        "not removed on non-yes"
    );
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: campaign/campaign-home-layout#existing-name-is-refused
// spec: cli/campaign-commands#new-is-atomic-on-failure
#[test]
fn cli_new_is_atomic_on_failure() {
    let c = Cli::new("atomic");
    c.af(&["campaign", "new", "demo"]);
    let (code, _, _) = c.af(&["campaign", "new", "demo"]);
    assert_ne!(code, 0, "refused");
    let leftovers: Vec<String> = std::fs::read_dir(c.data.join("agentflow/campaigns"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        leftovers,
        vec!["demo".to_string()],
        "no temp dir left behind: {leftovers:?}"
    );
    // --repos pointing at a missing file fails BEFORE creating the home.
    let (code, _, err) = c.af(&["campaign", "new", "other", "--repos", "missing.json"]);
    assert_eq!(code, 1);
    assert!(err.contains("missing.json"), "{err}");
    assert!(!c.data.join("agentflow/campaigns/other").exists());
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: campaign/legacy-layout-hint#hint-appears-once-for-a-legacy-cwd
#[test]
fn cli_hint_appears_once_for_a_legacy_cwd() {
    let c = Cli::new("hint");
    let legacy = c.root.join("repo");
    std::fs::create_dir_all(legacy.join("state-a")).unwrap();
    std::fs::create_dir_all(legacy.join("state")).unwrap();
    std::fs::write(legacy.join("state-b-launch.sh"), "#!/bin/sh\n").unwrap();
    // Not a git worktree → NOT the problem the hint solves: silent.
    let (_, _, err) = c.af_in(&legacy, &["status"]);
    assert!(
        !err.contains("hint:"),
        "no hint outside a source tree: {err}"
    );
    // The launch pad IS a git repo: now the hint fires, once, even though
    // the command then fails on config (the clutter is the real problem).
    let g = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&legacy)
        .output()
        .unwrap();
    assert!(g.status.success());
    let (code, _, err) = c.af_in(&legacy, &["status"]);
    assert_eq!(
        code, 2,
        "no config in that cwd → config error, but the hint still shows"
    );
    assert_eq!(
        err.matches("hint:").count(),
        1,
        "exactly one hint line: {err}"
    );
    assert!(
        err.contains("3 legacy state entries") && err.contains("af campaign migrate"),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: campaign/legacy-layout-hint#no-hint-with-an-explicit-state-dir
#[test]
fn cli_no_hint_with_an_explicit_state_dir() {
    let c = Cli::new("nohint");
    let legacy = c.root.join("repo");
    std::fs::create_dir_all(legacy.join("state-a")).unwrap();
    let out = std::process::Command::new(AF)
        .args(["status"])
        .current_dir(&legacy)
        .env_clear()
        .env("HOME", c.root.join("home"))
        .env("XDG_STATE_HOME", &c.state)
        .env("XDG_DATA_HOME", &c.data)
        .env("AF_STATE_DIR", c.root.join("pinned"))
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!err.contains("hint:"), "{err}");
    assert!(
        err.contains("pinned"),
        "the explicit dir is reported: {err}"
    );
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: campaign/generated-launcher-pins-the-campaign-environment#launcher-resolves-to-the-campaign-state-dir
// spec: cli/status-and-inspection-commands#status-names-the-xdg-state-dir
#[test]
fn cli_status_first_line_names_the_xdg_state_dir() {
    let c = Cli::new("status-line");
    let repo = c.root.join("some-repo");
    std::fs::create_dir_all(&repo).unwrap();
    // Minimal runnable config so `af status` reaches the board.
    std::fs::write(
        repo.join("tasks.json"),
        r#"{"_meta":{},"tasks":[{"id":"t1","title":"t","deps":[],"scope":[""],"accept":"true"}]}"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("workers.json"),
        r#"{"defaults":{"max_attempts":1,"accept_timeout_s":10},"workers":[{"name":"w1","provider":"openai","model":"gpt-4o","params_b":8,"enabled":true,"cli":"unused"}]}"#,
    )
    .unwrap();
    let out = std::process::Command::new(AF)
        .args([
            "status",
            "--tasks",
            "tasks.json",
            "--workers",
            "workers.json",
        ])
        .current_dir(&repo)
        .env_clear()
        .env("HOME", c.root.join("home"))
        .env("XDG_STATE_HOME", &c.state)
        .env("AF_REPO_DIR", repo.as_path())
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        format!(
            "state dir: {}",
            c.state.join("agentflow/some-repo").display()
        ),
        "stdout={stdout}"
    );
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: campaign/legacy-state-directories-can-be-migrated#migrate-moves-state-and-rewrites-the-launcher
#[test]
fn cli_migrate_moves_a_legacy_dir_and_its_launcher() {
    let c = Cli::new("migrate-cli");
    let legacy = c.root.join("launchpad");
    let src = legacy.join("state-demo");
    std::fs::create_dir_all(src.join("receipts")).unwrap();
    std::fs::write(src.join("run-state.json"), "{}").unwrap();
    std::fs::write(
        legacy.join("state-demo-launch.sh"),
        format!(
            "#!/bin/bash\nexport AF_STATE_DIR=\"{}\"\naf run\n",
            src.display()
        ),
    )
    .unwrap();
    let (code, out, err) = c.af_in(&legacy, &["campaign", "migrate", "state-demo"]);
    assert_eq!(code, 0, "stdout={out} stderr={err}");
    assert!(!src.exists(), "moved");
    let home = c.data.join("agentflow/campaigns/demo");
    let sh = std::fs::read_to_string(home.join("legacy-launch.sh")).unwrap();
    assert!(
        sh.contains(&format!(
            "AF_STATE_DIR=\"{}\"",
            c.state.join("agentflow/campaigns/demo").display()
        )),
        "{sh}"
    );
    assert!(
        home.join("launch.sh").is_file() && home.join("tasks.json").is_file(),
        "coherent home"
    );
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: config/environment-overrides#explicit-state-dir-is-unchanged
#[test]
fn cli_legacy_tf_state_dir_still_pins_and_warns() {
    // Regression guard: the XDG resolution must go through `af_var`, so the
    // deprecated TF_STATE_DIR twin keeps working (and warning) — not be
    // silently replaced by the XDG default.
    let c = Cli::new("tf-legacy");
    let out = std::process::Command::new(AF)
        .args(["status"])
        .current_dir(&c.root)
        .env_clear()
        .env("HOME", c.root.join("home"))
        .env("XDG_STATE_HOME", &c.state)
        .env("TF_STATE_DIR", c.root.join("pinned-by-tf"))
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        err.matches("warning: TF_STATE_DIR is deprecated").count(),
        1,
        "{err}"
    );
    assert!(
        err.contains("pinned-by-tf"),
        "the legacy value pins the dir: {err}"
    );
    assert!(!err.contains("agentflow/"), "no XDG path leaked in: {err}");
    let _ = std::fs::remove_dir_all(&c.root);
}

// spec: campaign/generated-launcher-pins-the-campaign-environment#launcher-resolves-to-the-campaign-state-dir
#[test]
fn cli_generated_launcher_smoke_runs_af() {
    let c = Cli::new("launch-smoke");
    c.af(&["campaign", "new", "demo"]);
    let home = c.data.join("agentflow/campaigns/demo");
    // The generated launcher runs `af` with the home's config; with the
    // empty scaffold af refuses (no workers) — which proves the script
    // executed `af`, found the pinned state dir and the home's files.
    let out = std::process::Command::new("bash")
        .arg(home.join("launch.sh"))
        .current_dir(&c.root) // location-independent: not the home
        .env_clear()
        .env("HOME", c.root.join("home"))
        .env("XDG_DATA_HOME", &c.data)
        .env("XDG_STATE_HOME", &c.state)
        .env("AF", AF) // the launcher's AF override points at the test binary
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(2),
        "af exits 2 on the empty scaffold: {err}"
    );
    assert!(
        err.contains("no enabled workers"),
        "af ran with the home's workers.json: {err}"
    );
    assert!(
        !err.contains("No such file"),
        "tasks/workers resolved via the home: {err}"
    );
    // The launcher mkdir -p'd the pinned state dir.
    assert!(c.state.join("agentflow/campaigns/demo").is_dir());
    let _ = std::fs::remove_dir_all(&c.root);
}
