//! Worktree cleanup + work preservation and the agent JSON log renderer.

use crate::state::now_ts;
use crate::worktree;
use std::path::Path;

pub(crate) fn cleanup(repo: &Path, wt: &worktree::Worktree) {
    worktree::remove(repo, wt);
}

/// T-AF-PRESERVE: cleanup for a NATIVE agent failure that has already run
/// [`preserve_and_note`]. When the archive reported work kept (`kept` is
/// non-empty — the agent really committed before dying at the turn cap /
/// timeout / provider error), remove ONLY the worktree dir so the attempt
/// branch and its commits stay durable for the next attempt: the retry
/// attaches to it as a gate-only retry (`materialize_worktree` detects the
/// durable branch) and never re-pays the agent. When preservation found
/// nothing to keep, drop branch + worktree exactly as before. The
/// at-most-one-cheap-gate-rerun bound is enforced upstream: a second gate
/// failure on reused work (the `reused` flag) archives the branch and runs
/// full `cleanup`, so genuinely wrong work still gets a fresh agent.
pub(crate) fn cleanup_after_preserved(repo: &Path, wt: &worktree::Worktree, kept: &str) {
    if kept.is_empty() {
        cleanup(repo, wt);
    } else {
        worktree::remove_worktree_only(repo, wt);
    }
}

/// Preserve an attempt's work before the cleanup that follows a failure:
/// commit any uncommitted change (a stall or a killed agent can leave a real
/// edit dirty) so it is durable on the attempt branch, then archive a COPY of
/// the branch tip under `<branch>-rejected-<now>` when the branch carries work
/// beyond the base branch. Returns the archived branch name, or `None` when
/// there is nothing to keep (no branch, zero commits ahead, detached HEAD) or
/// git refuses. Best-effort by construction: a failure here never replaces the
/// attempt's own failure reason. Shared by every failure arm so "the work
/// survives" holds on all of them.
fn preserve_work(
    repo: &Path,
    wt: &worktree::Worktree,
    base_branch: &str,
    id: &str,
    attempt: u32,
) -> Option<String> {
    let _ = worktree::commit_all(
        &wt.path,
        &format!("af: {id} attempt {attempt} — work preserved before cleanup"),
    );
    if !matches!(
        worktree::commits_ahead(repo, base_branch, &wt.branch),
        Ok(n) if n > 0
    ) {
        return None;
    }
    worktree::archive_branch(repo, &wt.branch, Some(attempt), now_ts())
}

/// Preserve an attempt's work and name it in the log, returning the failure
/// reason suffix `"; work kept on branch <name>"` (empty when there is
/// nothing to keep). Callers append it to their own reason after `cleanup`,
/// so a preserved attempt is discoverable from the receipt while a
/// preservation that yields `None` leaves the message byte-identical.
pub(crate) fn preserve_and_note(
    repo: &Path,
    wt: &worktree::Worktree,
    base_branch: &str,
    id: &str,
    attempt: u32,
    append: &mut impl FnMut(&str),
) -> String {
    match preserve_work(repo, wt, base_branch, id, attempt) {
        Some(name) => {
            append(&format!("-- work kept on branch {name}"));
            format!("; work kept on branch {name}")
        }
        None => String::new(),
    }
}

/// Log body for a JSON-mode agent run: the RENDERED transcript (raw JSONL
/// in the log would be a debuggability regression — the log is how a human
/// debugs an attempt), falling back to the raw stdout when nothing parsed
/// (a CLI that ignored `--mode json` stays visible), with stderr appended
/// verbatim — stderr is never parsed, it rides along exactly as the legacy
/// combined stream carried it. Pure for testing.
pub(crate) fn json_log_body(
    t: &crate::transcript::Transcript,
    stdout: &str,
    stderr: &str,
) -> String {
    let mut body = if t.rendered.trim().is_empty() {
        stdout.trim_end()
    } else {
        t.rendered.trim_end()
    }
    .to_string();
    if !stderr.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(stderr);
    }
    body
}
