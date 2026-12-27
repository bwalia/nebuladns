//! `nebula_dns_failover_agent_*` metrics: one series family per step of an
//! agent invocation (trigger → snapshot → llm → guardrails → execute).

use std::sync::atomic::AtomicU64;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::{Family, MetricConstructor};
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{exponential_buckets, Histogram};
use prometheus_client::registry::Registry;

use crate::config::AgentMode;

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ModeLabels {
    mode: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct InvocationLabels {
    trigger: String,
    result: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HostTriggerLabels {
    hostname: String,
    trigger: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ReasonLabels {
    reason: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct DecisionLabels {
    hostname: String,
    action: String,
    outcome: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RuleLabels {
    rule: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct AgreeLabels {
    agreed: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct StepLabels {
    step: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct KindLabels {
    kind: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct HostLabels {
    hostname: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct ModelLabels {
    model: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct BackendLabels {
    backend: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct BackendResultLabels {
    backend: String,
    result: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct FromToLabels {
    from: String,
    to: String,
}

/// Step latency buckets: 1 ms .. ~33 s.
#[derive(Debug, Clone)]
struct StepHistogram;
impl MetricConstructor<Histogram> for StepHistogram {
    fn new_metric(&self) -> Histogram {
        Histogram::new(exponential_buckets(0.001, 2.0, 16))
    }
}

#[derive(Debug, Clone)]
pub struct AgentMetrics {
    mode: Family<ModeLabels, Gauge>,
    invocations: Family<InvocationLabels, Counter>,
    triggers: Family<HostTriggerLabels, Counter>,
    skipped: Family<ReasonLabels, Counter>,
    decisions: Family<DecisionLabels, Counter>,
    guardrail_rejections: Family<RuleLabels, Counter>,
    agreement: Family<AgreeLabels, Counter>,
    step_seconds: Family<StepLabels, Histogram, StepHistogram>,
    tokens: Family<KindLabels, Counter>,
    responses: Family<ModelLabels, Counter>,
    confidence: Family<HostLabels, Gauge<f64, AtomicU64>>,
    directives: Family<KindLabels, Gauge>,
    directive_events: Family<ReasonLabels, Counter>,
    last_decision: Gauge,
    calls_remaining: Gauge,
    actions_remaining: Gauge,
    backend_requests: Family<BackendResultLabels, Counter>,
    backend_latency: Family<BackendLabels, Histogram, StepHistogram>,
    breaker_state: Family<BackendLabels, Gauge>,
    chain_failovers: Family<FromToLabels, Counter>,
    chain_exhausted: Counter,
}

impl AgentMetrics {
    #[allow(clippy::too_many_lines)] // one register() per family
    pub fn register(parent: &mut Registry) -> Self {
        let m = Self {
            mode: Family::default(),
            invocations: Family::default(),
            triggers: Family::default(),
            skipped: Family::default(),
            decisions: Family::default(),
            guardrail_rejections: Family::default(),
            agreement: Family::default(),
            step_seconds: Family::new_with_constructor(StepHistogram),
            tokens: Family::default(),
            responses: Family::default(),
            confidence: Family::default(),
            directives: Family::default(),
            directive_events: Family::default(),
            last_decision: Gauge::default(),
            calls_remaining: Gauge::default(),
            actions_remaining: Gauge::default(),
            backend_requests: Family::default(),
            backend_latency: Family::new_with_constructor(StepHistogram),
            breaker_state: Family::default(),
            chain_failovers: Family::default(),
            chain_exhausted: Counter::default(),
        };
        let r = parent.sub_registry_with_prefix("agent");
        r.register(
            "mode",
            "Agent authority: 1 on the active mode (off|shadow|act).",
            m.mode.clone(),
        );
        r.register(
            "invocations",
            "LLM reviews by most severe trigger and result (ok|timeout|refusal|invalid|api_error|...).",
            m.invocations.clone(),
        );
        r.register(
            "triggers",
            "Hostnames sent for review, by trigger.",
            m.triggers.clone(),
        );
        r.register(
            "skipped",
            "Reviews not sent, by reason (cooldown|call_budget|busy).",
            m.skipped.clone(),
        );
        r.register(
            "decisions",
            "Per-hostname decisions by action and outcome (executed|shadow|rejected|fallback).",
            m.decisions.clone(),
        );
        r.register(
            "guardrail_rejections",
            "Agent decisions blocked by a deterministic guardrail, by rule.",
            m.guardrail_rejections.clone(),
        );
        r.register(
            "agreement",
            "Whether the agent's decision matched the deterministic policy.",
            m.agreement.clone(),
        );
        r.register(
            "step_duration_seconds",
            "Duration of each invocation step (snapshot|llm|guardrails|execute).",
            m.step_seconds.clone(),
        );
        r.register(
            "tokens",
            "Claude API tokens by kind (input|output|cache_read|cache_write).",
            m.tokens.clone(),
        );
        r.register(
            "responses",
            "Successful responses by the model that served them (a fallback model shows here).",
            m.responses.clone(),
        );
        r.register(
            "confidence",
            "Confidence of the latest decision per hostname (0..1).",
            m.confidence.clone(),
        );
        r.register(
            "directives_active",
            "Active agent directives by kind (hold|pin).",
            m.directives.clone(),
        );
        r.register(
            "directive_events",
            "Directive lifecycle events (installed|expired|revoked_target_down|satisfied|cleared).",
            m.directive_events.clone(),
        );
        r.register(
            "last_decision_unixtime",
            "Unix time of the last completed review.",
            m.last_decision.clone(),
        );
        r.register(
            "calls_remaining",
            "LLM calls left in the rolling hour budget.",
            m.calls_remaining.clone(),
        );
        r.register(
            "actions_remaining",
            "Agent-initiated DNS actions left in the rolling hour budget.",
            m.actions_remaining.clone(),
        );
        r.register(
            "backend_requests",
            "Fallback-chain attempts per backend by result (ok|timeout|api_error|rate_limited|breaker_open|no_budget|...).",
            m.backend_requests.clone(),
        );
        r.register(
            "backend_latency_seconds",
            "Latency of one backend attempt.",
            m.backend_latency.clone(),
        );
        r.register(
            "backend_breaker_state",
            "Circuit breaker per backend: 0 closed, 1 half-open, 2 open.",
            m.breaker_state.clone(),
        );
        r.register(
            "chain_failovers",
            "Reviews that moved from a failed backend to the next one.",
            m.chain_failovers.clone(),
        );
        r.register(
            "chain_exhausted",
            "Reviews where no backend answered; the deterministic plan stood.",
            m.chain_exhausted.clone(),
        );
        m.set_mode(AgentMode::Off);
        m
    }

    pub fn set_mode(&self, mode: AgentMode) {
        for m in [AgentMode::Off, AgentMode::Shadow, AgentMode::Act] {
            self.mode
                .get_or_create(&ModeLabels {
                    mode: m.as_str().into(),
                })
                .set(i64::from(m == mode));
        }
    }

    pub fn invocation(&self, trigger: &str, result: &str) {
        self.invocations
            .get_or_create(&InvocationLabels {
                trigger: trigger.into(),
                result: result.into(),
            })
            .inc();
    }

    pub fn trigger(&self, hostname: &str, trigger: &str) {
        self.triggers
            .get_or_create(&HostTriggerLabels {
                hostname: hostname.into(),
                trigger: trigger.into(),
            })
            .inc();
    }

    pub fn skipped(&self, reason: &str) {
        self.skipped
            .get_or_create(&ReasonLabels {
                reason: reason.into(),
            })
            .inc();
    }

    pub fn decision(&self, hostname: &str, action: &str, outcome: &str) {
        self.decisions
            .get_or_create(&DecisionLabels {
                hostname: hostname.into(),
                action: action.into(),
                outcome: outcome.into(),
            })
            .inc();
    }

    pub fn guardrail_rejection(&self, rule: &str) {
        self.guardrail_rejections
            .get_or_create(&RuleLabels { rule: rule.into() })
            .inc();
    }

    pub fn agreement(&self, agreed: bool) {
        self.agreement
            .get_or_create(&AgreeLabels {
                agreed: agreed.to_string(),
            })
            .inc();
    }

    pub fn step(&self, step: &str, seconds: f64) {
        self.step_seconds
            .get_or_create(&StepLabels { step: step.into() })
            .observe(seconds);
    }

    pub fn tokens(&self, usage: &super::llm::Usage) {
        for (kind, n) in [
            ("input", usage.input_tokens),
            ("output", usage.output_tokens),
            ("cache_read", usage.cache_read_input_tokens),
            ("cache_write", usage.cache_creation_input_tokens),
        ] {
            self.tokens
                .get_or_create(&KindLabels { kind: kind.into() })
                .inc_by(n);
        }
    }

    pub fn response(&self, model: &str) {
        self.responses
            .get_or_create(&ModelLabels {
                model: model.into(),
            })
            .inc();
    }

    pub fn confidence(&self, hostname: &str, value: f64) {
        self.confidence
            .get_or_create(&HostLabels {
                hostname: hostname.into(),
            })
            .set(value);
    }

    pub fn directives(&self, holds: usize, pins: usize) {
        for (kind, n) in [("hold", holds), ("pin", pins)] {
            self.directives
                .get_or_create(&KindLabels { kind: kind.into() })
                .set(i64::try_from(n).unwrap_or(i64::MAX));
        }
    }

    pub fn directive_event(&self, reason: &str) {
        self.directive_events
            .get_or_create(&ReasonLabels {
                reason: reason.into(),
            })
            .inc();
    }

    pub fn touch_last_decision(&self) {
        self.last_decision.set(crate::metrics::now_unix());
    }

    pub fn budgets(&self, calls_left: u32, actions_left: u32) {
        self.calls_remaining.set(i64::from(calls_left));
        self.actions_remaining.set(i64::from(actions_left));
    }

    pub fn backend_request(&self, backend: &str, result: &str) {
        self.backend_requests
            .get_or_create(&BackendResultLabels {
                backend: backend.into(),
                result: result.into(),
            })
            .inc();
    }

    pub fn backend_latency(&self, backend: &str, seconds: f64) {
        self.backend_latency
            .get_or_create(&BackendLabels {
                backend: backend.into(),
            })
            .observe(seconds);
    }

    pub fn breaker_state(&self, backend: &str, state: super::chain::BreakerState) {
        self.breaker_state
            .get_or_create(&BackendLabels {
                backend: backend.into(),
            })
            .set(state.gauge());
    }

    pub fn chain_failover(&self, from: &str, to: &str) {
        self.chain_failovers
            .get_or_create(&FromToLabels {
                from: from.into(),
                to: to.into(),
            })
            .inc();
    }

    pub fn chain_exhausted(&self) {
        self.chain_exhausted.inc();
    }
}
