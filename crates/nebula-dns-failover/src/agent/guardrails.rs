//! Deterministic limits on what an agent decision may do.
//!
//! The model proposes; this module disposes. A rejected decision never
//! touches DNS: the deterministic plan stands. Each rejection carries a rule
//! name that is exported as `agent_guardrail_rejections_total{rule}`.

use std::collections::BTreeMap;
use std::time::Duration;

use super::llm::RawDecision;
use super::{Action, Candidate, Trigger};

/// Facts the guardrails need, gathered when the review was triggered.
#[derive(Debug, Clone)]
pub struct GuardCtx {
    pub min_confidence: f64,
    pub max_hold: Duration,
    /// POP id → up after hysteresis.
    pub pop_up: BTreeMap<String, bool>,
    /// POP id → any serve check currently failing.
    pub serve_failing: BTreeMap<String, bool>,
    /// POP id → a serve check has failed `serve_check_trigger_rounds` in a row.
    pub serve_degraded: BTreeMap<String, bool>,
    /// Hostnames inside their post-hold cooldown.
    pub hold_cooldown: Vec<String>,
    pub actions_left: u32,
}

/// What survives the guardrails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// Effective action (a failover that matches the plan becomes Proceed).
    pub action: Action,
    pub hold: Option<Duration>,
    /// Hold was shortened to `max_hold`.
    pub clamped: bool,
    /// Matches the deterministic plan.
    pub agreed: bool,
}

pub fn check(d: &RawDecision, c: &Candidate, ctx: &GuardCtx) -> Result<Accepted, &'static str> {
    if !d.confidence.is_finite() || !(0.0..=1.0).contains(&d.confidence) {
        return Err("confidence_out_of_range");
    }
    let plan_is = |pop: &str| c.plan.pops.len() == 1 && c.plan.pops[0] == pop;
    let matches_plan = match d.action {
        Action::Proceed => true,
        Action::Failover => plan_is(&c.secondary),
        Action::Failback => plan_is(&c.primary),
        Action::Hold | Action::Escalate => false,
    };
    let ok = |action, agreed| Accepted {
        action,
        hold: None,
        clamped: false,
        agreed,
    };

    // No DNS effect beyond the deterministic plan: always allowed.
    if matches_plan {
        return Ok(ok(Action::Proceed, true));
    }
    if d.action == Action::Escalate {
        return Ok(ok(Action::Escalate, false));
    }

    // Everything below changes what DNS would otherwise say.
    if d.confidence < ctx.min_confidence {
        return Err("low_confidence");
    }
    if c.plan.both_down {
        return Err("both_down_fail_open");
    }
    if ctx.actions_left == 0 {
        return Err("action_rate_limit");
    }
    let up = |pop: &str| ctx.pop_up.get(pop).copied().unwrap_or(false);
    let serve_failing = |pop: &str| ctx.serve_failing.get(pop).copied().unwrap_or(false);

    match d.action {
        Action::Failover | Action::Failback => {
            let target = if d.action == Action::Failover {
                &c.secondary
            } else {
                &c.primary
            };
            if !up(target) {
                return Err("target_not_up");
            }
            if serve_failing(target) {
                return Err("target_serve_failing");
            }
            // Overriding a healthy deterministic plan needs observed evidence,
            // not just the model's opinion: the POP being moved away from is
            // persistently failing serve checks, or the POP is flapping.
            let away = if d.action == Action::Failover {
                &c.primary
            } else {
                &c.secondary
            };
            let evidence = ctx.serve_degraded.get(away).copied().unwrap_or(false)
                || c.triggers.contains(&Trigger::Flapping);
            if !evidence {
                return Err("no_evidence");
            }
            Ok(ok(d.action, false))
        }
        Action::Hold => {
            if !c.is_transition {
                return Err("nothing_to_hold");
            }
            if ctx.hold_cooldown.iter().any(|h| h == &c.hostname) {
                return Err("hold_cooldown");
            }
            if d.hold_seconds <= 0 {
                return Err("hold_without_duration");
            }
            // Keeping traffic on a POP that is down is only allowed when the
            // place we would move it to is demonstrably failing too.
            let written_all_down =
                !c.written_pops.is_empty() && c.written_pops.iter().all(|p| !up(p));
            let plan_failing = c.plan.pops.iter().any(|p| serve_failing(p));
            if written_all_down && !plan_failing {
                return Err("hold_on_down_target_without_evidence");
            }
            let asked = Duration::from_secs(u64::try_from(d.hold_seconds).unwrap_or(0));
            let hold = asked.min(ctx.max_hold);
            Ok(Accepted {
                action: Action::Hold,
                hold: Some(hold),
                clamped: hold < asked,
                agreed: false,
            })
        }
        Action::Proceed | Action::Escalate => unreachable!("handled above"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Plan;

    fn cand(triggers: Vec<Trigger>, plan_pop: &str, written_pop: &str) -> Candidate {
        Candidate {
            hostname: "edge.example".into(),
            mode: "active-passive",
            primary: "lon1".into(),
            secondary: "lon2".into(),
            is_transition: plan_pop != written_pop,
            triggers,
            current_state: "primary".into(),
            written_target: Some(written_pop.into()),
            written_pops: vec![written_pop.into()],
            plan: Plan {
                target: plan_pop.into(),
                pops: vec![plan_pop.into()],
                state: "secondary".into(),
                reason: "test".into(),
                both_down: false,
            },
            active_directive: None,
            recent_transitions: Vec::new(),
            fingerprint: 0,
            written: None,
            state: crate::policy::ServingState::Primary,
        }
    }

    fn ctx(lon1_up: bool, lon2_up: bool) -> GuardCtx {
        GuardCtx {
            min_confidence: 0.7,
            max_hold: Duration::from_secs(180),
            pop_up: [("lon1".into(), lon1_up), ("lon2".into(), lon2_up)].into(),
            serve_failing: BTreeMap::new(),
            serve_degraded: BTreeMap::new(),
            hold_cooldown: Vec::new(),
            actions_left: 5,
        }
    }

    fn dec(action: Action, conf: f64, hold: i64) -> RawDecision {
        RawDecision {
            hostname: "edge.example".into(),
            action,
            hold_seconds: hold,
            confidence: conf,
            rationale: String::new(),
            risks: Vec::new(),
        }
    }

    #[test]
    fn proceed_and_matching_actions_always_pass() {
        let c = cand(vec![Trigger::Failover], "lon2", "lon1");
        let g = ctx(false, true);
        assert!(check(&dec(Action::Proceed, 0.1, 0), &c, &g).unwrap().agreed);
        let a = check(&dec(Action::Failover, 0.1, 0), &c, &g).unwrap();
        assert_eq!(a.action, Action::Proceed);
        assert!(a.agreed);
    }

    #[test]
    fn low_confidence_and_bad_confidence_rejected() {
        let c = cand(vec![Trigger::Failover], "lon2", "lon1");
        let mut g = ctx(true, true);
        g.serve_failing.insert("lon2".into(), true);
        assert_eq!(
            check(&dec(Action::Hold, 0.5, 60), &c, &g),
            Err("low_confidence")
        );
        assert_eq!(
            check(&dec(Action::Hold, 1.5, 60), &c, &g),
            Err("confidence_out_of_range")
        );
    }

    #[test]
    fn never_moves_to_a_down_pop() {
        let c = cand(vec![Trigger::ServingPopDegraded], "lon1", "lon1");
        assert_eq!(
            check(&dec(Action::Failover, 0.95, 0), &c, &ctx(true, false)),
            Err("target_not_up")
        );
    }

    #[test]
    fn proactive_failover_needs_evidence_and_healthy_target() {
        let none = cand(vec![], "lon1", "lon1");
        assert_eq!(
            check(&dec(Action::Failover, 0.95, 0), &none, &ctx(true, true)),
            Err("no_evidence")
        );
        let degraded = cand(vec![Trigger::ServingPopDegraded], "lon1", "lon1");
        let mut g = ctx(true, true);
        g.serve_degraded.insert("lon1".into(), true);
        assert_eq!(
            check(&dec(Action::Failover, 0.95, 0), &degraded, &g)
                .unwrap()
                .action,
            Action::Failover
        );
        g.serve_failing.insert("lon2".into(), true);
        assert_eq!(
            check(&dec(Action::Failover, 0.95, 0), &degraded, &g),
            Err("target_serve_failing")
        );
    }

    #[test]
    fn hold_is_bounded() {
        let c = cand(vec![Trigger::Failover], "lon2", "lon1");
        let mut g = ctx(true, true);
        let a = check(&dec(Action::Hold, 0.9, 3600), &c, &g).unwrap();
        assert_eq!(a.hold, Some(Duration::from_secs(180)));
        assert!(a.clamped);
        assert_eq!(
            check(&dec(Action::Hold, 0.9, 0), &c, &g),
            Err("hold_without_duration")
        );
        g.hold_cooldown.push("edge.example".into());
        assert_eq!(
            check(&dec(Action::Hold, 0.9, 60), &c, &g),
            Err("hold_cooldown")
        );
        let steady = cand(vec![Trigger::Flapping], "lon1", "lon1");
        assert_eq!(
            check(&dec(Action::Hold, 0.9, 60), &steady, &ctx(true, true)),
            Err("nothing_to_hold")
        );
    }

    #[test]
    fn hold_on_dead_pop_requires_failing_destination() {
        // lon1 (written) is down, plan moves to lon2.
        let c = cand(vec![Trigger::Failover], "lon2", "lon1");
        assert_eq!(
            check(&dec(Action::Hold, 0.9, 60), &c, &ctx(false, true)),
            Err("hold_on_down_target_without_evidence")
        );
        let mut g = ctx(false, true);
        g.serve_failing.insert("lon2".into(), true);
        assert!(check(&dec(Action::Hold, 0.9, 60), &c, &g).is_ok());
    }

    #[test]
    fn both_down_and_rate_limit() {
        let mut c = cand(vec![Trigger::BothDown], "lon1", "lon1");
        c.plan.both_down = true;
        assert_eq!(
            check(&dec(Action::Failover, 0.99, 0), &c, &ctx(false, false)),
            Err("both_down_fail_open")
        );
        assert_eq!(
            check(&dec(Action::Escalate, 0.99, 0), &c, &ctx(false, false))
                .unwrap()
                .action,
            Action::Escalate
        );
        let c = cand(vec![Trigger::ServingPopDegraded], "lon1", "lon1");
        let mut g = ctx(true, true);
        g.serve_degraded.insert("lon1".into(), true);
        g.actions_left = 0;
        assert_eq!(
            check(&dec(Action::Failover, 0.99, 0), &c, &g),
            Err("action_rate_limit")
        );
    }
}
