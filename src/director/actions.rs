//! Director action protocol (spec: director/director-responses-are-typed-actions,
//! director/director-actions-are-validated-before-they-take-effect,
//! director/director-autonomy-is-bounded).
//!
//! Three pure-ish layers, each unit-tested in isolation:
//!
//! 1. [`parse`] — the response text → typed [`Action`]s. Tolerant: prose
//!    around a JSON array, a fenced ```json block, a single object, unknown
//!    kinds and missing fields all degrade to "ignored entry", never to a
//!    run failure.
//! 2. [`Eval::evaluate`] — pure validation against the campaign config, the
//!    run-state and the hard [`Budget`] counters. Produces a [`Verdict`]
//!    per entry (`applied` or `ignored` + reason).
//! 3. [`TasksDoc`] — the in-memory `tasks.json` the applied actions mutate;
//!    [`TasksDoc::write_to`] renders, re-parses (an unloadable document is
//!    refused) and installs it atomically. Run-state changes
//!    ([`StateChange`]) are returned to the caller to commit after the file
//!    write succeeded.

use crate::config::TaskState;
use crate::config::{Config, DirectorConfig, Priority, TasksFile, Worker};
use crate::state::TaskStatus;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

// ---------------------------------------------------------------------------
// Protocol types
// ---------------------------------------------------------------------------

/// Recognized action kinds, tagged by `"kind"` in the response's JSON array.
/// There is deliberately no kind for marking a task done, merging, editing
/// the goal or bypassing a gate (spec: director-actions-are-validated…).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    AddTask(NewTask),
    ReviseTask(Box<Revise>),
    RetryWithHint {
        id: String,
        hint: String,
    },
    SpawnSubtask(NewTask),
    RequestBudget {
        #[serde(default)]
        add_rounds: Option<u32>,
        #[serde(default)]
        add_new_tasks: Option<u32>,
        #[serde(default)]
        add_cost_usd: Option<f64>,
    },
    DeclareDone,
    GiveUp {
        #[serde(default)]
        reason: Option<String>,
    },
}

impl Action {
    /// The wire name of this action's kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Action::AddTask(_) => "add_task",
            Action::ReviseTask(_) => "revise_task",
            Action::RetryWithHint { .. } => "retry_with_hint",
            Action::SpawnSubtask(_) => "spawn_subtask",
            Action::RequestBudget { .. } => "request_budget",
            Action::DeclareDone => "declare_done",
            Action::GiveUp { .. } => "give_up",
        }
    }
}

/// Payload of `add_task` / `spawn_subtask`. Serializes compactly (absent
/// optionals omitted) so the director's additions read like hand-written
/// entries in `tasks.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewTask {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deps: Vec<String>,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub accept: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_prose: Option<String>,
}

/// Payload of `revise_task`: `id` plus the fields to change. Only the keys
/// in [`Revise::ALLOWED`] may change; anything else the director sent is
/// captured by `extra` so validation can refuse it BY NAME.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Revise {
    pub id: String,
    #[serde(default)]
    pub scope: Option<Vec<String>>,
    #[serde(default)]
    pub accept: Option<String>,
    #[serde(default)]
    pub acceptance_prose: Option<String>,
    /// A string or an array of strings — the task schema's `context`
    /// shapes; written through verbatim.
    #[serde(default)]
    pub context: Option<Value>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub priority: Option<Priority>,
    /// Every key outside the allowed set (captured with `flatten`).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Revise {
    /// The fields a `revise_task` may change (spec: …-before-they-take-effect).
    pub const ALLOWED: &'static [&'static str] = &[
        "scope",
        "accept",
        "acceptance_prose",
        "context",
        "title",
        "priority",
    ];

    /// The allowed changes as a JSON object patch (absent fields omitted).
    fn patch(&self) -> Map<String, Value> {
        let mut m = Map::new();
        if let Some(s) = &self.scope {
            m.insert(
                "scope".into(),
                Value::Array(s.iter().cloned().map(Value::String).collect()),
            );
        }
        if let Some(a) = &self.accept {
            m.insert("accept".into(), Value::String(a.clone()));
        }
        if let Some(p) = &self.acceptance_prose {
            m.insert("acceptance_prose".into(), Value::String(p.clone()));
        }
        if let Some(c) = &self.context {
            m.insert("context".into(), c.clone());
        }
        if let Some(t) = &self.title {
            m.insert("title".into(), Value::String(t.clone()));
        }
        if let Some(p) = &self.priority {
            if let Ok(v) = serde_json::to_value(p) {
                m.insert("priority".into(), v);
            }
        }
        m
    }
}

/// One entry of the parsed response: a typed action, or an entry that could
/// not be typed (unknown kind, missing field, not an object).
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Action(Action),
    Invalid { kind: String, reason: String },
}

/// Result of [`parse`]: the entries in response order plus, when nothing
/// could be typed at all, why.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Parsed {
    pub entries: Vec<Entry>,
    /// `Some(reason)` when the response carried no JSON array/object at all.
    pub unparseable: Option<String>,
}

/// Parse a director response. Tolerant on purpose (spec: …-typed-actions):
/// the whole text, a fenced ```json block, the widest `[`…`]` span, or a
/// single `{…}` object are all accepted; every element that is not a
/// well-formed action becomes an [`Entry::Invalid`].
pub fn parse(raw: &str) -> Parsed {
    let text = strip_fences(raw);
    let candidates = json_candidates(&text);
    let array = candidates
        .into_iter()
        .find_map(|c| match serde_json::from_str::<Value>(&c) {
            Ok(Value::Array(items)) => Some(Ok(items)),
            Ok(obj @ Value::Object(_)) => Some(Err(obj)),
            _ => None,
        });
    let items: Vec<Value> = match array {
        Some(Ok(items)) => items,
        Some(Err(obj)) => vec![obj],
        None => {
            return Parsed {
                entries: Vec::new(),
                unparseable: Some("response is not a JSON array of actions".to_string()),
            };
        }
    };
    let mut entries = Vec::new();
    for item in items {
        entries.push(type_entry(item));
    }
    Parsed {
        entries,
        unparseable: None,
    }
}

/// Remove Markdown code fences (```json … ```), keeping the inner text.
fn strip_fences(raw: &str) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    for line in raw.lines() {
        let t = line.trim_start();
        if t.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || !t.is_empty() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// JSON-looking spans of `text`, most specific first: the whole trimmed
/// text, then the widest `[`…`]` span, then the widest `{`…`}` span.
fn json_candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
    if let (Some(a), Some(b)) = (trimmed.find('['), trimmed.rfind(']')) {
        if b > a {
            out.push(trimmed[a..=b].to_string());
        }
    }
    if let (Some(a), Some(b)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if b > a {
            out.push(trimmed[a..=b].to_string());
        }
    }
    out
}

/// Type ONE array element: an object with a string `kind` becomes an
/// [`Action`] or an invalid entry naming what went wrong.
fn type_entry(item: Value) -> Entry {
    let kind = item
        .get("kind")
        .and_then(|k| k.as_str())
        .unwrap_or("")
        .to_string();
    if kind.is_empty() {
        return Entry::Invalid {
            kind: "(none)".to_string(),
            reason: if item.is_object() {
                "missing kind".to_string()
            } else {
                "entry is not an object".to_string()
            },
        };
    }
    match serde_json::from_value::<Action>(item) {
        Ok(a) => Entry::Action(a),
        Err(e) => {
            let known = [
                "add_task",
                "revise_task",
                "retry_with_hint",
                "spawn_subtask",
                "request_budget",
                "declare_done",
                "give_up",
            ];
            let reason = if known.contains(&kind.as_str()) {
                format!("invalid action: {e}")
            } else {
                "unknown kind".to_string()
            };
            Entry::Invalid { kind, reason }
        }
    }
}

// ---------------------------------------------------------------------------
// Budget (spec: director/director-autonomy-is-bounded)
// ---------------------------------------------------------------------------

/// Hard counters carried across the run's consultations. Constructed from
/// the declared limits; every applied action and every consultation bumps
/// exactly one number.
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    pub rounds_used: u32,
    pub max_rounds: u32,
    pub tasks_added: u32,
    pub max_new_tasks: u32,
    /// The director's own measured spend, USD (summed from `__director__`
    /// receipts by the caller).
    pub spent_usd: f64,
    /// The declared `max_cost_usd`, plus any granted `add_cost_usd`.
    pub max_cost_usd: Option<f64>,
}

impl Budget {
    pub fn from_director(d: &DirectorConfig) -> Budget {
        Budget {
            rounds_used: 0,
            max_rounds: d.rounds(),
            tasks_added: 0,
            max_new_tasks: d.new_tasks(),
            spent_usd: 0.0,
            max_cost_usd: d.cost_cap(),
        }
    }

    /// May the director be consulted right now? `Err` names the exhausted
    /// limit (`rounds_exhausted` / `cost_budget`) — the journal reason the
    /// loop records instead of a consultation.
    pub fn may_consult(&self) -> Result<(), &'static str> {
        if self.rounds_used >= self.max_rounds {
            return Err("rounds_exhausted");
        }
        if self.max_cost_usd.is_some_and(|cap| self.spent_usd > cap) {
            return Err("cost_budget");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Validation (pure) + in-memory application
// ---------------------------------------------------------------------------

/// A run-state change a validated action asks for. Committed by the caller
/// only after `tasks.json` was installed successfully.
#[derive(Debug, Clone, PartialEq)]
pub enum StateChange {
    RetryWithHint {
        id: String,
        hint: String,
        budget: u32,
    },
}

/// What happened to one action: `applied`, or ignored with a `reason`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    pub kind: String,
    pub applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub summary: String,
    #[serde(skip)]
    pub state: Option<StateChange>,
}

impl Verdict {
    fn ignored(kind: &str, reason: impl Into<String>) -> Verdict {
        Verdict {
            kind: kind.to_string(),
            applied: false,
            reason: Some(reason.into()),
            summary: format!("{kind} ignored"),
            state: None,
        }
    }

    fn applied(kind: &str, summary: impl Into<String>) -> Verdict {
        Verdict {
            kind: kind.to_string(),
            applied: true,
            reason: None,
            summary: summary.into(),
            state: None,
        }
    }
}

/// The working set one response is evaluated against: the CURRENT config,
/// the run-state, the `tasks.json` document (mutated in memory by applied
/// actions) and the budget counters. No I/O happens here.
/// The first scope entry that neither exists in `root` nor sits directly
/// inside an existing directory of it, as a reason string. Pure over the
/// filesystem so the rule is testable without a git repo.
pub(crate) fn ungrounded_scope(root: &std::path::Path, scope: &[String]) -> Option<String> {
    use std::path::Path;
    for entry in scope {
        let rel = entry.trim().trim_end_matches('/');
        if rel.is_empty() {
            continue;
        }
        if root.join(rel).exists() {
            continue;
        }
        // A new file/dir directly inside an existing directory is fine (a new
        // module, a new `src/plugins/`); a path whose own directory does not
        // exist describes a layout the repo does not have.
        let parent = Path::new(rel)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        if !root.join(&parent).is_dir() {
            return Some(format!(
                "scope `{entry}`: no such path, and `{parent}` is not a directory in the repo —  \
                 scope entries must be existing paths, or new files/dirs directly inside an existing directory"
            ));
        }
    }
    None
}

/// Render the author's accept template for one task: `{{ID}}` and `{{SCOPE}}`
/// (the scope entries, space-joined).
fn render_accept(template: &str, id: &str, scope: &[String]) -> String {
    template
        .replace("{{ID}}", id)
        .replace("{{SCOPE}}", &scope.join(" "))
}

pub struct Eval<'a> {
    cfg: &'a Config,
    status: &'a HashMap<String, TaskStatus>,
    doc: &'a mut TasksDoc,
    budget: &'a mut Budget,
    global_cost_cap: Option<f64>,
    /// A triage consult: the worker's own verdict asked for the spec to be
    /// revised, so a revise — gate included — rides the existing rails.
    triage: bool,
    /// The repo added tasks run in (the campaign's default repo): their scope
    /// entries are checked against it. `None` = no check (tests, dry runs).
    repo_root: Option<std::path::PathBuf>,
}

impl<'a> Eval<'a> {
    pub fn new(
        cfg: &'a Config,
        status: &'a HashMap<String, TaskStatus>,
        doc: &'a mut TasksDoc,
        budget: &'a mut Budget,
    ) -> Self {
        Eval {
            cfg,
            status,
            doc,
            budget,
            global_cost_cap: None,
            triage: false,
            repo_root: None,
        }
    }

    /// Ground added tasks' scopes in this repo.
    pub fn in_repo(mut self, root: std::path::PathBuf) -> Self {
        self.repo_root = Some(root);
        self
    }

    pub fn in_triage(mut self, triage: bool) -> Self {
        self.triage = triage;
        self
    }

    /// The campaign's global cost ceiling, if the environment declares one.
    /// `request_budget`'s `add_cost_usd` may not push the director's cap past
    /// it (spec: director-autonomy-is-bounded).
    pub fn with_global_cost_cap(mut self, cap: Option<f64>) -> Self {
        self.global_cost_cap = cap;
        self
    }

    /// Validate + apply (in memory) ONE entry.
    pub fn evaluate(&mut self, entry: Entry) -> Verdict {
        match entry {
            Entry::Invalid { kind, reason } => Verdict::ignored(&kind, reason),
            Entry::Action(a) => match a {
                Action::AddTask(n) => self.eval_new_task("add_task", n),
                Action::SpawnSubtask(n) => self.eval_new_task("spawn_subtask", n),
                Action::ReviseTask(r) => self.eval_revise(*r),
                Action::RetryWithHint { id, hint } => self.eval_retry(id, hint),
                Action::RequestBudget {
                    add_rounds,
                    add_new_tasks,
                    add_cost_usd,
                } => self.eval_request_budget(add_rounds, add_new_tasks, add_cost_usd),
                // Advisory only: the done gate decides, the loop reads the
                // verdict's kind. Nothing to mutate.
                Action::DeclareDone => Verdict::applied(
                    "declare_done",
                    "declared done (the done gate still decides)",
                ),
                Action::GiveUp { reason } => Verdict::applied(
                    "give_up",
                    match reason {
                        Some(r) if !r.trim().is_empty() => format!("gave up: {}", r.trim()),
                        _ => "gave up".to_string(),
                    },
                ),
            },
        }
    }

    /// `goal.director.new_task_accept`, when the campaign has one.
    fn accept_template(&self) -> Option<&'a str> {
        self.cfg
            .goal
            .as_ref()?
            .director
            .as_ref()?
            .new_task_accept
            .as_deref()
            .filter(|t| !t.trim().is_empty())
    }

    /// A Running/Ready task whose scope overlaps `n`'s while `n` does not
    /// (transitively) depend on it. Done/Failed tasks and tasks without a
    /// status (never scheduled) own nothing — seeds scope whole directories.
    fn live_scope_owner(&self, n: &NewTask) -> Option<(&str, String)> {
        use crate::scheduler::scope_overlap;
        let chain = self.dep_chain(n);
        let ns: Vec<&str> = n.scope.iter().map(String::as_str).collect();
        self.doc.tasks().find_map(|t| {
            let id = t.get("id")?.as_str()?;
            let state = match self.status.get(id) {
                Some(TaskStatus {
                    state: state @ (TaskState::Running | TaskState::Ready),
                    ..
                }) => {
                    format!("{state:?}")
                }
                _ => return None,
            };
            if chain.iter().any(|c| c == id) {
                return None;
            }
            let os: Vec<&str> = t
                .get("scope")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            // An empty scope means "any file" (config semantics).
            let hit = os.is_empty() || ns.iter().any(|a| os.iter().any(|b| scope_overlap(a, b)));
            hit.then_some((id, state))
        })
    }

    /// `n`'s deps plus everything they (transitively) depend on.
    fn dep_chain(&self, n: &NewTask) -> Vec<String> {
        let mut chain: Vec<String> = n.deps.clone();
        let mut i = 0;
        while i < chain.len() {
            let deps: Vec<String> = self
                .doc
                .tasks()
                .find(|t| t.get("id").and_then(Value::as_str) == Some(chain[i].as_str()))
                .and_then(|t| t.get("deps"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            for d in deps {
                if !chain.contains(&d) {
                    chain.push(d);
                }
            }
            i += 1;
        }
        chain
    }

    fn eval_new_task(&mut self, kind: &str, mut n: NewTask) -> Verdict {
        let id = n.id.trim();
        if id.is_empty() {
            return Verdict::ignored(kind, "empty id");
        }
        // The author's accept template, when the campaign has one, IS the gate
        // of every task added here; the director's own `accept` is not consulted.
        let template = self.accept_template();
        if let Some(t) = template {
            n.accept = Some(render_accept(t, id, &n.scope));
        }
        // A 2026-12-02 campaign: 24 added tasks with ids like "t hosts shapes
        // float box" — every attempt died at `git worktree add`.
        if !crate::config::valid_task_id(id) {
            return Verdict::ignored(
                kind,
                "id must match [A-Za-z0-9][A-Za-z0-9._-]* (max 64) — it becomes a branch name",
            );
        }
        if self.doc.has_task(id) {
            return Verdict::ignored(kind, "duplicate id");
        }
        if n.scope.iter().all(|s| s.trim().is_empty()) {
            return Verdict::ignored(kind, "empty scope");
        }
        // Campaign lesson: six added tasks scoped to invented layouts (`engine/
        // src/model.rs` at the repo root) — nothing there is compiled. The
        // director consults without tools and never sees the repo; this is
        // where its guesses meet it.
        if let Some(root) = &self.repo_root {
            if let Some(bad) = ungrounded_scope(root, &n.scope) {
                return Verdict::ignored(kind, bad);
            }
        }
        if template.is_none() && n.accept.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return Verdict::ignored(kind, "missing accept");
        }
        // A dep on an unknown task would be permanently blocked — a wasted
        // slot of the new-task budget; deps on tasks added EARLIER in this
        // same response are fine (the document already lists them).
        if let Some(d) = n
            .deps
            .iter()
            .map(String::as_str)
            .find(|d| !self.doc.has_task(d))
        {
            return Verdict::ignored(kind, format!("unknown dep {d}"));
        }
        if let Some((other, live)) = self.live_scope_owner(&n) {
            return Verdict::ignored(
                kind,
                format!(
                    "scope overlaps live task {other} ({live}) and does not depend on it — the scheduler \
                     would hold it, then it would re-do that task's work; add a dep, or scope it apart"
                ),
            );
        }
        if self.budget.tasks_added >= self.budget.max_new_tasks {
            return Verdict::ignored(kind, "new_task_budget");
        }
        self.doc.add_task(&n);
        self.budget.tasks_added += 1;
        Verdict::applied(kind, format!("added task {id}"))
    }

    fn eval_revise(&mut self, r: Revise) -> Verdict {
        let kind = "revise_task";
        if let Some(field) = r.extra.keys().min() {
            return Verdict::ignored(kind, format!("protected field {field}"));
        }
        let patch = r.patch();
        let Some(s) = self.status.get(&r.id) else {
            return Verdict::ignored(kind, "unknown task");
        };
        if s.state == TaskState::Done {
            return Verdict::ignored(kind, "task done");
        }
        // The gate is the campaign author's contract. Only a triage consult —
        // the worker's verdict asked for the spec to be revised — may replace
        // it once the task has been attempted; otherwise the director plans
        // around a gate, it does not replace one.
        let frozen = !self.triage && s.attempts > 0 && patch.contains_key("accept");
        let mut patch = patch;
        if frozen {
            patch.remove("accept");
        }
        // A task whose gate IS the author's template keeps it: a revise may
        // move it (scope, title, deps …), never swap the gate. A new scope
        // re-renders the template, so gate and scope cannot drift apart.
        let mut templated = false;
        if let (Some(t), Some(task)) = (self.accept_template(), self.cfg.by_id.get(&r.id)) {
            if task.accept.as_deref() == Some(render_accept(t, &r.id, &task.scope).as_str()) {
                templated = true;
                let scope = r.scope.clone().unwrap_or_else(|| task.scope.clone());
                patch.insert(
                    "accept".into(),
                    Value::String(render_accept(t, &r.id, &scope)),
                );
            }
        }
        if patch.is_empty() {
            return Verdict::ignored(
                kind,
                if frozen {
                    "accept frozen after the first attempt"
                } else if templated {
                    "gate is the author's template (new_task_accept)"
                } else {
                    "nothing to change"
                },
            );
        }
        if r.scope
            .as_ref()
            .is_some_and(|v| v.iter().all(|s| s.trim().is_empty()))
        {
            return Verdict::ignored(kind, "empty scope");
        }
        if r.context.as_ref().is_some_and(|c| !context_shape_ok(c)) {
            return Verdict::ignored(kind, "invalid context");
        }
        if !self.doc.has_task(&r.id) {
            return Verdict::ignored(kind, "unknown task");
        }
        let fields: Vec<String> = patch.keys().cloned().collect();
        self.doc.revise(&r.id, patch);
        Verdict::applied(
            kind,
            format!(
                "revised task {} ({}){}",
                r.id,
                fields.join(", "),
                if frozen {
                    " — accept kept: frozen after the first attempt"
                } else {
                    ""
                }
            ),
        )
    }

    fn eval_retry(&mut self, id: String, hint: String) -> Verdict {
        let kind = "retry_with_hint";
        let Some(s) = self.status.get(id.trim()) else {
            return Verdict::ignored(kind, "unknown task");
        };
        if hint.trim().is_empty() {
            return Verdict::ignored(kind, "empty hint");
        }
        if s.state != TaskState::Failed {
            return Verdict::ignored(kind, "not exhausted");
        }
        if s.hint_budget.is_some() {
            // Already re-armed once: at most `2 × max_attempts` per task.
            return Verdict::ignored(kind, "retry_budget");
        }
        let budget = self.cfg.defaults.max_attempts;
        Verdict {
            kind: kind.to_string(),
            applied: true,
            reason: None,
            summary: format!("retried {id} with hint"),
            state: Some(StateChange::RetryWithHint {
                id: id.trim().to_string(),
                hint: hint.trim().to_string(),
                budget,
            }),
        }
    }

    fn eval_request_budget(
        &mut self,
        add_rounds: Option<u32>,
        add_new_tasks: Option<u32>,
        add_cost_usd: Option<f64>,
    ) -> Verdict {
        let kind = "request_budget";
        if add_rounds.is_none() && add_new_tasks.is_none() && add_cost_usd.is_none() {
            return Verdict::ignored(kind, "nothing requested");
        }
        if let Some(x) = add_cost_usd {
            let total = self.budget.max_cost_usd.unwrap_or(0.0) + x;
            if self.global_cost_cap.is_some_and(|cap| total > cap) {
                return Verdict::ignored(kind, "budget exceeded");
            }
            self.budget.max_cost_usd = Some(total);
        }
        self.budget.max_rounds = self
            .budget
            .max_rounds
            .saturating_add(add_rounds.unwrap_or(0));
        self.budget.max_new_tasks = self
            .budget
            .max_new_tasks
            .saturating_add(add_new_tasks.unwrap_or(0));
        Verdict::applied(kind, "granted budget")
    }
}

/// `context` must be a string or an array of strings (the task schema's
/// two shapes); anything else is ignored rather than written into the file.
fn context_shape_ok(c: &Value) -> bool {
    match c {
        Value::String(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        _ => false,
    }
}

/// Commit a validated run-state change: the task goes back to `Ready` with
/// its attempt count kept, the hint stored and the extra attempts granted.
pub fn commit(change: &StateChange, status: &mut HashMap<String, TaskStatus>) {
    match change {
        StateChange::RetryWithHint { id, hint, budget } => {
            let s = status.entry(id.clone()).or_default();
            s.state = TaskState::Ready;
            s.hint = Some(hint.clone());
            s.hint_budget = Some(*budget);
        }
    }
}

// ---------------------------------------------------------------------------
// tasks.json document
// ---------------------------------------------------------------------------

/// The campaign's `tasks.json` as an in-memory JSON document. Mutations
/// touch ONLY the affected task entries, so every other task keeps its exact
/// JSON — including keys the loader does not model. [`TasksDoc::write_to`]
/// re-parses the rendered text before installing it.
#[derive(Debug, Clone, Default)]
pub struct TasksDoc {
    root: Value,
}

impl TasksDoc {
    /// Read + parse `tasks.json`. A file without a `tasks` array is refused.
    pub fn load(path: &Path) -> Result<TasksDoc, String> {
        let raw =
            std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        TasksDoc::parse(&raw)
    }

    /// Parse document text (pure).
    pub fn parse(raw: &str) -> Result<TasksDoc, String> {
        let root: Value =
            serde_json::from_str(raw).map_err(|e| format!("parse tasks.json: {e}"))?;
        if !root.get("tasks").is_some_and(Value::is_array) {
            return Err("tasks.json has no tasks array".to_string());
        }
        Ok(TasksDoc { root })
    }

    /// The document as pretty JSON — the shape `write_to` installs.
    pub fn render(&self) -> String {
        serde_json::to_string_pretty(&self.root).unwrap_or_else(|_| "{}".to_string())
    }

    /// Ids of every task in the document, in file order.
    pub fn task_ids(&self) -> Vec<String> {
        self.tasks()
            .filter_map(|t| t.get("id").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    pub fn has_task(&self, id: &str) -> bool {
        self.task_ids().iter().any(|i| i == id)
    }

    fn tasks(&self) -> impl Iterator<Item = &Value> {
        self.root
            .get("tasks")
            .and_then(Value::as_array)
            .map(|a| a.iter())
            .into_iter()
            .flatten()
    }

    /// Append a task (pure, in memory).
    pub fn add_task(&mut self, n: &NewTask) {
        let v = serde_json::to_value(n).unwrap_or(Value::Null);
        if let Some(arr) = self.root.get_mut("tasks").and_then(Value::as_array_mut) {
            arr.push(v);
        }
    }

    /// Set `patch`'s keys on the task with `id` (pure, in memory).
    pub fn revise(&mut self, id: &str, patch: Map<String, Value>) {
        let Some(arr) = self.root.get_mut("tasks").and_then(Value::as_array_mut) else {
            return;
        };
        for t in arr.iter_mut() {
            if t.get("id").and_then(Value::as_str) == Some(id) {
                if let Some(obj) = t.as_object_mut() {
                    obj.extend(patch.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
        }
    }

    /// Expose the root for tests that need to inject a deliberately broken
    /// entry.
    #[cfg(test)]
    pub(crate) fn root_mut(&mut self) -> &mut Value {
        &mut self.root
    }

    /// The rendered document must load through the ordinary loader with the
    /// campaign's workers — a write that `af validate` would reject is
    /// refused here (spec: …-before-they-take-effect).
    pub fn check_loadable(&self, workers: &[Worker]) -> Result<TasksFile, String> {
        let text = self.render();
        let tf: TasksFile =
            serde_json::from_str(&text).map_err(|e| format!("director write unloaded: {e}"))?;
        crate::config::validate(&tf.tasks, workers)
            .map_err(|e| format!("director write would not validate: {e}"))?;
        Ok(tf)
    }

    /// Render → re-parse + `validate` check against `workers` → temp file +
    /// rename over `path` (same directory, so the rename is atomic on every
    /// platform). The mtime change is what the run loop's hot-reload keys on.
    pub fn write_to(&self, path: &Path, workers: &[Worker]) -> Result<(), String> {
        self.check_loadable(workers)?;
        let text = self.render();
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "tasks.json".to_string());
        crate::state::atomic_write(dir, &name, text.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))
    }
}

/// Run-state facts the request prompt lists per task: id, title, status,
/// attempts and the first line of the last error (spec:
/// director/director-request-carries-the-campaign-state).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskFact {
    pub id: String,
    pub title: String,
    pub status: String,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Summarize the campaign's tasks for the request/journal. Pure.
pub fn task_facts(
    cfg: &Config,
    status: &HashMap<String, TaskStatus>,
) -> BTreeMap<String, TaskFact> {
    cfg.tasks
        .iter()
        .map(|t| {
            let s = status.get(&t.id);
            (
                t.id.clone(),
                TaskFact {
                    id: t.id.clone(),
                    title: t.title.clone(),
                    status: format!("{:?}", s.map(|s| &s.state).unwrap_or(&TaskState::Ready))
                        .to_lowercase(),
                    attempts: s.map(|s| s.attempts).unwrap_or(0),
                    last_error: s.and_then(|s| s.last_error.as_deref()).and_then(first_line),
                },
            )
        })
        .collect()
}

/// First line of `s`, trimmed; `None` for an empty/blank string.
pub fn first_line(s: &str) -> Option<String> {
    let l = s.lines().next()?.trim().to_string();
    if l.is_empty() {
        None
    } else {
        Some(l)
    }
}

// ---------------------------------------------------------------------------
// Unit tests (in-file: llvm-cov credits only in-process coverage)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn director(max_rounds: u32, max_new_tasks: u32) -> DirectorConfig {
        serde_json::from_str(&format!(
            r#"{{"worker":"w1","max_rounds":{max_rounds},"max_new_tasks":{max_new_tasks}}}"#
        ))
        .unwrap()
    }

    fn cfg_of(tasks_json: &str) -> Config {
        let tf: TasksFile = serde_json::from_str(tasks_json).unwrap();
        Config {
            tasks: tf.tasks.clone(),
            by_id: tf.tasks.iter().map(|t| (t.id.clone(), t.clone())).collect(),
            ..Default::default()
        }
    }

    fn workers_of() -> Vec<Worker> {
        serde_json::from_str::<Vec<Worker>>(
            r#"[{"name":"w1","provider":"openai","model":"m","enabled":true}]"#,
        )
        .unwrap()
    }

    fn status_of(pairs: &[(&str, TaskState, u32)]) -> HashMap<String, TaskStatus> {
        pairs
            .iter()
            .map(|(id, st, n)| {
                (
                    id.to_string(),
                    TaskStatus {
                        state: st.clone(),
                        attempts: *n,
                        ..Default::default()
                    },
                )
            })
            .collect()
    }

    const TASKS: &str = r#"{ "_meta": {"campaign": "x"}, "tasks": [
        {"id":"t1","title":"one","deps":[],"scope":["src/"],"accept":"true"},
        {"id":"t2","title":"two","deps":["t1"],"scope":["docs/"],"accept":"true"},
        {"id":"t3","title":"three","deps":[],"scope":["docs/"],"readonly":true,"touch":["docs/"]}
    ] }"#;

    fn eval_all_as(
        cfg: &Config,
        status: &HashMap<String, TaskStatus>,
        doc: &mut TasksDoc,
        budget: &mut Budget,
        raw: &str,
        triage: bool,
    ) -> (Vec<Verdict>, Vec<StateChange>) {
        let parsed = parse(raw);
        let mut ev = Eval::new(cfg, status, doc, budget).in_triage(triage);
        let verdicts: Vec<Verdict> = parsed.entries.into_iter().map(|e| ev.evaluate(e)).collect();
        let changes: Vec<StateChange> = verdicts.iter().filter_map(|v| v.state.clone()).collect();
        (verdicts, changes)
    }

    fn eval_all(
        cfg: &Config,
        status: &HashMap<String, TaskStatus>,
        doc: &mut TasksDoc,
        budget: &mut Budget,
        raw: &str,
    ) -> (Vec<Verdict>, Vec<StateChange>) {
        eval_all_as(cfg, status, doc, budget, raw, false)
    }

    // spec: director/director-responses-are-typed-actions#malformed-response-is-ignored-not-fatal
    #[test]
    fn parse_tolerates_prose_fences_and_single_objects_and_flags_garbage() {
        // Prose only → nothing typed, `unparseable` set.
        let p = parse("I think we should add another task for the README.");
        assert!(p.entries.is_empty());
        assert_eq!(
            p.unparseable.as_deref(),
            Some("response is not a JSON array of actions")
        );
        // Prose around an array → the array.
        let p = parse("Sure!\n[{\"kind\":\"give_up\",\"reason\":\"no way\"}]\nHope that helps.");
        assert!(p.unparseable.is_none());
        assert_eq!(
            p.entries,
            vec![Entry::Action(Action::GiveUp {
                reason: Some("no way".into())
            })]
        );
        // A fenced ```json block.
        let p = parse("```json\n[{\"kind\":\"declare_done\"}]\n```");
        assert_eq!(p.entries, vec![Entry::Action(Action::DeclareDone)]);
        // A single object counts as a one-element array.
        let p = parse(r#"{"kind":"retry_with_hint","id":"t1","hint":"check the path"}"#);
        assert_eq!(
            p.entries,
            vec![Entry::Action(Action::RetryWithHint {
                id: "t1".into(),
                hint: "check the path".into()
            })]
        );
        // Empty/whitespace response.
        let p = parse("   \n");
        assert!(p.entries.is_empty() && p.unparseable.is_some());
    }

    // spec: director/director-responses-are-typed-actions#partial-validity-applies-the-valid-part
    #[test]
    fn parse_applies_the_valid_part_and_reports_every_invalid_entry() {
        let raw = r#"[
            {"kind":"add_task","id":"t9","title":"nine","scope":["src/"],"accept":"true"},
            {"kind":"explode"},
            {"kind":"retry_with_hint","id":"t1"},
            {"no_kind": true},
            "plain text",
            {"kind":"give_up"}
        ]"#;
        let p = parse(raw);
        assert!(p.unparseable.is_none(), "{:?}", p.unparseable);
        assert_eq!(p.entries.len(), 6);
        assert!(matches!(p.entries[0], Entry::Action(Action::AddTask(_))));
        assert_eq!(
            p.entries[1],
            Entry::Invalid {
                kind: "explode".into(),
                reason: "unknown kind".into()
            }
        );
        // A known kind with a missing required field.
        assert!(
            matches!(&p.entries[2], Entry::Invalid { kind, reason } if kind == "retry_with_hint" && reason.starts_with("invalid action"))
        );
        assert_eq!(
            p.entries[3],
            Entry::Invalid {
                kind: "(none)".into(),
                reason: "missing kind".into()
            }
        );
        assert_eq!(
            p.entries[4],
            Entry::Invalid {
                kind: "(none)".into(),
                reason: "entry is not an object".into()
            }
        );
        assert!(matches!(
            p.entries[5],
            Entry::Action(Action::GiveUp { reason: None })
        ));
    }

    #[test]
    fn add_task_overlapping_a_live_task_outside_its_dep_chain_is_ignored() {
        // Campaign lesson rounds 4-7: the director added a second "shape tree"
        // task while SHAPES-MODEL was running, and "-IMPL" twins of WRAP and
        // CHART-MODEL. The scheduler holds overlapping scopes, so each would
        // have waited and then re-done the predecessor's work. A follow-up
        // that DECLARES the dep is the legitimate shape; Done/Failed tasks
        // do not own their scope (seeds own whole directories).
        let cfg = cfg_of(TASKS);
        let status = status_of(&[("t1", TaskState::Running, 2)]);
        let mut budget = Budget::from_director(&director(8, 20));
        let raw = r#"[
            {"kind":"add_task","id":"twin","title":"re-does t1","scope":["src/ops/new.rs"],"accept":"true"},
            {"kind":"spawn_subtask","id":"twin2","title":"re-does t1 via subtask","scope":["src/"],"accept":"true"},
            {"kind":"add_task","id":"followup","title":"after t1, declared","scope":["src/"],"accept":"true","deps":["t1"]},
            {"kind":"add_task","id":"via-t2","title":"t2 depends on t1: transitive is fine","scope":["src/"],"accept":"true","deps":["t2"]},
            {"kind":"add_task","id":"elsewhere","title":"docs","scope":["docs/other.md"],"accept":"true"}
        ]"#;
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw);
        let reasons: Vec<Option<String>> = v.iter().map(|v| v.reason.clone()).collect();
        for i in [0, 1] {
            assert!(
                reasons[i]
                    .as_deref()
                    .unwrap_or("")
                    .starts_with("scope overlaps live task t1"),
                "{reasons:?}"
            );
        }
        assert_eq!(reasons[2], None, "{reasons:?}");
        assert_eq!(reasons[3], None, "{reasons:?}");
        assert_eq!(reasons[4], None, "{reasons:?}");
        // Done and Failed predecessors do not own their scope.
        for st in [TaskState::Done, TaskState::Failed] {
            let status = status_of(&[("t1", st.clone(), 1)]);
            let mut doc = TasksDoc::parse(TASKS).unwrap();
            let (v, _) = eval_all(
                &cfg,
                &status,
                &mut doc,
                &mut budget,
                r#"[{"kind":"add_task","id":"twin","title":"x","scope":["src/ops/new.rs"],"accept":"true"}]"#,
            );
            assert_eq!(v[0].reason, None, "{st:?}: {:?}", v[0].reason);
        }
    }

    #[test]
    // Campaign lesson (2026-12-02): six added tasks scoped to invented layouts —
    // `apps/web/apps/ribbon-leptos/engine/ops/plugins.rs`, `engine/src/model.rs`
    // at the repo root. Nothing there is compiled; a worker can only fail or
    // fake it. A scope entry must exist, or be a new file/dir directly inside
    // an existing directory — checked against the repo the task will run in.
    fn add_task_scope_must_be_grounded_in_the_repo() {
        let dir = std::env::temp_dir().join(format!("af-director-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/ops")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        let cfg = cfg_of(TASKS);
        let status = status_of(&[]);
        let mut budget = Budget::from_director(&director(8, 20));
        let raw = r#"[
            {"kind":"add_task","id":"t7","title":"new file in existing dir","scope":["src/ops/new.rs"],"accept":"true"},
            {"kind":"add_task","id":"t8","title":"invented layout","scope":["engine/src/model.rs"],"accept":"true"},
            {"kind":"add_task","id":"t9","title":"existing dir","scope":["src/"],"accept":"true"},
            {"kind":"add_task","id":"t10","title":"new dir in existing dir","scope":["src/plugins/"],"accept":"true"},
            {"kind":"add_task","id":"t11","title":"invented deep dir","scope":["apps/web/apps/ribbon-leptos/engine/ops/plugins.rs"],"accept":"true"}
        ]"#;
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let mut ev = Eval::new(&cfg, &status, &mut doc, &mut budget).in_repo(dir.clone());
        let verdicts: Vec<Verdict> = parse(raw)
            .entries
            .into_iter()
            .map(|e| ev.evaluate(e))
            .collect();
        let reasons: Vec<Option<String>> = verdicts.iter().map(|v| v.reason.clone()).collect();
        assert_eq!(reasons[0], None, "{reasons:?}");
        assert_eq!(reasons[1].as_deref(), Some(
            "scope `engine/src/model.rs`: no such path, and `engine/src` is not a directory in the repo —  \
             scope entries must be existing paths, or new files/dirs directly inside an existing directory"));
        assert_eq!(reasons[2], None, "{reasons:?}");
        assert_eq!(reasons[3], None, "{reasons:?}");
        assert!(
            reasons[4].as_deref().unwrap_or("").starts_with(
                "scope `apps/web/apps/ribbon-leptos/engine/ops/plugins.rs`: no such path"
            ),
            "{reasons:?}"
        );
        // without a repo the check is simply not available
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw);
        assert!(v[1].reason.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_task_validation_rules() {
        let cfg = cfg_of(TASKS);
        let status = status_of(&[]);
        let mut budget = Budget::from_director(&director(8, 20));
        // duplicate id / empty scope / missing accept / unknown dep, in one response.
        let raw = r#"[
            {"kind":"add_task","id":"t2","title":"dup","scope":["src/"],"accept":"true"},
            {"kind":"add_task","id":"t4","title":"noscope","scope":[],"accept":"true"},
            {"kind":"add_task","id":"t5","title":"nogate","scope":["src/"]},
            {"kind":"add_task","id":"t6","title":"baddep","scope":["src/"],"accept":"true","deps":["ghost"]},
            {"kind":"add_task","id":"  ","title":"noid","scope":["src/"],"accept":"true"},
            {"kind":"add_task","id":"t hosts shapes","title":"badid","scope":["src/"],"accept":"true"},
            {"kind":"spawn_subtask","id":"t9","title":"ok","scope":["src/"],"accept":"test -f x","deps":["t2","t1"],"acceptance_prose":"x exists"}
        ]"#;
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw);
        let reasons: Vec<Option<String>> = v.iter().map(|v| v.reason.clone()).collect();
        assert_eq!(
            reasons,
            vec![
                Some("duplicate id".into()),
                Some("empty scope".into()),
                Some("missing accept".into()),
                Some("unknown dep ghost".into()),
                Some("empty id".into()),
                Some(
                    "id must match [A-Za-z0-9][A-Za-z0-9._-]* (max 64) — it becomes a branch name"
                        .into()
                ),
                None,
            ]
        );
        assert!(v[6].applied && v[6].summary.contains("t9"), "{:?}", v[6]);
        assert_eq!(budget.tasks_added, 1);
        assert!(doc.has_task("t9"));
        // The written entry is compact (no null/empty noise) and carries the prose.
        let text = doc.render();
        assert!(text.contains(r#""id": "t9""#), "{text}");
        assert!(text.contains(r#""acceptance_prose": "x exists""#), "{text}");
        assert!(!text.contains("null"), "{text}");
    }

    // The gate is the campaign author's contract for NEW tasks too. A
    // 2026-12-02 campaign: the director's added tasks carried scopes into three
    // nonexistent directory layouts and gates like `make check || true` —
    // vacuous, i.e. fake-merge material. `goal.director.new_task_accept`
    // is the author's template: the director plans WHAT (title, scope, deps),
    // the template defines what counts as done.
    #[test]
    fn director_added_tasks_take_the_authors_accept_template() {
        let json = TASKS.replace(
            "\"tasks\": [",
            "\"goal\":{\"director\":{\"worker\":\"w1\",\"max_rounds\":8,\"max_new_tasks\":20,\
             \"new_task_accept\":\"test -f {{ID}}.rs && touched {{SCOPE}}\"}},\"tasks\": [",
        );
        let tf: TasksFile = serde_json::from_str(&json).unwrap();
        let mut cfg = cfg_of(TASKS);
        cfg.goal = tf.goal.clone();
        let status = status_of(&[]);
        let mut budget =
            Budget::from_director(cfg.goal.as_ref().unwrap().director.as_ref().unwrap());
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let raw = r#"[
            {"kind":"add_task","id":"t7","title":"no gate of its own","scope":["src/x/"]},
            {"kind":"add_task","id":"t8","title":"its gate is ignored","scope":["src/y/"],"accept":"true || true"},
            {"kind":"spawn_subtask","id":"t9","title":"same for subtasks","scope":["src/z/"],"accept":"true"}
        ]"#;
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw);
        assert!(v.iter().all(|v| v.applied), "{:?}", v);
        let text = doc.render();
        for id in ["t7", "t8", "t9"] {
            assert!(text.contains(&format!("\"id\": \"{id}\"")), "{text}");
        }
        assert!(text.contains("test -f t7.rs && touched src/x/"), "{text}");
        assert!(text.contains("test -f t8.rs && touched src/y/"), "{text}");
        assert!(text.contains("test -f t9.rs && touched src/z/"), "{text}");
        assert!(!text.contains("|| true"), "{text}");
        assert_eq!(budget.tasks_added, 3);
        // A revise before the first attempt may move such a task (title, scope …)
        // but never swap its gate; a scope change re-renders the template.
        let tf: TasksFile = serde_json::from_str(&doc.render()).unwrap();
        cfg.tasks = tf.tasks.clone();
        cfg.by_id = cfg
            .tasks
            .iter()
            .map(|t| (t.id.clone(), t.clone()))
            .collect();
        let mut budget =
            Budget::from_director(cfg.goal.as_ref().unwrap().director.as_ref().unwrap());
        let status = status_of(&[("t1", TaskState::Ready, 0), ("t7", TaskState::Ready, 0)]);
        let (v, _) = eval_all_as(
            &cfg,
            &status,
            &mut doc,
            &mut budget,
            r#"[{"kind":"revise_task","id":"t7","scope":["src/x2/"],"accept":"true || true"},
                 {"kind":"revise_task","id":"t1","accept":"echo x"}]"#,
            false,
        );
        assert!(v.iter().all(|v| v.applied), "{:?}", v);
        let text = doc.render();
        assert!(text.contains("test -f t7.rs && touched src/x2/"), "{text}");
        assert!(!text.contains("|| true"), "{text}");
        assert!(
            text.contains(r#""id": "t1""#) && text.contains("echo x"),
            "{text}"
        ); // the author's own gate: unchanged rule
           // Without a template nothing changes: the director's own gate is used.
           // (Fresh status: a live t1 would own src/ and hold these additions.)
        let status = status_of(&[]);
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let mut budget = Budget::from_director(&director(8, 20));
        let (v, _) = eval_all(&cfg_of(TASKS), &status, &mut doc, &mut budget, raw);
        assert!(
            v[0].reason.as_deref() == Some("missing accept"),
            "{:?}",
            v[0]
        );
        assert!(v[1].applied && doc.render().contains("true || true"));
    }

    // The gate is the campaign author's contract. A revise may improve a task
    // BEFORE its first attempt (spec: …-before-they-take-effect); afterwards
    // the director plans around the gate, it does not replace it — one
    // campaign lost a 900-character sweep gate to 20 deadlock revisions that
    // installed a `cd` into a directory no worktree has.
    #[test]
    fn revise_keeps_the_gate_once_the_task_has_been_attempted() {
        let cfg = cfg_of(TASKS);
        let status = status_of(&[("t2", TaskState::Failed, 4), ("t1", TaskState::Ready, 0)]);
        let mut budget = Budget::from_director(&director(8, 20));
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let raw = r#"[
            {"kind":"revise_task","id":"t2","accept":"cargo test","title":"two revised"},
            {"kind":"revise_task","id":"t1","accept":"false","title":"one revised"},
            {"kind":"revise_task","id":"t2","accept":"false"}
        ]"#;
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw);
        // Attempted: the rest lands, the gate stays the author's.
        assert!(v[0].applied, "{:?}", v);
        assert_eq!(
            v[0].summary,
            "revised task t2 (title) — accept kept: frozen after the first attempt"
        );
        // Never attempted: the gate is still the director's to improve.
        assert!(v[1].applied && v[1].summary.contains("accept"), "{:?}", v);
        // A revise that only offers a gate has nothing left to apply.
        assert!(!v[2].applied);
        assert_eq!(
            v[2].reason.as_deref(),
            Some("accept frozen after the first attempt")
        );
        let text = doc.render();
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        let gate = |id: &str| {
            file["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["id"] == id)
                .unwrap()["accept"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(gate("t2"), "true");
        assert_eq!(gate("t1"), "false");

        // Under triage the worker's own verdict asked for the spec to change:
        // the gate rides the rails (e2e: needs_revision_consults_the_director).
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let mut budget = Budget::from_director(&director(8, 20));
        let (v, _) = eval_all_as(&cfg, &status, &mut doc, &mut budget, raw, true);
        assert!(v[0].applied && v[0].summary.contains("accept"), "{:?}", v);
        // Both t2 revises apply, the last one wins — the gate was replaceable.
        assert!(v[2].applied, "{:?}", v);
        let text = doc.render();
        assert!(
            text.contains(r#""accept": "false""#) && !text.contains("cargo test"),
            "{text}"
        );
    }

    // spec: director/director-actions-are-validated-before-they-take-effect#illegal-revise-is-ignored
    #[test]
    fn revise_rules_protect_fields_and_done_tasks() {
        let cfg = cfg_of(TASKS);
        let status = status_of(&[
            ("t1", TaskState::Done, 1),
            ("t2", TaskState::Ready, 0),
            ("t3", TaskState::Ready, 0),
        ]);
        let mut budget = Budget::from_director(&director(8, 20));
        let raw = r#"[
            {"kind":"revise_task","id":"t3","readonly":false},
            {"kind":"revise_task","id":"t1","scope":["src/"]},
            {"kind":"revise_task","id":"ghost","title":"x"},
            {"kind":"revise_task","id":"t2"},
            {"kind":"revise_task","id":"t2","scope":["  "]},
            {"kind":"revise_task","id":"t2","context":{"bad":1}},
            {"kind":"revise_task","id":"t2","scope":["docs/","README.md"],"accept":"test -f docs/x","context":"keep it short","title":"two revised","priority":"HIGH","acceptance_prose":"docs/x exists"}
        ]"#;
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw);
        let reasons: Vec<Option<String>> = v.iter().map(|v| v.reason.clone()).collect();
        assert_eq!(
            reasons,
            vec![
                Some("protected field readonly".into()),
                Some("task done".into()),
                Some("unknown task".into()),
                Some("nothing to change".into()),
                Some("empty scope".into()),
                Some("invalid context".into()),
                None,
            ]
        );
        assert!(
            v[6].summary.contains("t2") && v[6].summary.contains("scope"),
            "{:?}",
            v[6]
        );
        // The patch landed on the right entry only; the readonly flag is intact.
        let text = doc.render();
        assert!(text.contains(r#""readonly": true"#), "{text}");
        assert!(text.contains(r#""title": "two revised""#), "{text}");
        assert!(text.contains(r#""priority": "HIGH""#), "{text}");
        assert!(text.contains(r#""context": "keep it short""#), "{text}");
        assert!(!text.contains(r#""title": "one revised""#), "{text}");
        assert!(
            text.contains(r#""title": "one""#),
            "untouched task keeps its JSON: {text}"
        );
    }

    #[test]
    fn retry_with_hint_only_on_exhausted_failed_tasks_once() {
        let cfg = cfg_of(TASKS);
        let status = status_of(&[("t1", TaskState::Failed, 3), ("t2", TaskState::Ready, 1)]);
        let mut budget = Budget::from_director(&director(8, 20));
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let raw = r#"[
            {"kind":"retry_with_hint","id":"ghost","hint":"x"},
            {"kind":"retry_with_hint","id":"t1","hint":"  "},
            {"kind":"retry_with_hint","id":"t2","hint":"not exhausted yet"},
            {"kind":"retry_with_hint","id":"t1","hint":" check the path "}
        ]"#;
        let (v, changes) = eval_all(&cfg, &status, &mut doc, &mut budget, raw);
        let reasons: Vec<Option<String>> = v.iter().map(|v| v.reason.clone()).collect();
        assert_eq!(
            reasons,
            vec![
                Some("unknown task".into()),
                Some("empty hint".into()),
                Some("not exhausted".into()),
                None,
            ]
        );
        assert_eq!(
            changes,
            vec![StateChange::RetryWithHint {
                id: "t1".into(),
                hint: "check the path".into(),
                budget: cfg.defaults.max_attempts,
            }]
        );
        // Committing the change re-arms the task and grants the budget; the
        // attempt ceiling becomes 2× and a second grant is refused.
        let mut status2 = status.clone();
        commit(&changes[0], &mut status2);
        let s = &status2["t1"];
        assert_eq!(s.state, TaskState::Ready);
        assert_eq!(s.attempts, 3, "attempts kept");
        assert_eq!(s.hint.as_deref(), Some("check the path"));
        assert_eq!(
            s.attempt_ceiling(cfg.defaults.max_attempts),
            2 * cfg.defaults.max_attempts
        );
        // …it runs again, spends the extra attempts and fails once more.
        status2.get_mut("t1").unwrap().state = TaskState::Failed;
        status2.get_mut("t1").unwrap().attempts = 2 * cfg.defaults.max_attempts;
        let mut doc2 = TasksDoc::parse(TASKS).unwrap();
        let (v2, changes2) = eval_all(
            &cfg,
            &status2,
            &mut doc2,
            &mut budget,
            r#"[{"kind":"retry_with_hint","id":"t1","hint":"again"}]"#,
        );
        assert_eq!(v2[0].reason.as_deref(), Some("retry_budget"));
        assert!(changes2.is_empty());
    }

    #[test]
    fn request_budget_rules() {
        let cfg = cfg_of(TASKS);
        let status = status_of(&[]);
        let raw_none = r#"[{"kind":"request_budget"}]"#;
        let raw_all =
            r#"[{"kind":"request_budget","add_rounds":2,"add_new_tasks":5,"add_cost_usd":0.5}]"#;
        // Nothing requested → ignored.
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let mut budget = Budget::from_director(&director(1, 1));
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw_none);
        assert_eq!(v[0].reason.as_deref(), Some("nothing requested"));
        // No global cost ceiling ⇒ the grant applies.
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let mut budget = Budget::from_director(&director(1, 1));
        budget.max_cost_usd = Some(1.0);
        let (v, _) = eval_all(&cfg, &status, &mut doc, &mut budget, raw_all);
        assert!(v[0].applied, "{:?}", v[0]);
        assert_eq!((budget.max_rounds, budget.max_new_tasks), (3, 6));
        assert_eq!(budget.max_cost_usd, Some(1.5));
        // A global cost ceiling of $1.2 refuses the $0.5 grant on top of $1.0.
        let mut budget = Budget::from_director(&director(1, 1));
        budget.max_cost_usd = Some(1.0);
        let mut ev =
            Eval::new(&cfg, &status, &mut doc, &mut budget).with_global_cost_cap(Some(1.2));
        let v = ev.evaluate(Entry::Action(Action::RequestBudget {
            add_rounds: Some(2),
            add_new_tasks: None,
            add_cost_usd: Some(0.5),
        }));
        assert_eq!(v.reason.as_deref(), Some("budget exceeded"));
        assert_eq!(
            (budget.max_rounds, budget.max_cost_usd),
            (1, Some(1.0)),
            "nothing granted"
        );
    }

    // spec: director/director-autonomy-is-bounded#new-task-budget-is-enforced
    #[test]
    fn new_task_budget_is_enforced_and_the_file_is_unchanged() {
        let cfg = cfg_of(TASKS);
        let status = status_of(&[]);
        let mut budget = Budget::from_director(&director(8, 1));
        budget.tasks_added = 1; // the director already added one
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let before = doc.render();
        let (v, _) = eval_all(
            &cfg,
            &status,
            &mut doc,
            &mut budget,
            r#"[{"kind":"add_task","id":"t9","title":"nine","scope":["src/"],"accept":"true"}]"#,
        );
        assert!(!v[0].applied);
        assert_eq!(v[0].reason.as_deref(), Some("new_task_budget"));
        assert_eq!(doc.render(), before, "the task file content is unchanged");
    }

    // spec: director/director-autonomy-is-bounded#rounds-exhausted-ends-director-involvement
    #[test]
    fn budget_may_consult_names_the_exhausted_limit() {
        let mut b = Budget::from_director(&director(1, 20));
        assert_eq!(b.may_consult(), Ok(()));
        b.rounds_used = 1;
        assert_eq!(b.may_consult(), Err("rounds_exhausted"));
        let mut b = Budget::from_director(&director(8, 20));
        b.max_cost_usd = Some(1.0);
        b.spent_usd = 1.0;
        assert_eq!(
            b.may_consult(),
            Ok(()),
            "spending exactly the cap is still allowed"
        );
        b.spent_usd = 1.01;
        assert_eq!(b.may_consult(), Err("cost_budget"));
        // Defaults: 8 rounds, 20 tasks, no cost cap.
        let d: DirectorConfig = serde_json::from_str(r#"{"worker":"w1"}"#).unwrap();
        let b = Budget::from_director(&d);
        assert_eq!(
            (b.max_rounds, b.max_new_tasks, b.max_cost_usd),
            (8, 20, None)
        );
    }

    #[test]
    fn advisory_actions_apply_without_side_effects() {
        let cfg = cfg_of(TASKS);
        let status = status_of(&[]);
        let mut budget = Budget::from_director(&director(8, 20));
        let mut doc = TasksDoc::parse(TASKS).unwrap();
        let (v, changes) = eval_all(
            &cfg,
            &status,
            &mut doc,
            &mut budget,
            r#"[{"kind":"declare_done"},{"kind":"give_up","reason":"no path"},{"kind":"give_up"}]"#,
        );
        assert!(v.iter().all(|v| v.applied), "{v:?}");
        assert!(changes.is_empty());
        assert_eq!(v[0].summary, "declared done (the done gate still decides)");
        assert_eq!(v[1].summary, "gave up: no path");
        assert_eq!(v[2].summary, "gave up");
        assert_eq!((budget.rounds_used, budget.tasks_added), (0, 0));
    }

    #[test]
    fn tasks_doc_round_trips_preserving_meta_and_unknown_keys() {
        let dir = std::env::temp_dir().join(format!(
            "af-director-actions-{}-{}",
            std::process::id(),
            crate::state::now_ts()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        std::fs::write(&path, TASKS).unwrap();

        let mut doc = TasksDoc::load(&path).unwrap();
        assert_eq!(doc.task_ids(), vec!["t1", "t2", "t3"]);
        doc.add_task(&NewTask {
            id: "t9".into(),
            title: "three".into(),
            deps: vec!["t1".into()],
            scope: vec!["src/".into()],
            accept: Some("true".into()),
            acceptance_prose: None,
        });
        // Validated against the campaign's workers, exactly as the loop does.
        doc.write_to(&path, &workers_of()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(r#""_meta""#) && text.contains(r#""campaign": "x""#),
            "{text}"
        );
        assert!(
            text.contains(r#""readonly": true"#),
            "unknown-to-director keys survive: {text}"
        );
        // The installed file loads through the ordinary loader.
        let workers = Path::new("nonexistent-workers.json");
        assert!(
            crate::config::load(&path, workers).is_err(),
            "workers file missing here"
        );
        let tf: TasksFile = serde_json::from_str(&text).unwrap();
        assert_eq!(tf.tasks.len(), 4);
        assert_eq!(tf.tasks[3].deps, vec!["t1".to_string()]);
        // No temp file leaked.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("tasks.json.tmp-")
            })
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unloadable_write_is_refused_and_leaves_the_file_untouched() {
        let dir =
            std::env::temp_dir().join(format!("af-director-actions-refuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.json");
        std::fs::write(&path, TASKS).unwrap();
        let mut doc = TasksDoc::load(&path).unwrap();
        // Inject an entry `af validate` rejects (verify without a gate).
        if let Some(arr) = doc
            .root_mut()
            .get_mut("tasks")
            .and_then(Value::as_array_mut)
        {
            arr.push(serde_json::json!({"id":"bad","title":"bad","scope":["src/"],"verify":true}));
        }
        let err = doc.write_to(&path, &workers_of()).unwrap_err();
        assert!(err.contains("would not validate"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            TASKS,
            "file untouched"
        );
        // A document without a tasks array is refused at parse time.
        assert!(TasksDoc::parse(r#"{"goal":{"statement":"s","done":"true"}}"#).is_err());
        assert!(TasksDoc::parse("not json").is_err());
        // A missing file is a read error, never a panic.
        assert!(TasksDoc::load(&dir.join("missing.json")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_facts_list_every_task_with_first_error_line() {
        let cfg = cfg_of(TASKS);
        let mut status = status_of(&[("t1", TaskState::Failed, 3), ("t2", TaskState::Done, 1)]);
        status.get_mut("t1").unwrap().last_error = Some("gate failed: missing file\nmore\n".into());
        let facts = task_facts(&cfg, &status);
        assert_eq!(facts.len(), 3);
        assert_eq!(facts["t1"].status, "failed");
        assert_eq!(facts["t1"].attempts, 3);
        assert_eq!(
            facts["t1"].last_error.as_deref(),
            Some("gate failed: missing file")
        );
        assert_eq!(facts["t2"].status, "done");
        assert_eq!(facts["t2"].last_error, None);
        assert_eq!(first_line(""), None);
        assert_eq!(first_line("  \nnext"), None);
    }
}

#[cfg(test)]
mod kind_tests {
    use super::*;

    #[test]
    fn every_action_kind_has_its_wire_name() {
        let nt = NewTask {
            id: "n".into(),
            title: "t".into(),
            deps: vec![],
            scope: vec!["src/".into()],
            accept: None,
            acceptance_prose: None,
        };
        let cases = [
            (Action::AddTask(nt.clone()), "add_task"),
            (
                Action::ReviseTask(Box::new(Revise {
                    id: "t".into(),
                    scope: None,
                    accept: None,
                    acceptance_prose: None,
                    context: None,
                    title: None,
                    priority: None,
                    extra: Map::new(),
                })),
                "revise_task",
            ),
            (
                Action::RetryWithHint {
                    id: "t".into(),
                    hint: "h".into(),
                },
                "retry_with_hint",
            ),
            (Action::SpawnSubtask(nt.clone()), "spawn_subtask"),
            (
                Action::RequestBudget {
                    add_rounds: None,
                    add_new_tasks: None,
                    add_cost_usd: None,
                },
                "request_budget",
            ),
            (Action::DeclareDone, "declare_done"),
            (Action::GiveUp { reason: None }, "give_up"),
        ];
        for (a, expected) in cases {
            assert_eq!(a.kind(), expected, "kind of {a:?}");
        }
    }
}
