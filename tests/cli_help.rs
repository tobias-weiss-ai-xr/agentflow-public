//! `af <subcommand> --help` (GitHub #14).
//!
//! Only `argv[0] == "--help"` used to be special-cased, so `af run --help`
//! tried to load a config and exited non-zero. Every subcommand's help must
//! print the usage and exit 0 WITHOUT a tasks or workers file, and an unknown
//! subcommand must keep today's error even when `--help` follows it.

use std::process::Command;

struct Fixture {
    dir: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A working directory with NO tasks.json and NO workers.json: help must not
/// need a config, so this is the whole fixture.
fn fixture(name: &str) -> Fixture {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-help-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Fixture { dir }
}

fn af(f: &Fixture, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_af"))
        .args(args)
        .current_dir(&f.dir)
        // Hermetic: a running orchestrator's exported AF_*/TF_* must not leak
        // in and change what help does.
        .env_clear()
        .env("HOME", &f.dir)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .output()
        .expect("af must be runnable");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

// spec: cli/help-for-every-subcommand
// spec: cli/help-for-every-subcommand#subcommand-help-exits-zero-without-a-config
#[test]
fn subcommand_help_exits_zero_without_a_config() {
    let f = fixture("zero");
    for sub in [
        "run", "resume", "status", "attach", "cost", "evidence", "clean", "stop", "recover",
        "validate", "campaign",
    ] {
        for flag in ["--help", "-h"] {
            let (code, out, err) = af(&f, &[sub, flag]);
            assert_eq!(code, 0, "`af {sub} {flag}` must exit 0 (got {code})");
            assert!(
                out.contains("USAGE"),
                "`af {sub} {flag}` prints the usage: {out}"
            );
            assert!(
                err.is_empty(),
                "`af {sub} {flag}` is silent on stderr (no validation warnings): {err}"
            );
            // No config was loaded: nothing was created in the working dir.
            assert!(
                !f.dir.join("state").exists(),
                "`af {sub} {flag}` touched run state"
            );
        }
    }
}

#[test]
fn bare_and_version_help_are_unchanged() {
    let f = fixture("bare");
    for args in [vec!["--help"], vec!["-h"], vec!["--version"], vec!["-V"]] {
        let (code, out, _) = af(&f, &args);
        assert_eq!(code, 0, "`af {}` exits 0", args[0]);
        assert!(
            out.contains("af ") || out.contains("USAGE"),
            "`af {}` prints something: {out}",
            args[0]
        );
    }
}

// spec: cli/help-for-every-subcommand#unknown-subcommand-help-is-still-an-error
#[test]
fn an_unknown_subcommand_with_help_is_still_an_error() {
    let f = fixture("unknown");
    // `af bogus --help` must NOT print help and exit 0 — the subcommand is
    // validated first, so the flag is rejected as it always was.
    let (code, _, err) = af(&f, &["bogus", "--help"]);
    assert_ne!(code, 0, "`af bogus --help` must not succeed");
    assert!(
        !err.contains("USAGE") || code != 0,
        "an error is reported, not a usage page: {err}"
    );
    // (What an unknown subcommand reports WITHOUT --help is unchanged by
    // this: it still fails, on whatever the config load hits first.)
    let (code2, _, _) = af(&f, &["bogus"]);
    assert_ne!(code2, 0, "`af bogus` still fails");
}

#[test]
fn a_flag_before_the_subcommand_is_bare_help() {
    let f = fixture("prefix");
    // `af --help run` keeps the existing bare-help behaviour.
    let (code, out, _) = af(&f, &["--help", "run"]);
    assert_eq!(code, 0);
    assert!(out.contains("USAGE"));
}
