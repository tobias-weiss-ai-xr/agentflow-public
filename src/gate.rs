//! Acceptance gate runner: a shell command with scoped env and hard timeout.
//! exit 0 = pass (the task's runtime contract test).

use crate::state::GateProof;
use crate::subprocess::{self, CmdOut};
use sha2::{Digest, Sha256};
use std::path::Path;
#[cfg(windows)]
use std::sync::OnceLock;
use std::time::Duration;

/// Provenance proof of ONE gate run (spec: state/receipt-provenance): the
/// gate process's exit status (`None` when it was killed by the timeout and
/// never exited) plus a lowercase-hex SHA-256 and byte length of the gate's
/// COMBINED stdout+stderr — the exact byte stream whose tail a failed
/// receipt's `error` carries, so a proof and an `error` tail can be
/// reconciled against the same gate output.
pub fn gate_proof(out: &CmdOut) -> GateProof {
    let combined = out.combined();
    let sha256 = Sha256::digest(combined.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    GateProof {
        exit_code: out.code,
        sha256,
        bytes: combined.len() as u64,
    }
}

/// Preferred shell: `/bin/sh -c` on unix. On Windows, prefer a POSIX `sh`
/// (git-bash) when one is on PATH so that agent tool calls and gates can be
/// authored in POSIX shell — `cmd /C` mangles bash idioms (`.` is not a
/// command prefix, so `./prog` fails; `$(...)`, `;`, and single-quoted pipes
/// all break, which is exactly how three doc-consistency attempts died). The
/// probe is run once per process and cached; without a reachable `sh` the
/// Windows fallback is `cmd /C` as before.
pub fn shell() -> (&'static str, String) {
    #[cfg(windows)]
    {
        if posix_sh_available() {
            ("sh", "-c".to_string())
        } else {
            ("cmd", "/C".to_string())
        }
    }
    #[cfg(not(windows))]
    {
        ("sh", "-c".to_string())
    }
}

#[cfg(windows)]
fn posix_sh_available() -> bool {
    static AVAIL: OnceLock<bool> = OnceLock::new();
    *AVAIL.get_or_init(|| {
        std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .status()
            .is_ok()
    })
}

pub fn run_accept(
    accept: &str,
    cwd: &Path,
    env: &[(String, String)],
    timeout: Duration,
    replay: bool,
) -> CmdOut {
    let (shell, flag) = shell();
    let args = vec![flag, accept.to_string()];
    // Forward the replay-safety decision so gate scripts can assert it.
    // `AF_GATE_REPLAY` is canonical; the legacy `TF_GATE_REPLAY` twin is
    // kept so existing gate scripts keep working during the transition.
    let mut env: Vec<(String, String)> = env.to_vec();
    let replay_value = if replay { "1" } else { "0" }.to_string();
    env.push(("AF_GATE_REPLAY".to_string(), replay_value.clone()));
    env.push(("TF_GATE_REPLAY".to_string(), replay_value));
    // Gates are user-authored (trusted): full inherited environment.
    subprocess::run(
        shell,
        &args,
        Some(cwd),
        &env,
        crate::subprocess::EnvMode::Inherit,
        timeout,
    )
}

#[cfg(test)]
mod tests {
    #[allow(unused_imports)] // run_accept is only referenced by unix-gated tests
    use super::*;
    #[cfg(unix)]
    use crate::subprocess::CmdKind;

    #[cfg(unix)]
    #[test]
    // spec: lifecycle/gate-and-agent-tool-shell-selection
    fn gate_passes_on_exit_zero() {
        let out = run_accept("exit 0", Path::new("."), &[], Duration::from_secs(5), true);
        assert!(out.passed());
    }

    #[cfg(windows)]
    #[test]
    // spec: lifecycle/gate-and-agent-tool-shell-selection
    // spec: lifecycle/gate-and-agent-tool-shell-selection#bash-idiom-gate-passes-on-windows-with-git-bash
    fn windows_gate_runs_posix_shell_when_gitbash_present() {
        // git-bash is on the dev host's PATH: shell() must report sh so that
        // POSIX-authored gates work (the same gate died under cmd /C with
        // "'.' is not recognized" / single-quote-pipe split).
        let (shell, flag) = shell();
        assert_eq!(shell, "sh");
        assert_eq!(flag, "-c");
        let out = run_accept(
            "printf ok | grep -q ok && [ -n `echo x` ]",
            Path::new("."),
            &[],
            Duration::from_secs(15),
            true,
        );
        assert!(out.passed(), "posix gate should pass: {}", out.combined());
    }

    #[cfg(unix)]
    #[test]
    fn gate_fails_on_exit_nonzero() {
        let out = run_accept("exit 3", Path::new("."), &[], Duration::from_secs(5), true);
        assert_ne!(out.kind, CmdKind::Success);
        assert_eq!(out.code, Some(3));
    }

    #[cfg(unix)]
    #[test]
    fn gate_env_is_scoped_to_declared_pairs() {
        // Var injected via AF_GATE_ENV is visible; a random inherited var is not touched.
        let out = run_accept(
            "test \"$MY_GATE_VAR\" = hello",
            Path::new("."),
            &[("MY_GATE_VAR".to_string(), "hello".to_string())],
            Duration::from_secs(5),
            true,
        );
        assert!(out.passed(), "scoped env var reachable");
    }

    /// The proof of a hand-built `CmdOut` pins the digest: lowercase-hex
    /// SHA-256 of `combined()` and its exact byte length. A killed gate
    /// (`code: None`) proves as `exit_code: null`, exactly what the receipt
    /// serializes.
    #[test]
    fn gate_proof_digests_the_combined_output() {
        let out = CmdOut {
            kind: crate::subprocess::CmdKind::NonZero,
            code: Some(3),
            stdout: "line1\n".to_string(),
            stderr: "line2\n".to_string(),
        };
        let proof = gate_proof(&out);
        assert_eq!(proof.exit_code, Some(3));
        // combined() = stdout (trimmed) + "\n" + stderr = "line1\nline2\n".
        assert_eq!(proof.bytes, 12);
        assert_eq!(
            proof.sha256,
            "2751a3a2f303ad21752038085e2b8c5f98ecff61a2e4ebbd43506a941725be80"
        );
        // Lowercase hex, 64 digits.
        assert!(proof
            .sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        // A gate killed by the timeout never exited: the proof keeps null.
        let killed = CmdOut {
            kind: crate::subprocess::CmdKind::Timeout,
            code: None,
            stdout: String::new(),
            stderr: String::new(),
        };
        let proof = gate_proof(&killed);
        assert_eq!(proof.exit_code, None);
        assert_eq!(proof.bytes, 0);
        assert_eq!(
            proof.sha256, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "the digest covers the empty combined output"
        );
    }
}
