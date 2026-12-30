//! Scope boundaries: changed paths of an attempt and the scope-violation
//! matcher shared by enforcement, reuse and recovery.

use std::path::Path;
use std::time::Duration;

/// Paths changed on the attempt branch relative to the base branch's
/// merge-base (three-dot diff, so concurrent base advances are ignored).
/// Trusted git op (af's own), so the full environment is inherited.
/// `pub(crate)` so `af recover` re-validates an archived branch's scope
/// through the SAME helper the attempt path uses.
pub(crate) fn changed_paths(wt_path: &Path, base_branch: &str) -> Result<Vec<String>, String> {
    let out = crate::subprocess::run(
        "git",
        &[
            "diff".to_string(),
            "--name-only".to_string(),
            format!("{base_branch}...HEAD"),
        ],
        Some(wt_path),
        &[],
        crate::subprocess::EnvMode::Inherit,
        Duration::from_secs(300),
    );
    if !out.passed() {
        return Err(format!(
            "cannot compute attempt diff ({base_branch}...HEAD): {}",
            out.combined().trim()
        ));
    }
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Changed paths no scope entry allows. An empty `scope` means "any file"
/// (current semantics). Uses the SAME matcher as the scheduler
/// (`crate::scheduler::scope_overlap`) so admission control and enforcement
/// agree on what "in scope" means. `pub(crate)` so `af recover` re-validates
/// an archived branch's scope against the scheduler's glob matcher.
pub(crate) fn scope_violations(changed: &[String], scope: &[String]) -> Vec<String> {
    if scope.is_empty() {
        return Vec::new();
    }
    changed
        .iter()
        .filter(|p| !scope.iter().any(|s| crate::scheduler::scope_overlap(p, s)))
        .cloned()
        .collect()
}
