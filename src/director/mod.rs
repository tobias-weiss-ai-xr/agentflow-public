//! Director — the advisory control loop for goal-directed campaigns
//! (spec: `director/*`, change `2026-11-28-director-control-loop`).
//!
//! A campaign may declare a `goal` with a `director` worker. `af run` then
//! consults that model ONLY at decision points (deadlock, a task exhausting
//! its retries, all tasks done but the done gate failing, a cost fraction
//! crossed, every `check_every_rounds` rounds), applies the typed actions it
//! answers with after validation, and journals every consultation. The
//! director can never bypass an accept gate, a merge, or the done gate: it
//! only edits the campaign's task list and run-state, and every edit flows
//! through the ordinary hot-reload → DAG → gate → merge pipeline.
//!
//! Submodules:
//! - [`actions`]: the action protocol — parse, validate (pure), apply.
//! - [`prompt`]: the consultation request (prompt) and its transport.
//! - [`journal`]: the append-only `director.jsonl` record.
//! - [`control`]: the per-decision-point entry the run loop calls.

pub mod actions;
pub mod control;
pub mod journal;
pub mod prompt;

pub use self::actions::{Action, Budget, Entry, TasksDoc, Verdict};
pub use self::control::reason;
pub use self::control::{campaign_spend_usd, dry_run_lines, Consulted, Control, DIRECTOR_TASK_ID};
pub use self::journal::{Journal, Record};
