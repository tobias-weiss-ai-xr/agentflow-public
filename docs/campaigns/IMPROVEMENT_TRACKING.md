# Agentflow Improvement Tracking

Tracking progress on code quality and performance improvements identified in the fleet analysis.

## 📊 Metrics Baseline (2026-11-23) → After Campaign (2026-11-23)
| Metric | Before | After | Δ |
|--------|--------|-------|---|
| Largest module | 5,102 lines (`run.rs`) | 942 lines (`src/run/loop.rs`) | ✅ **-81%** |
| Module count | 14 | 21 | ✅ +7 |
| run.rs | 5,102 lines | split into 8 files | ✅ |
| execute.rs clone fixes | — | 40 lines improved | ✅ |
| Tests | 254 | 256 | ✅ |
| Vulnerabilities (audit) | — | 0 confirmed | ✅ |

## ✅ Improvement Campaign (executed via agentflow + local DeepSeek)

**Campaign:** `config/improvement-tasks.json` × `config/improvement-workers.json`
**Worker:** `local-deepseek` (local/deepseek-v4-flash/local via litellm, builtin native harness)
**Runner:** `af run` with worktree/gate/merge/auto-reuse

### Tasks — All 5 Done ✅
| Task | Result | How |
|------|--------|-----|
| **t01** add-derive-default | ✅ Merged | 5 Default derives on Config/TasksFile/WorkersFile/Settings/PidFile |
| **t02** split-run-module | ✅ Merged | 5,102-line run.rs → `src/run/` (8 files). Took 3 attempts: 2× turn-cap (48) + work preserved + 1× 96-turn finish |
| **t03** reduce-clone-calls | ✅ Merged | execute.rs + loop.rs: `t.clone()`→borrow, `wt.path.clone()`→`&`, etc. Finished via **auto-reuse** (turn-cap → archived → gate re-run, agent NOT re-run) |
| **t04** cargo-audit | ✅ Merged | 0 vulnerabilities; Cargo.lock updated (12 dep bumps) |
| **t05** create-contributing | ✅ Merged | CONTRIBUTING.md created |

## 🧠 Dogfooding Insights (agentflow worked as designed)
1. **Turn caps are real**: the 5,100-line refactor exceeded 48 turns ×2. Work preservation + retry-memory converged on attempt 3 (96 turns, task-level `max_turns` override).
2. **Auto-reuse saved money**: after t03's turn-cap, af re-validated the archived branch (gate passed) and merged **without re-running the agent**.
3. **Reuse rejects broken work**: t02's archived branch failed the gate on retry → af correctly dispatched a fresh agent instead of merging non-compiling code.
4. **Precise scoping**: agents stayed in `scope`; out-of-scope edits would have been rejected.

## 📊 Fleet Metrics (recap)
- Total Rust: 32,067 lines → modules split
- Test files: 33, test/code ratio ~1:1
- Dependencies: 3

## 📚 Documentation
- [Full Analysis](docs/agentflow_improvement_analysis.md)
- [Quick Wins](docs/agentflow_quick_wins.md)
- [arc42 Architecture Docs](docs/arc42/)
