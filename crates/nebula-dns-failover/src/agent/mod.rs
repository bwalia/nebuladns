//! AI review of failover decisions.
//!
//! The deterministic policy still decides first. Every reconcile round the
//! agent looks for situations that need judgement (a proposed failover or
//! failback, both POPs down, a serving POP failing serve checks, a flapping
//! POP), sends one snapshot per round to Claude, runs each answer through
//! [`guardrails::check`] and, only in `act` mode, turns accepted answers into
//! time-limited **directives** (hold the current target, or pin a POP) that
//! adjust the plan before it is written. Anything that fails (no answer,
//! timeout, refusal, bad JSON, guardrail) leaves the deterministic plan as is.
//!
//! Every step is measured (`nebula_dns_failover_agent_*`), audited (NDJSON
//! `agent_decision` / `agent_directive` events) and kept in a ring buffer
//! served at `GET /v1/agent/decisions`.

pub mod chain;
mod guardrails;
mod llm;
mod metrics;
mod prompt;

use std::collections::{BTreeMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub use chain::{Attempt, BackendStatus, BreakerState};
pub use guardrails::{check, Accepted, GuardCtx};
pub use llm::{
    parse_response, AgentResponse, ClaudeClient, LlmError, LlmOutput, RawDecision, Usage,
    ANTHROPIC_VERSION, FALLBACK_BETA,
};
pub use metrics::AgentMetrics;
pub use prompt::{output_schema, SYSTEM_PROMPT};

use crate::audit::{unix_ms, AuditLog};
use crate::config::{AgentConfig, AgentMode, Config, FailoverMode, HostnameConfig};
use crate::health::{HealthTracker, PopHealth};
use crate::metrics::FailoverMetrics;
use crate::policy::{
    target_for_pops, DesireResult, DesiredTarget, ManualOverride, PolicyEngine, ServingState,
};

const ROLLING_HOUR: Duration = Duration::from_secs(3600);
const TRANSITIONS_KEPT: usize = 10;
const RECENT_DECISIONS_IN_SNAPSHOT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Proceed,
    Hold,
    Failover,
    Failback,
    Escalate,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proceed => "proceed",
            Self::Hold => "hold",
            Self::Failover => "failover",
            Self::Failback => "failback",
            Self::Escalate => "escalate",
        }
    }

    /// Counts against `max_actions_per_hour` when executed.
    fn changes_dns(self) -> bool {
        matches!(self, Self::Hold | Self::Failover | Self::Failback)
    }
}

/// Why a hostname was sent for review. Declared most severe first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    BothDown,
    Failover,
    Failback,
    TargetChange,
    ServingPopDegraded,
    Flapping,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BothDown => "both_down",
            Self::Failover => "failover",
            Self::Failback => "failback",
            Self::TargetChange => "target_change",
            Self::ServingPopDegraded => "serving_pop_degraded",
            Self::Flapping => "flapping",
        }
    }
}

/// The deterministic plan for one hostname, as shown to the model.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub target: String,
    pub pops: Vec<String>,
    pub state: String,
    pub reason: String,
    pub both_down: bool,
}

/// One hostname under review.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub hostname: String,
    pub mode: &'static str,
    pub primary: String,
    pub secondary: String,
    pub triggers: Vec<Trigger>,
    pub current_state: String,
    pub written_target: Option<String>,
    pub written_pops: Vec<String>,
    pub plan: Plan,
    pub active_directive: Option<DirectiveView>,
    pub recent_transitions: Vec<TransitionView>,
    #[serde(skip)]
    pub is_transition: bool,
    #[serde(skip)]
    pub fingerprint: u64,
    #[serde(skip)]
    pub written: Option<DesiredTarget>,
    #[serde(skip)]
    pub state: ServingState,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransitionView {
    pub ts_unix_ms: u64,
    pub from: String,
    pub to: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectiveView {
    pub hostname: String,
    pub kind: &'static str,
    pub action: Action,
    pub target: String,
    pub expires_in_s: u64,
    pub decision_id: String,
}

#[derive(Debug, Clone)]
enum DirectiveKind {
    Pin {
        pop: String,
    },
    Hold {
        target: DesiredTarget,
        state: ServingState,
    },
}

#[derive(Debug, Clone)]
struct Directive {
    kind: DirectiveKind,
    action: Action,
    until: Instant,
    decision_id: String,
}

impl Directive {
    fn kind_str(&self) -> &'static str {
        match self.kind {
            DirectiveKind::Pin { .. } => "pin",
            DirectiveKind::Hold { .. } => "hold",
        }
    }

    fn view(&self, hostname: &str, now: Instant) -> DirectiveView {
        DirectiveView {
            hostname: hostname.to_string(),
            kind: self.kind_str(),
            action: self.action,
            target: match &self.kind {
                DirectiveKind::Pin { pop } => pop.clone(),
                DirectiveKind::Hold { target, .. } => format_target(target),
            },
            expires_in_s: self.until.saturating_duration_since(now).as_secs(),
            decision_id: self.decision_id.clone(),
        }
    }
}

/// One step of an invocation, with its duration.
#[derive(Debug, Clone, Serialize)]
pub struct StepRecord {
    pub step: &'static str,
    pub duration_ms: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What happened to one hostname in one invocation.
#[derive(Debug, Clone, Serialize)]
pub struct HostDecision {
    pub hostname: String,
    pub triggers: Vec<Trigger>,
    pub plan: Plan,
    /// What the model asked for (None when the call failed or skipped it).
    pub requested: Option<Action>,
    /// What actually takes effect.
    pub effective: Action,
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold_seconds: Option<u64>,
    pub rationale: String,
    pub risks: Vec<String>,
    /// `accepted`, `accepted_clamped`, `rejected:<rule>`, `missing`, `llm_error`.
    pub verdict: String,
    /// `executed`, `shadow`, `rejected`, `fallback`.
    pub outcome: &'static str,
    pub agreed: Option<bool>,
}

/// Full record of one invocation (audit line and `/v1/agent/decisions` item).
#[derive(Debug, Clone, Serialize)]
pub struct DecisionRecord {
    pub id: String,
    pub ts_unix_ms: u64,
    pub mode: &'static str,
    pub model: String,
    pub served_model: Option<String>,
    /// Backend of the fallback chain that answered.
    pub backend: Option<String>,
    /// Every backend tried (or skipped), in chain order.
    pub attempts: Vec<Attempt>,
    pub trigger: &'static str,
    pub hostnames: Vec<String>,
    pub result: &'static str,
    pub error: Option<String>,
    pub summary: Option<String>,
    pub steps: Vec<StepRecord>,
    pub usage: Option<Usage>,
    pub decisions: Vec<HostDecision>,
}

#[derive(Debug, Serialize)]
struct DecisionAudit<'a> {
    event: &'static str,
    #[serde(flatten)]
    record: &'a DecisionRecord,
}

#[derive(Debug, Serialize)]
struct DirectiveAudit<'a> {
    ts_unix_ms: u64,
    event: &'static str,
    hostname: &'a str,
    kind: &'static str,
    action: Action,
    change: &'a str,
    decision_id: &'a str,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentStatus {
    pub configured_mode: &'static str,
    pub mode: &'static str,
    pub model: String,
    pub in_flight: bool,
    pub calls_last_hour: usize,
    pub max_calls_per_hour: u32,
    pub actions_last_hour: usize,
    pub max_actions_per_hour: u32,
    /// Set while every backend's breaker is open (reviews are skipped).
    pub error_backoff_s: Option<u64>,
    pub last_error: Option<String>,
    pub backends: Vec<BackendStatus>,
    pub directives: Vec<DirectiveView>,
    pub hold_cooldowns: BTreeMap<String, u64>,
    pub decisions_recorded: usize,
}

#[derive(Debug, Default)]
struct AgentState {
    directives: BTreeMap<String, Directive>,
    hold_cooldown_until: BTreeMap<String, Instant>,
    last_eval: BTreeMap<String, (u64, Instant)>,
    calls: VecDeque<Instant>,
    actions: VecDeque<Instant>,
    history: VecDeque<DecisionRecord>,
    transitions: BTreeMap<String, VecDeque<TransitionView>>,
    last_error: Option<String>,
}

fn prune(q: &mut VecDeque<Instant>, now: Instant) {
    while q
        .front()
        .is_some_and(|t| now.duration_since(*t) >= ROLLING_HOUR)
    {
        q.pop_front();
    }
}

fn left(used: usize, max: u32) -> u32 {
    max.saturating_sub(u32::try_from(used).unwrap_or(u32::MAX))
}

/// Clears the in-flight flag however the invocation ends.
struct BusyGuard<'a>(&'a AtomicBool);
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct Agent {
    cfg: AgentConfig,
    ceiling: AgentMode,
    mode: parking_lot::RwLock<AgentMode>,
    chain: chain::Chain,
    metrics: AgentMetrics,
    audit: Arc<AuditLog>,
    busy: AtomicBool,
    seq: AtomicU64,
    state: Mutex<AgentState>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("mode", &*self.mode.read())
            .field("chain", &self.chain)
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// `None` when the agent is off or cannot run (no credentials): the
    /// controller then behaves exactly as without an agent.
    pub fn from_config(
        cfg: &Config,
        metrics: &FailoverMetrics,
        audit: Arc<AuditLog>,
    ) -> Option<Arc<Self>> {
        let a = &cfg.agent;
        let m = metrics.agent().clone();
        m.set_mode(AgentMode::Off);
        if a.mode == AgentMode::Off {
            return None;
        }
        if !a.has_credentials() {
            warn!(
                mode = a.mode.as_str(),
                "agent enabled but ANTHROPIC_API_KEY / ANTHROPIC_AUTH_TOKEN unset; agent disabled"
            );
            m.skipped("no_credentials");
            return None;
        }
        let chain = match chain::Chain::new(a, &m) {
            Ok(c) => c,
            Err(err) => {
                warn!(error = %err, "agent HTTP client init failed; agent disabled");
                return None;
            }
        };
        m.set_mode(a.mode);
        m.budgets(a.max_calls_per_hour, a.max_actions_per_hour);
        m.directives(0, 0);
        info!(
            mode = a.mode.as_str(),
            backends = %a.resolved_backends().iter().map(|b| format!("{}:{}", b.name, b.model)).collect::<Vec<_>>().join(" -> "),
            "failover agent enabled"
        );
        Some(Arc::new(Self {
            cfg: a.clone(),
            ceiling: a.mode,
            mode: parking_lot::RwLock::new(a.mode),
            chain,
            metrics: m,
            audit,
            busy: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            state: Mutex::new(AgentState::default()),
        }))
    }

    pub fn mode(&self) -> AgentMode {
        *self.mode.read()
    }

    /// Change authority at runtime (kill switch). Cannot exceed the mode the
    /// config was started with.
    pub fn set_mode(&self, mode: AgentMode) -> Result<AgentMode, &'static str> {
        if mode > self.ceiling {
            return Err("mode exceeds the configured agent.mode");
        }
        let prev = std::mem::replace(&mut *self.mode.write(), mode);
        self.metrics.set_mode(mode);
        if mode != AgentMode::Act {
            self.clear_directives("cleared_mode_change");
        }
        info!(
            from = prev.as_str(),
            to = mode.as_str(),
            "agent mode changed"
        );
        Ok(prev)
    }

    /// Called instead of `review` on a passive `[ha]` node.
    pub fn skip_passive(&self) {
        self.metrics.skipped("ha_passive");
    }

    /// Record a serving-state change the controller wrote (snapshot context).
    #[allow(clippy::significant_drop_tightening)] // one critical section on purpose
    pub fn note_transition(&self, hostname: &str, from: &str, to: &str, reason: &str) {
        let mut st = self.state.lock();
        let q = st.transitions.entry(hostname.to_string()).or_default();
        if q.len() == TRANSITIONS_KEPT {
            q.pop_front();
        }
        q.push_back(TransitionView {
            ts_unix_ms: unix_ms(),
            from: from.into(),
            to: to.into(),
            reason: reason.into(),
        });
    }

    /// Review this round's plans. In `act` mode the call is awaited (bounded
    /// by `agent.timeout`) and accepted directives rewrite `plans`; in
    /// `shadow` mode it runs in the background unless `force_inline`.
    pub async fn review(
        self: &Arc<Self>,
        cfg: &Config,
        health: &HealthTracker,
        policy: &PolicyEngine,
        plans: &mut [(&HostnameConfig, DesireResult)],
        force_inline: bool,
    ) {
        let mode = self.mode();
        if mode == AgentMode::Off {
            return;
        }
        let now = Instant::now();
        self.expire(now);
        let ctx = self.guard_ctx(cfg, health);
        let candidates = self.collect(cfg, health, policy, plans, now);

        if !candidates.is_empty() {
            if let Some(job) = self.admit(&candidates, now) {
                let started = Instant::now();
                let snapshot = self.snapshot_json(cfg, health, &candidates, &ctx);
                let snap_dur = started.elapsed();
                let execute = mode == AgentMode::Act;
                if execute || force_inline {
                    self.invoke(job, candidates, ctx, snapshot, snap_dur, mode, execute)
                        .await;
                } else {
                    let me = Arc::clone(self);
                    tokio::spawn(async move {
                        me.invoke(job, candidates, ctx, snapshot, snap_dur, mode, false)
                            .await;
                    });
                }
            }
        }

        if self.mode() == AgentMode::Act {
            self.apply_directives(cfg, health, policy, plans);
        }
        self.publish_gauges();
    }

    fn guard_ctx(&self, cfg: &Config, health: &HealthTracker) -> GuardCtx {
        let now = Instant::now();
        let st = self.state.lock();
        let mut actions = st.actions.clone();
        prune(&mut actions, now);
        let mut pop_up = BTreeMap::new();
        let mut serve_failing = BTreeMap::new();
        let mut serve_degraded = BTreeMap::new();
        for id in cfg.pops.keys() {
            pop_up.insert(id.clone(), health.is_up(id));
            let sig = health.signals(id);
            let checks = sig.as_ref().map(|s| &s.serve_checks);
            serve_failing.insert(
                id.clone(),
                checks.is_some_and(|c| c.values().any(|v| !v.ok())),
            );
            serve_degraded.insert(
                id.clone(),
                checks.is_some_and(|c| {
                    c.values()
                        .any(|v| v.fail_streak >= self.cfg.serve_check_trigger_rounds)
                }),
            );
        }
        GuardCtx {
            min_confidence: self.cfg.min_confidence,
            max_hold: self.cfg.max_hold,
            pop_up,
            serve_failing,
            serve_degraded,
            hold_cooldown: st
                .hold_cooldown_until
                .iter()
                .filter(|(_, until)| **until > now)
                .map(|(h, _)| h.clone())
                .collect(),
            actions_left: left(actions.len(), self.cfg.max_actions_per_hour),
        }
    }

    fn collect(
        &self,
        cfg: &Config,
        health: &HealthTracker,
        policy: &PolicyEngine,
        plans: &[(&HostnameConfig, DesireResult)],
        now: Instant,
    ) -> Vec<Candidate> {
        let st = self.state.lock();
        let mut out = Vec::new();
        for (host, desire) in plans {
            if policy.override_of(&host.name) != ManualOverride::None {
                continue; // an operator is in control
            }
            let written = policy.last_applied(&host.name).cloned();
            let written_pops = written
                .as_ref()
                .map(|t| pops_for_target(cfg, host, t))
                .unwrap_or_default();
            let plan_pops = pops_for_target(cfg, host, &desire.target);

            let mut triggers = Vec::new();
            if desire.both_down {
                triggers.push(Trigger::BothDown);
            }
            let is_transition =
                !desire.both_down && written.as_ref().is_some_and(|w| *w != desire.target);
            if is_transition {
                triggers.push(match desire.state {
                    ServingState::Secondary => Trigger::Failover,
                    ServingState::Primary => Trigger::Failback,
                    _ => Trigger::TargetChange,
                });
            }
            let mut failing_urls = Vec::new();
            for pop in &written_pops {
                if let Some(sig) = health.signals(pop) {
                    for (url, s) in &sig.serve_checks {
                        if s.fail_streak >= self.cfg.serve_check_trigger_rounds {
                            failing_urls.push(format!("{pop}:{url}"));
                        }
                    }
                }
            }
            if !failing_urls.is_empty() {
                triggers.push(Trigger::ServingPopDegraded);
            }
            let flapping = [&host.primary, &host.secondary].iter().any(|p| {
                health
                    .signals(p)
                    .is_some_and(|s| s.flips() >= self.cfg.flap_flips)
            });
            if flapping {
                triggers.push(Trigger::Flapping);
            }
            if triggers.is_empty() {
                continue;
            }
            triggers.sort();

            let directive = st.directives.get(&host.name);
            let mut h = std::collections::hash_map::DefaultHasher::new();
            triggers.hash(&mut h);
            format_target(&desire.target).hash(&mut h);
            written.as_ref().map(format_target).hash(&mut h);
            for p in [&host.primary, &host.secondary] {
                pop_health_str(health.health_of(p)).hash(&mut h);
            }
            failing_urls.hash(&mut h);
            // The agent's own directive is deliberately not part of the
            // situation: installing one must not trigger another review.
            let fingerprint = h.finish();

            if let Some((fp, at)) = st.last_eval.get(&host.name) {
                if *fp == fingerprint && now.duration_since(*at) < self.cfg.reevaluate_after {
                    self.metrics.skipped("cooldown");
                    continue;
                }
            }

            out.push(Candidate {
                hostname: host.name.clone(),
                mode: match host.mode {
                    FailoverMode::ActivePassive => "active-passive",
                    FailoverMode::ActiveActive => "active-active",
                },
                primary: host.primary.clone(),
                secondary: host.secondary.clone(),
                triggers,
                current_state: policy.state_of(&host.name).as_str().into(),
                written_target: written.as_ref().map(format_target),
                written_pops,
                plan: Plan {
                    target: format_target(&desire.target),
                    pops: plan_pops,
                    state: desire.state.as_str().into(),
                    reason: desire.reason.clone(),
                    both_down: desire.both_down,
                },
                active_directive: directive.map(|d| d.view(&host.name, now)),
                recent_transitions: st
                    .transitions
                    .get(&host.name)
                    .map(|q| q.iter().cloned().collect())
                    .unwrap_or_default(),
                is_transition,
                fingerprint,
                written,
                state: policy.state_of(&host.name),
            });
        }
        out
    }

    /// Budget, backoff and single-flight checks. Returns the invocation id.
    #[allow(clippy::significant_drop_tightening)] // one critical section on purpose
    fn admit(&self, candidates: &[Candidate], now: Instant) -> Option<String> {
        let mut st = self.state.lock();
        if self.chain.all_open(now) {
            self.metrics.skipped("all_backends_open");
            return None;
        }
        prune(&mut st.calls, now);
        if left(st.calls.len(), self.cfg.max_calls_per_hour) == 0 {
            self.metrics.skipped("call_budget");
            return None;
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.metrics.skipped("busy");
            return None;
        }
        st.calls.push_back(now);
        for c in candidates {
            st.last_eval
                .insert(c.hostname.clone(), (c.fingerprint, now));
            for t in &c.triggers {
                self.metrics.trigger(&c.hostname, t.as_str());
            }
        }
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        Some(format!("agt-{}-{n}", unix_ms()))
    }

    fn snapshot_json(
        &self,
        cfg: &Config,
        health: &HealthTracker,
        candidates: &[Candidate],
        ctx: &GuardCtx,
    ) -> String {
        let pops: BTreeMap<&str, serde_json::Value> = cfg
            .pops
            .keys()
            .map(|id| {
                let v = health.signals(id).map_or(serde_json::Value::Null, |s| {
                    serde_json::json!({
                        "health": pop_health_str(s.health),
                        "consecutive_ok": s.consecutive_ok,
                        "consecutive_fail": s.consecutive_fail,
                        "last_latency_ms": s.last_latency_ms,
                        "recent_rounds_oldest_first": s.history.iter().map(|ok| if *ok { '1' } else { '0' }).collect::<String>(),
                        "flips": s.flips(),
                        "probes": s.probes.iter().map(|(u, ok)| serde_json::json!({"url": u, "ok": ok})).collect::<Vec<_>>(),
                        "serve_checks": s.serve_checks.iter().map(|(u, c)| serde_json::json!({
                            "url": u, "status": c.status, "ok": c.ok(),
                            "latency_ms": c.latency_ms, "fail_streak": c.fail_streak
                        })).collect::<Vec<_>>(),
                    })
                });
                (id.as_str(), v)
            })
            .collect();
        let recent: Vec<serde_json::Value> = {
            let st = self.state.lock();
            st.history
                .iter()
                .rev()
                .take(RECENT_DECISIONS_IN_SNAPSHOT)
                .map(|r| {
                    serde_json::json!({
                        "id": r.id,
                        "age_s": unix_ms().saturating_sub(r.ts_unix_ms) / 1000,
                        "result": r.result,
                        "summary": r.summary,
                        "decisions": r.decisions.iter().map(|d| serde_json::json!({
                            "hostname": d.hostname, "requested": d.requested,
                            "effective": d.effective, "outcome": d.outcome, "verdict": d.verdict
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect()
        };
        serde_json::json!({
            "now_unix_ms": unix_ms(),
            "agent_mode": self.mode().as_str(),
            "controller": {
                "provider": format!("{:?}", cfg.provider.kind).to_lowercase(),
                "dry_run": cfg.dry_run,
                "ttl_s": cfg.ttl,
                "interval_s": cfg.interval.as_secs(),
                "consecutive_fail": cfg.consecutive_fail,
                "consecutive_ok": cfg.consecutive_ok,
                "failback_delay_s": cfg.failback_delay.map(|d| d.as_secs()),
            },
            "guardrails": {
                "min_confidence": ctx.min_confidence,
                "max_hold_s": ctx.max_hold.as_secs(),
                "actions_left_this_hour": ctx.actions_left,
                "hold_cooldown_hostnames": ctx.hold_cooldown,
            },
            "pops": pops,
            "review": candidates,
            "recent_decisions": recent,
        })
        .to_string()
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn invoke(
        self: &Arc<Self>,
        id: String,
        candidates: Vec<Candidate>,
        mut ctx: GuardCtx,
        snapshot: String,
        snapshot_dur: Duration,
        mode: AgentMode,
        execute: bool,
    ) {
        let _busy = BusyGuard(&self.busy);
        let trigger = candidates
            .iter()
            .flat_map(|c| c.triggers.iter().copied())
            .min()
            .map_or("none", Trigger::as_str);
        let mut steps = vec![self.step(
            "snapshot",
            snapshot_dur,
            true,
            Some(format!("{} bytes", snapshot.len())),
        )];

        let t = Instant::now();
        let chain::ChainResult {
            output: res,
            attempts,
        } = self.chain.decide(&snapshot, &self.metrics).await;
        let ok = res.is_ok();
        let path = attempts
            .iter()
            .map(|a| format!("{}={}", a.backend, a.result))
            .collect::<Vec<_>>()
            .join(" -> ");
        steps.push(self.step(
            "llm",
            t.elapsed(),
            ok,
            Some(match &res {
                Ok(_) => path,
                Err(e) => format!("{path}; {e}"),
            }),
        ));

        let mut record = DecisionRecord {
            id: id.clone(),
            ts_unix_ms: unix_ms(),
            mode: mode.as_str(),
            model: self.chain.primary_model().to_string(),
            served_model: None,
            backend: None,
            attempts,
            trigger,
            hostnames: candidates.iter().map(|c| c.hostname.clone()).collect(),
            result: "ok",
            error: None,
            summary: None,
            steps: Vec::new(),
            usage: None,
            decisions: Vec::new(),
        };

        match res {
            Err(err) => {
                let label = err.label();
                warn!(invocation = %id, error = %err, "agent review failed; deterministic plan stands");
                self.metrics.invocation(trigger, label);
                self.state.lock().last_error = Some(err.to_string());
                record.result = label;
                record.error = Some(err.to_string());
                for c in &candidates {
                    self.metrics.decision(&c.hostname, "proceed", "fallback");
                    record.decisions.push(fallback_decision(c, "llm_error"));
                }
            }
            Ok((out, backend, model)) => {
                self.metrics.invocation(trigger, "ok");
                self.metrics.tokens(&out.usage);
                self.metrics.response(&out.served_model);
                record.backend = Some(backend);
                record.model = model;
                record.served_model = Some(out.served_model.clone());
                record.usage = Some(out.usage.clone());
                record.summary = Some(out.response.summary.clone());

                // Guardrails.
                let t = Instant::now();
                let mut by_host: BTreeMap<&str, &RawDecision> = BTreeMap::new();
                for d in &out.response.decisions {
                    if candidates.iter().all(|c| c.hostname != d.hostname) {
                        self.metrics.guardrail_rejection("unknown_hostname");
                        continue;
                    }
                    if by_host.insert(d.hostname.as_str(), d).is_some() {
                        self.metrics.guardrail_rejection("duplicate_hostname");
                    }
                }
                let mut verdicts = Vec::with_capacity(candidates.len());
                for c in &candidates {
                    let Some(d) = by_host.get(c.hostname.as_str()).copied() else {
                        self.metrics.guardrail_rejection("missing_decision");
                        verdicts.push((c, None, Err("missing_decision")));
                        continue;
                    };
                    let v = check(d, c, &ctx);
                    if let Ok(a) = &v {
                        if a.action.changes_dns() {
                            ctx.actions_left = ctx.actions_left.saturating_sub(1);
                        }
                    }
                    verdicts.push((c, Some(d), v));
                }
                let rejected = verdicts.iter().filter(|v| v.2.is_err()).count();
                steps.push(self.step(
                    "guardrails",
                    t.elapsed(),
                    true,
                    Some(format!("{} checked, {rejected} rejected", verdicts.len())),
                ));

                // Execute.
                let t = Instant::now();
                let mut executed = 0usize;
                for (c, d, v) in verdicts {
                    let hd = match (d, v) {
                        (None, Err(rule)) => fallback_decision(c, rule),
                        (Some(d), Err(rule)) => {
                            self.metrics.guardrail_rejection(rule);
                            self.metrics
                                .decision(&c.hostname, d.action.as_str(), "rejected");
                            self.metrics.confidence(&c.hostname, d.confidence);
                            HostDecision {
                                verdict: format!("rejected:{rule}"),
                                outcome: "rejected",
                                ..model_decision(c, d, Action::Proceed, None)
                            }
                        }
                        (Some(d), Ok(a)) => {
                            self.metrics.agreement(a.agreed);
                            self.metrics.confidence(&c.hostname, d.confidence);
                            let outcome = if execute {
                                if self.install(c, &a, &id) {
                                    executed += 1;
                                }
                                "executed"
                            } else {
                                "shadow"
                            };
                            self.metrics
                                .decision(&c.hostname, a.action.as_str(), outcome);
                            if a.action == Action::Escalate {
                                warn!(hostname = %c.hostname, rationale = %d.rationale, "agent escalated hostname to operators");
                            }
                            HostDecision {
                                verdict: if a.clamped {
                                    "accepted_clamped"
                                } else {
                                    "accepted"
                                }
                                .into(),
                                outcome,
                                agreed: Some(a.agreed),
                                ..model_decision(c, d, a.action, a.hold)
                            }
                        }
                        (None, Ok(_)) => unreachable!("no decision cannot be accepted"),
                    };
                    record.decisions.push(hd);
                }
                steps.push(self.step(
                    "execute",
                    t.elapsed(),
                    true,
                    Some(if execute {
                        format!("{executed} directive change(s)")
                    } else {
                        format!("{} mode: no DNS effect", mode.as_str())
                    }),
                ));
            }
        }

        record.steps = steps;
        self.metrics.touch_last_decision();
        self.audit.emit(&DecisionAudit {
            event: "agent_decision",
            record: &record,
        });
        let mut st = self.state.lock();
        if st.history.len() >= self.cfg.history {
            st.history.pop_front();
        }
        st.history.push_back(record);
    }

    fn step(
        &self,
        step: &'static str,
        d: Duration,
        ok: bool,
        detail: Option<String>,
    ) -> StepRecord {
        self.metrics.step(step, d.as_secs_f64());
        StepRecord {
            step,
            duration_ms: u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
            ok,
            detail,
        }
    }

    /// Turn an accepted decision into a directive. Returns whether anything changed.
    fn install(&self, c: &Candidate, a: &Accepted, decision_id: &str) -> bool {
        let now = Instant::now();
        let mut st = self.state.lock();
        let (kind, until) = match a.action {
            Action::Proceed => {
                if let Some(old) = st.directives.remove(&c.hostname) {
                    self.directive_changed(&mut st, &c.hostname, &old, "cleared_by_agent", now);
                    return true;
                }
                return false;
            }
            Action::Escalate => return false,
            Action::Hold => {
                let Some(target) = c.written.clone() else {
                    return false;
                };
                (
                    DirectiveKind::Hold {
                        target,
                        state: c.state,
                    },
                    now + a.hold.unwrap_or(Duration::ZERO),
                )
            }
            Action::Failover | Action::Failback => {
                let pop = if a.action == Action::Failover {
                    c.secondary.clone()
                } else {
                    c.primary.clone()
                };
                // Renewing the same pin extends it without spending budget.
                if let Some(d) = st.directives.get_mut(&c.hostname) {
                    if matches!(&d.kind, DirectiveKind::Pin { pop: p } if *p == pop) {
                        d.until = now + self.cfg.directive_ttl;
                        d.decision_id = decision_id.to_string();
                        self.metrics.directive_event("renewed");
                        return true;
                    }
                }
                (DirectiveKind::Pin { pop }, now + self.cfg.directive_ttl)
            }
        };
        let d = Directive {
            kind,
            action: a.action,
            until,
            decision_id: decision_id.to_string(),
        };
        prune(&mut st.actions, now);
        st.actions.push_back(now);
        self.metrics.directive_event("installed");
        self.audit.emit(&DirectiveAudit {
            ts_unix_ms: unix_ms(),
            event: "agent_directive",
            hostname: &c.hostname,
            kind: d.kind_str(),
            action: d.action,
            change: "installed",
            decision_id,
        });
        st.directives.insert(c.hostname.clone(), d);
        true
    }

    fn directive_changed(
        &self,
        st: &mut AgentState,
        hostname: &str,
        d: &Directive,
        change: &str,
        now: Instant,
    ) {
        if matches!(d.kind, DirectiveKind::Hold { .. }) {
            st.hold_cooldown_until
                .insert(hostname.to_string(), now + self.cfg.hold_cooldown);
        }
        self.metrics.directive_event(change);
        self.audit.emit(&DirectiveAudit {
            ts_unix_ms: unix_ms(),
            event: "agent_directive",
            hostname,
            kind: d.kind_str(),
            action: d.action,
            change,
            decision_id: &d.decision_id,
        });
    }

    fn expire(&self, now: Instant) {
        let mut st = self.state.lock();
        let expired: Vec<String> = st
            .directives
            .iter()
            .filter(|(_, d)| d.until <= now)
            .map(|(h, _)| h.clone())
            .collect();
        for h in expired {
            if let Some(d) = st.directives.remove(&h) {
                self.directive_changed(&mut st, &h, &d, "expired", now);
            }
        }
        st.hold_cooldown_until.retain(|_, until| *until > now);
    }

    fn clear_directives(&self, change: &str) {
        let now = Instant::now();
        let mut st = self.state.lock();
        let all = std::mem::take(&mut st.directives);
        for (h, d) in &all {
            self.directive_changed(&mut st, h, d, change, now);
        }
        drop(st);
        self.publish_gauges();
    }

    #[allow(clippy::significant_drop_tightening)] // one critical section on purpose
    fn apply_directives(
        &self,
        cfg: &Config,
        health: &HealthTracker,
        policy: &PolicyEngine,
        plans: &mut [(&HostnameConfig, DesireResult)],
    ) {
        let now = Instant::now();
        let mut st = self.state.lock();
        for (host, desire) in plans.iter_mut() {
            let Some(d) = st.directives.get(&host.name).cloned() else {
                continue;
            };
            if policy.override_of(&host.name) != ManualOverride::None {
                st.directives.remove(&host.name);
                self.directive_changed(&mut st, &host.name, &d, "cleared_manual_override", now);
                continue;
            }
            match &d.kind {
                DirectiveKind::Pin { pop } => {
                    if !health.is_up(pop) {
                        st.directives.remove(&host.name);
                        self.directive_changed(&mut st, &host.name, &d, "revoked_target_down", now);
                        continue;
                    }
                    desire.target = target_for_pops(cfg, host, &[pop.as_str()]);
                    desire.state = if *pop == host.primary {
                        ServingState::Primary
                    } else {
                        ServingState::Secondary
                    };
                    desire.both_down = false;
                    desire.reason = format!("agent_{}:{}", d.action.as_str(), d.decision_id);
                }
                DirectiveKind::Hold { target, state } => {
                    if desire.both_down {
                        continue; // fail-open already keeps the last target
                    }
                    if desire.target == *target {
                        st.directives.remove(&host.name);
                        self.directive_changed(&mut st, &host.name, &d, "satisfied", now);
                        continue;
                    }
                    desire.target = target.clone();
                    desire.state = *state;
                    desire.reason = format!("agent_hold:{}", d.decision_id);
                }
            }
        }
    }

    fn publish_gauges(&self) {
        let now = Instant::now();
        let mut st = self.state.lock();
        prune(&mut st.calls, now);
        prune(&mut st.actions, now);
        let holds = st
            .directives
            .values()
            .filter(|d| matches!(d.kind, DirectiveKind::Hold { .. }))
            .count();
        self.metrics.directives(holds, st.directives.len() - holds);
        self.metrics.budgets(
            left(st.calls.len(), self.cfg.max_calls_per_hour),
            left(st.actions.len(), self.cfg.max_actions_per_hour),
        );
    }

    pub fn status(&self) -> AgentStatus {
        let now = Instant::now();
        let mut st = self.state.lock();
        prune(&mut st.calls, now);
        prune(&mut st.actions, now);
        AgentStatus {
            configured_mode: self.ceiling.as_str(),
            mode: self.mode().as_str(),
            model: self.chain.primary_model().to_string(),
            in_flight: self.busy.load(Ordering::Acquire),
            calls_last_hour: st.calls.len(),
            max_calls_per_hour: self.cfg.max_calls_per_hour,
            actions_last_hour: st.actions.len(),
            max_actions_per_hour: self.cfg.max_actions_per_hour,
            error_backoff_s: if self.chain.all_open(now) {
                self.chain
                    .status()
                    .iter()
                    .filter_map(|b| b.open_for_s)
                    .min()
            } else {
                None
            },
            backends: self.chain.status(),
            last_error: st.last_error.clone(),
            directives: st.directives.iter().map(|(h, d)| d.view(h, now)).collect(),
            hold_cooldowns: st
                .hold_cooldown_until
                .iter()
                .map(|(h, t)| (h.clone(), t.saturating_duration_since(now).as_secs()))
                .collect(),
            decisions_recorded: st.history.len(),
        }
    }

    /// Newest first.
    pub fn decisions(&self, limit: usize) -> Vec<DecisionRecord> {
        self.state
            .lock()
            .history
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }
}

fn model_decision(
    c: &Candidate,
    d: &RawDecision,
    effective: Action,
    hold: Option<Duration>,
) -> HostDecision {
    HostDecision {
        hostname: c.hostname.clone(),
        triggers: c.triggers.clone(),
        plan: c.plan.clone(),
        requested: Some(d.action),
        effective,
        confidence: Some(d.confidence),
        hold_seconds: hold.map(|h| h.as_secs()),
        rationale: d.rationale.clone(),
        risks: d.risks.clone(),
        verdict: "accepted".into(),
        outcome: "executed",
        agreed: None,
    }
}

fn fallback_decision(c: &Candidate, verdict: &str) -> HostDecision {
    HostDecision {
        hostname: c.hostname.clone(),
        triggers: c.triggers.clone(),
        plan: c.plan.clone(),
        requested: None,
        effective: Action::Proceed,
        confidence: None,
        hold_seconds: None,
        rationale: String::new(),
        risks: Vec::new(),
        verdict: verdict.into(),
        outcome: "fallback",
        agreed: None,
    }
}

/// POP ids whose address / CNAME target appears in `t`.
fn pops_for_target(cfg: &Config, host: &HostnameConfig, t: &DesiredTarget) -> Vec<String> {
    match t {
        DesiredTarget::A(ips) => cfg
            .pops
            .iter()
            .filter(|(_, p)| ips.contains(&p.public_ipv4))
            .map(|(id, _)| id.clone())
            .collect(),
        DesiredTarget::Cname(target) => {
            let norm = |s: &str| s.trim_end_matches('.').to_ascii_lowercase();
            host.cname_targets
                .iter()
                .filter(|(_, v)| norm(v) == norm(target))
                .map(|(id, _)| id.clone())
                .collect()
        }
    }
}

fn format_target(t: &DesiredTarget) -> String {
    match t {
        DesiredTarget::A(ips) => ips
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(","),
        DesiredTarget::Cname(c) => format!("CNAME:{c}"),
    }
}

fn pop_health_str(h: PopHealth) -> &'static str {
    match h {
        PopHealth::Up => "up",
        PopHealth::Down => "down",
        PopHealth::Unknown => "unknown",
    }
}
