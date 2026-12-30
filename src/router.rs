//! Router: measured worker selection (ADR-12). Replays receipts into
//! per-worker (wins, total, mean-duration) stats; picks free workers by
//! UCB1 (`prior-mean + sqrt(2·ln(N+1)/(n+1))`). A strictly higher score always
//! wins; on a score tie the cheaper DECLARED cost basis wins when the two
//! are comparable (see [`crate::cost`]); when the costs do not decide the
//! worker with the strictly lower MEAN duration over its verdict attempts
//! wins; otherwise config order — so fresh state with no declared bases
//! reproduces the old first-free behavior exactly.

use crate::config::Worker;
use crate::cost::{self, Basis};
use crate::state::Receipt;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// Tie tolerance for the score comparison: two scores whose difference is
/// at most this are a TIE, not a strict win. This is a numerical tie
/// tolerance — the score is a floating-point sum, so "identical" stats can
/// still differ in the last bits — and it is NOT a tuning knob: widening it
/// would let a cheaper worker displace a measurably better one, which is
/// exactly what this tie-break must never do.
const SCORE_TIE_EPSILON: f64 = 1e-9;

/// Laplace-smoothed trust mean used as the UCB1 prior term: `(wins+1)/(n+2)`.
/// A worker with a SINGLE loss scores 1/3, not 0 — a single disaster does
/// not disqualify a worker outright (spec: scheduling/ucb1-worker-selection
/// #a-single-loss-is-not-scored-zero); a single win scores 2/3, not 1, so an
/// N=1 result is never treated as 0-or-1 noise. Converges to the empirical
/// rate as `n` grows. `Router::trust` deliberately keeps returning the RAW
/// rate (`wins/n`) for the cost report; this smoothed value is the routing
/// TERM only.
fn laplace_mean(wins: u64, n: u64) -> f64 {
    (wins as f64 + 1.0) / (n as f64 + 2.0)
}

#[derive(Debug, Default)]
pub struct Router {
    /// worker name -> (wins, total attempts)
    stats: HashMap<String, (u64, u64)>,
    /// worker name -> (Σ wall-clock seconds, verdict attempts) — the
    /// running mean duration, held as sum + count so it stays O(1) and
    /// allocation-free on every update.
    durations: HashMap<String, (f64, u64)>,
    /// The campaign-wide assumed price (workers.json
    /// `defaults.assume_price_per_mtok_usd`), used as the LAST rung of the
    /// tie-break's cost comparison. `None` = no assumption, so a worker with
    /// no declaration of its own stays neutral exactly as before.
    assumed_price: Option<f64>,
    /// worker name -> whether its LAST recorded attempt failed with the
    /// `[infra]` failure classification (turn cap, timeout, provider
    /// exhaustion). A `true` entry makes [`Router::pick`] skip the worker
    /// for exactly ONE dispatch turn, then the entry is consumed (cleared)
    /// — an infra failure says the infrastructure broke, not the worker, so
    /// it must not stall the campaign, yet routing the next task straight
    /// back into a broken provider wastes a turn. `pick` takes `&self`
    /// (every call site does), so the consume-on-skip lives behind this
    /// `RefCell`. NEVER persisted and NEVER a trust input: the stats and
    /// durations above are the worker's measured reliability, the cooldown
    /// is a one-turn routing skip only.
    last_attempt_infra: RefCell<HashMap<String, bool>>,
}

impl Router {
    pub fn from_receipts(receipts: &[Receipt]) -> Router {
        let mut r = Router::default();
        for rec in receipts {
            // The duration is folded in ONLY for verdict attempts: an
            // `interrupted` receipt's `wall_clock_s` is a placeholder (0.0,
            // or time-since-dispatch for a healed one), never a measurement.
            // The trust totals keep their existing semantics — the run loop
            // pre-filters interrupted receipts before replaying (see
            // `run_loop`), exactly as before this statistic existed.
            let dur = rec.counts_as_verdict().then_some(rec.wall_clock_s);
            r.record(&rec.worker, rec.is_success(), dur);
            // One-turn infra cooldown: the LAST receipt per worker in
            // replay order decides the entry (last write wins), so a
            // verdict after an infra failure clears a stale cooldown.
            r.set_last_attempt_infra(&rec.worker, Self::receipt_is_infra(rec));
        }
        r
    }

    /// Is this receipt a FAILURE whose [`Receipt::failure_class`] is the
    /// `"infra"` classification (provider, transport, harness, git/io —
    /// the infrastructure failed, not the worker)?
    fn receipt_is_infra(rec: &Receipt) -> bool {
        rec.failure_class.as_deref() == Some("infra")
    }

    /// Record whether a worker's most recent attempt failed with the
    /// `[infra]` classification. `true` cools the worker down for the next
    /// [`Router::pick`] (one turn); `false` clears any cooldown (a verdict
    /// — win or non-infra loss — re-qualifies it immediately). Trust stats
    /// and durations are NEVER touched here: the cooldown is a routing
    /// skip, not a reliability verdict.
    pub fn set_last_attempt_infra(&mut self, worker: &str, infra: bool) {
        self.last_attempt_infra
            .borrow_mut()
            .insert(worker.to_string(), infra);
    }

    /// Is the worker currently cooled down (last recorded attempt was an
    /// `[infra]` failure and no pick has consumed the cooldown yet)?
    pub fn is_cooled_down(&self, worker: &str) -> bool {
        self.last_attempt_infra
            .borrow()
            .get(worker)
            .copied()
            .unwrap_or(false)
    }

    /// Set the campaign-wide assumed price for the tie-break's cost
    /// comparison (workers.json `defaults.assume_price_per_mtok_usd`).
    /// `None` (the default) removes it. An unusable value (NaN, infinite,
    /// non-positive) is stored as `None` rather than defended against at
    /// every comparison: load-time validation rejects it, and a stray one
    /// simply means "no assumption" instead of silently defeating the
    /// ordering it was meant to fill in for.
    pub fn set_assumed_price(&mut self, price: Option<f64>) {
        self.assumed_price = price.filter(|p| cost::is_usable(*p));
    }

    /// Record one completed attempt. `won` updates the trust stats;
    /// `wall_clock_s` is the attempt's MEASURED duration when there is one.
    /// `None` means "no measurement" (an `interrupted` receipt): the attempt
    /// still counts toward the trust totals, but a placeholder must never
    /// move the mean — no duration is not a (zero) duration.
    pub fn record(&mut self, worker: &str, won: bool, wall_clock_s: Option<f64>) {
        let e = self.stats.entry(worker.to_string()).or_insert((0, 0));
        e.1 += 1;
        if won {
            e.0 += 1;
        }
        if let Some(secs) = wall_clock_s {
            let d = self.durations.entry(worker.to_string()).or_insert((0.0, 0));
            d.0 += secs;
            d.1 += 1;
        }
    }

    /// Trust rate (wins ÷ attempts) for a worker with history.
    pub fn trust(&self, worker: &str) -> Option<f64> {
        self.stats
            .get(worker)
            .filter(|(_, n)| *n > 0)
            .map(|(w, n)| *w as f64 / *n as f64)
    }

    /// Mean wall-clock seconds over the worker's VERDICT attempts
    /// ([`Receipt::counts_as_verdict`]): the statistic the routing
    /// tie-break reads and the cost report's MEAN_S column prints, so the
    /// choice is inspectable. `None` when the worker has no verdict
    /// attempt — a missing duration is never treated as zero.
    pub fn mean_duration_s(&self, worker: &str) -> Option<f64> {
        self.durations
            .get(worker)
            .filter(|(_, n)| *n > 0)
            .map(|(sum, n)| sum / *n as f64)
    }

    /// UCB1 pick among eligible (free) workers. The scoring itself is
    /// documented on [`Router::pick_scored`].
    ///
    /// Before the scoring runs, the one-turn infra cooldown is applied
    /// (spec: scheduling/the-router-cools-down-infra-failing-workers-for-
    /// one-turn): a worker whose last recorded attempt failed with the
    /// `[infra]` classification is skipped for exactly ONE dispatch turn —
    /// this pick consumes the cooldown (the entry is cleared), so the
    /// worker is eligible again on the next turn. Cooling down never
    /// stalls the task: when every candidate is cooled (e.g. the sole
    /// enabled worker), the pick falls back to the full candidate list
    /// and the entries stay.
    pub fn pick<'a, I: IntoIterator<Item = &'a Worker>>(&self, eligible: I) -> Option<&'a Worker> {
        let candidates: Vec<&'a Worker> = eligible.into_iter().collect();
        let cooled: HashSet<&str> = {
            let map = self.last_attempt_infra.borrow();
            candidates
                .iter()
                .map(|w| w.name.as_str())
                .filter(|name| map.get(*name).is_some_and(|v| *v))
                .collect()
        };
        if !cooled.is_empty() {
            let active: Vec<&'a Worker> = candidates
                .iter()
                .copied()
                .filter(|w| !cooled.contains(w.name.as_str()))
                .collect();
            if !active.is_empty() {
                // The turn is consumed: the consulted cooldown entries are
                // cleared so those workers are eligible again on the next
                // pick. A cooled worker NOT in the candidate pool keeps
                // its entry — this turn never reached it.
                self.last_attempt_infra
                    .borrow_mut()
                    .retain(|name, _| !cooled.contains(name.as_str()));
                return self.pick_scored(active);
            }
            // Every candidate is cooled down — cooling down must not stall
            // the task: fall through and pick from the full candidate list
            // (the entries stay; the next turn may still cool them).
        }
        self.pick_scored(candidates)
    }

    /// The UCB1 scoring core of [`Router::pick`], over an already-filtered
    /// candidate list. Deterministic. A STRICTLY higher score always wins:
    /// measured reliability must outrank every declared or incidental
    /// assumption. Both remaining tie-breaks — a DECLARED cost, then MEAN
    /// DURATION — are consulted ONLY on a score tie, never as score terms,
    /// for the same reason: cost-per-task and wall-clock-per-task are both
    /// confounded by task difficulty (the hard work goes to the trusted
    /// worker), so either as a score term would penalise a worker for being
    /// given the hard tasks and starve it — a self-reinforcing bias. UCB1's
    /// exploration term still guarantees an unpicked worker is eventually
    /// tried, so no tie-break can starve one. On a tie within
    /// [`SCORE_TIE_EPSILON`] the ordering is trust > effective cost basis >
    /// duration > config order: the CHEAPER of the two EFFECTIVE bases
    /// ([`cost::compare`] — a worker's own declaration, else the campaign's
    /// [`Router::set_assumed_price`]) wins when comparable; when the costs
    /// do not decide — bases incomparable or equal — the worker with the
    /// strictly LOWER [`mean_duration_s`] wins; otherwise config order. A
    /// worker with no duration history never displaces the incumbent, and a
    /// missing duration is never treated as zero.
    fn pick_scored<'a, I: IntoIterator<Item = &'a Worker>>(
        &self,
        eligible: I,
    ) -> Option<&'a Worker> {
        let n_total: u64 = self.stats.values().map(|(_, n)| n).sum();
        let mut best: Option<(f64, Option<Basis>, Option<f64>, &Worker)> = None;
        for w in eligible {
            let (wins, n) = self.stats.get(&w.name).copied().unwrap_or((0, 0));
            // Laplace-smoothed trust mean: (wins+1)/(n+2). A worker with a
            // single loss scores 1/3, not 0; a single win 2/3, not 1 — with
            // N=1 the raw rate is 0-or-1 noise. Converges to the empirical
            // rate as n grows (n=100, 50 wins: 51/102 ≈ 0.5). `trust()` keeps
            // returning the RAW rate for the cost report; this smoothed mean
            // is the routing term only.
            let mean = laplace_mean(wins, n);
            let explore = (2.0 * (n_total as f64 + 1.0).ln() / (n as f64 + 1.0)).sqrt();
            let score = mean + explore;
            // EFFECTIVE cost basis and mean duration, consulted ONLY on a
            // tie: the worker's own declaration when it has one, else the
            // campaign's assumed price (so an undeclared worker is
            // comparable instead of neutral). A price is never converted
            // into a parameter count.
            let w_basis =
                cost::effective_basis(w.params_b, w.price_per_mtok_usd, self.assumed_price);
            let w_dur = self.mean_duration_s(&w.name);
            match best {
                // First candidate becomes the incumbent; a strictly-greater
                // score still replaces it unconditionally (measured trust
                // outranks every declared or incidental assumption).
                None => best = Some((score, w_basis, w_dur, w)),
                Some((s, _, _, _)) if score > s => best = Some((score, w_basis, w_dur, w)),
                // Tie within the tolerance: keep whichever is CHEAPER, but
                // only when `compare` says the candidate is strictly less —
                // `None` (incomparable bases) or `Equal` defers to the
                // duration tie-break below, so a price is never converted
                // into a parameter count.
                Some((s, s_basis, s_dur, _)) if (score - s).abs() <= SCORE_TIE_EPSILON => {
                    match cost::compare(w_basis, s_basis) {
                        Some(Ordering::Less) => best = Some((score, w_basis, w_dur, w)),
                        // Costs do not decide: the strictly LOWER mean
                        // duration wins — never above measured trust, never
                        // above a declared price. A missing duration (`None`
                        // on either side) never swaps: no history is not
                        // zero seconds, and a worker with no duration
                        // history never displaces the incumbent — so config
                        // order remains the final tie-break.
                        None | Some(Ordering::Equal) => {
                            if let (Some(cand), Some(inc)) = (w_dur, s_dur) {
                                if cand < inc {
                                    best = Some((score, w_basis, w_dur, w));
                                }
                            }
                        }
                        // The incumbent is cheaper: it stays.
                        Some(Ordering::Greater) => {}
                    }
                }
                _ => {}
            }
        }
        best.map(|(_, _, _, w)| w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(name: &str) -> Worker {
        Worker {
            name: name.to_string(),
            output: "text".into(),
            args: Vec::new(),
            params_b: None,
            price_per_mtok_usd: None,
            ..Default::default()
        }
    }

    fn receipt(worker: &str, outcome: &str) -> Receipt {
        Receipt {
            task: "t".into(),
            attempt: 1,
            worker: worker.into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: outcome.into(),
            error: None,
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        }
    }

    #[test]
    fn fresh_state_picks_first_configured_worker() {
        let r = Router::default();
        let pool = [worker("a"), worker("b")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "a");
    }

    // spec: scheduling/ucb1-worker-selection#a-single-loss-is-not-scored-zero
    #[test]
    fn a_single_loss_is_not_scored_zero() {
        // The Laplace-smoothed prior gives a worker with ONE recorded loss a
        // routing mean of (0+1)/(1+2) = 1/3, NOT the raw 0. A raw-rate router
        // would treat a single disaster as "trust 0" and, in a tie with an
        // equally-new competitor, could starve it; the prior keeps it alive.
        assert_eq!(laplace_mean(0, 1), 1.0 / 3.0);
        // A single win scores 2/3, not 1: an N=1 result is never 0-or-1 noise.
        assert_eq!(laplace_mean(1, 1), 2.0 / 3.0);
        // Converges to the empirical rate as history grows.
        assert!((laplace_mean(50, 100) - 0.5).abs() < 1e-9);

        // And the router actually USES that mean: of two all-failing workers,
        // the one with the FEWER losses has the higher smoothed mean, so it is
        // never treated as equal to "zero trust, more wipes".
        let mut r = Router::default();
        r.record("one-loss", false, Some(1.0)); // 0/1 -> mean 1/3
        r.record("many-losses", false, Some(1.0));
        r.record("many-losses", false, Some(1.0));
        r.record("many-losses", false, Some(1.0)); // 0/3 -> mean 1/5
        let pool = [worker("one-loss"), worker("many-losses")];
        assert_eq!(
            r.pick(pool.iter()).unwrap().name,
            "one-loss",
            "a single loss must not score zero and lose to a worse streak"
        );
    }

    #[test]
    fn unexplored_worker_beats_failing_one() {
        let mut r = Router::default();
        for _ in 0..3 {
            r.record("a", false, Some(1.0));
        }
        let pool = [worker("a"), worker("b")];
        assert_eq!(
            r.pick(pool.iter()).unwrap().name,
            "b",
            "explore term dominates 0/3"
        );
    }

    #[test]
    fn reliable_worker_wins_at_equal_counts() {
        let mut r = Router::default();
        for _ in 0..3 {
            r.record("a", true, Some(1.0));
            r.record("b", false, Some(1.0));
        }
        let pool = [worker("a"), worker("b")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "a");
    }

    #[test]
    fn laplace_prior_changes_small_n_ordering() {
        // Pins the Laplace-smoothed mean (wins+1)/(n+2), not the raw rate.
        // a: 3/5 (above the midpoint → prior pulls it DOWN: 4/7 ≈ 0.571 raw 0.6)
        // b: 0/2 (below the midpoint → prior pulls it UP: 1/4 = 0.25 raw 0)
        // n_total = 7:
        //   explore(a) = sqrt(2·ln8/6) ≈ 0.832 → raw 1.432 vs prior 1.403
        //   explore(b) = sqrt(2·ln8/3) ≈ 1.177 → raw 1.177 vs prior 1.427
        // A raw-rate router keeps the high-mean favourite (a); the prior lets
        // the recovering underdog (b) edge out — the exact small-N regime the
        // change targets. This test FAILS with the raw mean.
        let mut r = Router::default();
        for _ in 0..5 {
            r.record("a", true, Some(1.0));
        }
        for _ in 0..2 {
            r.record("a", false, Some(1.0));
        }
        for _ in 0..2 {
            r.record("b", false, Some(1.0));
        }
        let pool = [worker("a"), worker("b")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "b");
    }

    #[test]
    fn trust_stays_raw_while_pick_uses_the_prior() {
        let mut r = Router::default();
        for _ in 0..3 {
            r.record("a", true, Some(1.0));
            r.record("a", false, Some(1.0));
        }
        assert_eq!(r.trust("a"), Some(0.5));
    }

    #[test]
    fn ties_break_in_config_order() {
        let mut r = Router::default();
        // Equal durations on purpose: an equal mean is not "strictly lower",
        // so this score tie must still fall through to config order.
        r.record("x", true, Some(1.0));
        r.record("y", true, Some(1.0));
        let pool = [worker("x"), worker("y")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "x");
    }

    #[test]
    fn replay_and_trust_math() {
        let receipts = vec![
            receipt("w1", "merged"),
            receipt("w1", "failed"),
            receipt("w1", "merged"),
            receipt("w2", "merged"),
        ];
        let r = Router::from_receipts(&receipts);
        assert_eq!(r.trust("w1"), Some(2.0 / 3.0));
        assert_eq!(r.trust("w2"), Some(1.0));
        assert_eq!(r.trust("ghost"), None);
        // w2 (1/1) beats w1 (2/3) at the same total.
        let pool = [worker("w1"), worker("w2")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "w2");
    }

    #[test]
    fn mean_duration_is_over_verdict_attempts_only() {
        let mut r = Router::default();
        r.record("w1", true, Some(2.0));
        r.record("w1", false, Some(6.0));
        assert_eq!(r.mean_duration_s("w1"), Some(4.0));
        assert_eq!(r.mean_duration_s("ghost"), None, "no history → None");
        // A placeholder duration never enters the mean.
        r.record("w1", false, None);
        assert_eq!(
            r.mean_duration_s("w1"),
            Some(4.0),
            "an unmeasured attempt does not move the mean"
        );
        // An interrupted-only worker has no verdict attempt → None, never 0.
        let mut intr = receipt("w2", "interrupted");
        intr.wall_clock_s = 999.0;
        let r2 = Router::from_receipts(&[intr]);
        assert_eq!(r2.mean_duration_s("w2"), None);
        assert_eq!(r2.trust("w2"), Some(0.0), "replay keeps trust semantics");
        // And a mixed history keeps the interrupted placeholder out of the
        // mean: (2.0 + 6.0) / 2, not (2.0 + 6.0 + 999.0) / 3.
        let mut merged = receipt("w1", "merged");
        merged.wall_clock_s = 2.0;
        let mut failed = receipt("w1", "failed");
        failed.wall_clock_s = 6.0;
        let mut lost = receipt("w1", "interrupted");
        lost.wall_clock_s = 999.0;
        let r3 = Router::from_receipts(&[merged, failed, lost]);
        assert_eq!(r3.mean_duration_s("w1"), Some(4.0));
    }

    // spec: scheduling/ucb1-worker-selection#assumed-price-makes-an-undeclared-worker-comparable
    #[test]
    fn an_assumed_price_makes_an_undeclared_worker_comparable() {
        // Two workers with no receipts at all: scores tie, so the tie-break
        // decides. With no assumption their bases are both `None`
        // (incomparable) and config order wins.
        let r = Router::default();
        let mut bare = worker("bare");
        bare.params_b = None;
        let declared = worker("declared");
        // `declared` is second in the pool; nothing decides, so the
        // incumbent (config order) holds.
        let pool = [worker("bare"), declared.clone()];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "bare");

        // An assumed price makes the undeclared worker PRICED, so it is now
        // comparable with a declared price — and the cheaper one wins the
        // tie even from second position.
        let mut r2 = Router::default();
        r2.set_assumed_price(Some(0.10));
        let mut dear = worker("dear");
        dear.price_per_mtok_usd = Some(5.0);
        let pool = [dear, worker("bare")];
        assert_eq!(
            r2.pick(pool.iter()).unwrap().name,
            "bare",
            "the assumed 0.10 is cheaper than the declared 5.0, so the \
             undeclared worker wins the tie"
        );
    }

    #[test]
    fn an_assumed_price_never_outranks_an_own_declaration() {
        // A cheaper assumption does NOT displace a worker's own declaration:
        // a worker declaring params_b keeps Sized(8.0), which stays
        // INCOMPARABLE with the assumed price (no invented conversion rate),
        // so the declaration decides the outcome — config order holds.
        let mut r = Router::default();
        r.set_assumed_price(Some(0.01));
        let mut sized = worker("sized");
        sized.params_b = Some(8.0);
        let pool = [worker("bare"), sized];
        // bare effective = Priced(0.01); sized effective = Sized(8.0) —
        // incomparable, so neither displaces the other and config order wins.
        assert_eq!(
            r.pick(pool.iter()).unwrap().name,
            "bare",
            "an incomparable basis never displaces the incumbent"
        );

        // And a worker whose OWN price is dearer than the assumption keeps
        // that price as its basis: the assumption fills, it does not replace.
        assert_eq!(
            cost::effective_basis(None, Some(5.0), Some(0.01)),
            Some(Basis::Priced(5.0)),
            "the own price survives the cheaper assumption"
        );
        assert_eq!(
            cost::effective_basis(None, None, Some(0.01)),
            Some(Basis::Priced(0.01)),
            "only the undeclared worker takes the assumption"
        );
    }

    #[test]
    fn an_unusable_assumed_price_is_stored_as_none() {
        let mut r = Router::default();
        r.set_assumed_price(Some(f64::NAN));
        assert!(r.assumed_price.is_none(), "NaN is not stored");
        r.set_assumed_price(Some(0.0));
        assert!(r.assumed_price.is_none(), "zero is not stored");
        r.set_assumed_price(Some(0.25));
        assert_eq!(r.assumed_price, Some(0.25));
        r.set_assumed_price(None);
        assert!(r.assumed_price.is_none());
    }

    #[test]
    fn duration_breaks_a_tie_only_after_cost_fails_to() {
        // Tied trust (1/1 each), both bases undeclared (incomparable), so
        // only the duration can decide — the faster worker wins even from
        // second position in the pool.
        let mut r = Router::default();
        r.record("slow", true, Some(10.0));
        r.record("fast", true, Some(2.0));
        let pool = [worker("slow"), worker("fast")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "fast");

        // A cheaper declared price outranks a faster worker: cost is the
        // earlier tie-break, so it decides before duration is consulted.
        let mut cheap = worker("cheap");
        cheap.price_per_mtok_usd = Some(0.5);
        let mut dear = worker("dear");
        dear.price_per_mtok_usd = Some(5.0);
        let pool = [dear, cheap];
        assert_eq!(
            r.pick(pool.iter()).unwrap().name,
            "cheap",
            "the cheaper price wins the tie even though it is the slower worker"
        );

        // And the reverse pool keeps the cheap incumbent: a score-tied
        // candidate with the more expensive comparable basis never
        // displaces it (cost already decided — Greater — so duration is
        // never consulted).
        let mut cheap2 = worker("cheap");
        cheap2.price_per_mtok_usd = Some(0.5);
        let mut dear2 = worker("dear");
        dear2.price_per_mtok_usd = Some(5.0);
        let pool = [cheap2, dear2];
        assert_eq!(
            r.pick(pool.iter()).unwrap().name,
            "cheap",
            "the incumbent cheaper price stays"
        );
    }

    #[test]
    // spec: state/failure-class-on-receipts#infra-failures-are-not-trust-verdicts
    fn infra_failures_do_not_lower_router_trust() {
        // Production (`run_loop`) filters receipts through
        // `counts_as_verdict` before replaying them into the router. An
        // infra-classified failure is not a verdict, so it never reaches the
        // router: the worker keeps its untouched trust (fresh → None), NOT a
        // lowered one (a lone failure would score 1/3).
        let infra_fail = Receipt {
            failure_class: Some("infra".into()),
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
            ..receipt("w1", "failed")
        };
        let verdicts: Vec<Receipt> = [infra_fail]
            .into_iter()
            .filter(|r| r.counts_as_verdict())
            .collect();
        let r = Router::from_receipts(&verdicts);
        assert_eq!(
            r.trust("w1"),
            None,
            "an infra failure is filtered out before the router sees it"
        );
    }

    #[test]
    // spec: state/failure-class-on-receipts#agent-failures-remain-trust-verdicts
    fn agent_failures_still_lower_router_trust() {
        // The contrast: an AGENT-classified failure IS a verdict and must
        // still move trust (a lone failure shows the raw rate 0.0, vs. a
        // fresh worker's None).
        let agent_fail = Receipt {
            failure_class: Some("agent".into()),
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
            ..receipt("w1", "failed")
        };
        let verdicts: Vec<Receipt> = [agent_fail]
            .into_iter()
            .filter(|r| r.counts_as_verdict())
            .collect();
        let r = Router::from_receipts(&verdicts);
        assert_eq!(
            r.trust("w1"),
            Some(0.0),
            "an agent failure lowers trust exactly as before"
        );
        // And the routing choice: the agent-failed worker's smoothed mean
        // (1/3) loses to an untouched fresh worker (prior 0.5 + exploration).
        let pool = [worker("w1"), worker("w2")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "w2");
    }

    fn infra_receipt(worker: &str) -> Receipt {
        Receipt {
            failure_class: Some("infra".into()),
            ..receipt(worker, "failed")
        }
    }

    // spec: scheduling/the-router-cools-down-infra-failing-workers-for-one-turn
    // spec: scheduling/the-router-cools-down-infra-failing-workers-for-one-turn#infra-failed-worker-is-skipped-once
    #[test]
    fn infra_failed_worker_is_skipped_for_one_turn_then_eligible() {
        // a and b are both 3/3: a pure trust tie, so WITHOUT the cooldown
        // the score tie falls through cost (incomparable) → duration
        // (equal) → config order and "a" wins. With "a" on the one-turn
        // infra cooldown, the next pick MUST skip it — the skip is what
        // changes the outcome, nothing else.
        let receipts = [
            receipt("a", "merged"),
            receipt("a", "merged"),
            receipt("a", "merged"),
            receipt("b", "merged"),
            receipt("b", "merged"),
            receipt("b", "merged"),
        ];
        let plain = Router::from_receipts(&receipts);
        let pool = [worker("a"), worker("b")];
        assert_eq!(
            plain.pick(pool.iter()).unwrap().name,
            "a",
            "baseline: the tie decides by config order"
        );
        // The worker's LAST attempt failed with an `[infra]` class (turn
        // cap, timeout, provider exhaustion): cool it down. The failure is
        // not a trust verdict, so the stats are untouched.
        let mut r = Router::from_receipts(&receipts);
        r.set_last_attempt_infra("a", true);
        assert!(r.is_cooled_down("a"));
        assert_eq!(
            r.pick(pool.iter()).unwrap().name,
            "b",
            "an infra-failed worker is skipped for one dispatch turn"
        );
        // The pick CONSUMED the cooldown: exactly one turn later "a" is
        // eligible again — and the untouched trust tie now decides by
        // config order, as the baseline showed.
        assert!(!r.is_cooled_down("a"), "the cooldown lasts ONE turn");
        assert_eq!(r.pick(pool.iter()).unwrap().name, "a");
    }

    // spec: scheduling/the-router-cools-down-infra-failing-workers-for-one-turn#sole-worker-is-never-skipped
    #[test]
    fn sole_infra_failed_worker_is_never_skipped() {
        let mut r = Router::default();
        r.set_last_attempt_infra("solo", true);
        let pool = [worker("solo")];
        assert_eq!(
            r.pick(pool.iter()).unwrap().name,
            "solo",
            "cooling down must not stall the task: the sole enabled worker is always picked"
        );
        // The fallback pick does NOT consume the cooldown — the entry
        // survives, so a worker that is STILL the only one keeps being
        // picked, and a peer joining the pool later still meets the
        // cooldown once.
        assert!(r.is_cooled_down("solo"));
    }

    // spec: scheduling/the-router-cools-down-infra-failing-workers-for-one-turn#trust-is-unchanged-by-cooldown
    #[test]
    fn cooldown_leaves_trust_and_durations_untouched() {
        let receipts = vec![
            receipt("w1", "merged"),
            receipt("w1", "failed"),
            receipt("w1", "merged"),
            receipt("w2", "merged"),
        ];
        let plain = Router::from_receipts(&receipts);
        let mut cooled = Router::from_receipts(&receipts);
        cooled.set_last_attempt_infra("w1", true);
        let pool = [worker("w1"), worker("w2")];
        // Exercise the skip AND the consume, then demand the trust values
        // and mean durations are byte-identical with and without the
        // feature: the cooldown is a routing skip, never a reliability
        // verdict, and it touches no ledger statistic.
        assert_eq!(cooled.pick(pool.iter()).unwrap().name, "w2");
        let _ = cooled.pick(pool.iter());
        for name in ["w1", "w2", "ghost"] {
            assert_eq!(
                plain.trust(name).map(f64::to_bits),
                cooled.trust(name).map(f64::to_bits),
                "trust of {name} must be byte-identical"
            );
            assert_eq!(
                plain.mean_duration_s(name).map(f64::to_bits),
                cooled.mean_duration_s(name).map(f64::to_bits),
                "mean duration of {name} must be byte-identical"
            );
        }
    }

    // spec: scheduling/the-router-cools-down-infra-failing-workers-for-one-turn#infra-failed-worker-is-skipped-once
    #[test]
    fn from_receipts_cools_the_worker_whose_last_attempt_was_infra() {
        // Last receipt per worker in replay order wins: an infra failure
        // AFTER the verdicts cools the worker down ...
        let r = Router::from_receipts(&[
            receipt("a", "merged"),
            infra_receipt("a"),
            receipt("b", "merged"),
        ]);
        assert!(r.is_cooled_down("a"));
        assert!(!r.is_cooled_down("b"), "a clean history is never cooled");
        // ... while a verdict AFTER the infra failure clears a stale
        // cooldown: only the LAST attempt counts.
        let r2 = Router::from_receipts(&[infra_receipt("a"), receipt("a", "merged")]);
        assert!(!r2.is_cooled_down("a"));
    }

    // spec: scheduling/the-router-cools-down-infra-failing-workers-for-one-turn#infra-failed-worker-is-skipped-once
    #[test]
    fn cooldown_of_an_absent_worker_survives_a_pick() {
        // A turn whose candidate pool never contains the cooled worker
        // must not burn its cooldown: the skip only counts when the
        // router actually had the chance to pick it.
        let mut r = Router::default();
        r.set_last_attempt_infra("a", true);
        let pool = [worker("b")];
        assert_eq!(r.pick(pool.iter()).unwrap().name, "b");
        assert!(
            r.is_cooled_down("a"),
            "a pick that never reached the cooled worker consumes nothing"
        );
    }
}
