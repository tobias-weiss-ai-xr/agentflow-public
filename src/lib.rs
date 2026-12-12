//! agentflow — parallel LLM task execution on isolated git worktrees.
//!
//! The orchestrator stays thin: it drives an OpenAI-compatible *agent CLI*
//! (`pi` or any `--provider/--model/-p @file` CLI) and the `git` CLI as
//! subprocesses. It never talks to LLM providers directly (ADR-1).
//!
//! See `docs/arc42/` for the architecture documentation.

pub mod campaign;
pub mod config;
pub mod cost;
pub mod decision;
pub mod director;
/// The evidence pack: one JSON document joining declaration, receipts,
/// journal and git facts of ONE task.
pub mod evidence;
pub mod execute;
/// Stable schema-v1 JSON Lines export of the selected cost ledger.
pub mod export;
pub mod gate;
pub mod harness;
pub mod mcp;
pub mod memory;
pub mod remote;
pub mod router;
pub mod run;
pub mod scheduler;
pub mod state;
pub mod subprocess;
pub mod transcript;
/// Pure version-composition rules for `af`.
pub mod version;
pub mod worktree;

pub use config::{Config, Settings, Task, TaskState, Worker, WorkerDefaults};
pub use state::{Receipt, StateStore, Store, TaskStatus};
