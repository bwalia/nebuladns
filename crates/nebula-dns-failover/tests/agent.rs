//! End-to-end agent review against a mock Claude Messages API and a fake DNS
//! provider: real `reconcile_all` rounds, real HTTP, real guardrails.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use nebula_dns_failover::agent::{Agent, ANTHROPIC_VERSION};
use nebula_dns_failover::apply::reconcile_all;
use nebula_dns_failover::audit::AuditLog;
use nebula_dns_failover::config::AgentMode;
use nebula_dns_failover::health::HealthTracker;
use nebula_dns_failover::metrics::FailoverMetrics;
use nebula_dns_failover::policy::PolicyEngine;
use nebula_dns_failover::provider::{ApplyOutcome, DnsRecord, Provider, ProviderError};
use nebula_dns_failover::Config;
use parking_lot::Mutex;
use tokio::net::TcpListener;

const HOST: &str = "app.example.com";
const LON1: Ipv4Addr = Ipv4Addr::new(195, 20, 255, 201);
const LON2: Ipv4Addr = Ipv4Addr::new(85, 190, 106, 189);
const SERVE_URL: &str = "https://www.customer.example/";

#[derive(Default)]
struct FakeProvider {
    current: Mutex<Option<Vec<Ipv4Addr>>>,
    writes: Mutex<Vec<Vec<Ipv4Addr>>>,
}

#[async_trait]
impl Provider for FakeProvider {
    async fn ready(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn get_records(&self, _: &str) -> Result<Vec<DnsRecord>, ProviderError> {
        Ok(Vec::new())
    }
    #[allow(clippy::significant_drop_tightening)]
    async fn upsert_a(
        &self,
        _: &str,
        ips: &[Ipv4Addr],
        _: u32,
        _: &str,
        _: bool,
        _: bool,
    ) -> Result<ApplyOutcome, ProviderError> {
        let mut cur = self.current.lock();
        if cur.as_deref() == Some(ips) {
            return Ok(ApplyOutcome::Noop);
        }
        *cur = Some(ips.to_vec());
        self.writes.lock().push(ips.to_vec());
        Ok(ApplyOutcome::Applied)
    }
    async fn upsert_cname(
        &self,
        _: &str,
        _: &str,
        _: u32,
        _: &str,
        _: bool,
        _: bool,
    ) -> Result<ApplyOutcome, ProviderError> {
        Err(ProviderError::Other("unused".into()))
    }
}

#[derive(Clone)]
struct Mock {
    status: u16,
    reply: Arc<Mutex<serde_json::Value>>,
    delay: Duration,
    seen: Arc<Mutex<Vec<(HeaderMap, serde_json::Value)>>>,
}

async fn messages(
    State(m): State<Mock>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    m.seen.lock().push((headers, body));
    tokio::time::sleep(m.delay).await;
    (
        axum::http::StatusCode::from_u16(m.status).unwrap(),
        Json(m.reply.lock().clone()),
    )
}

async fn mock_claude(decision: serde_json::Value, delay: Duration) -> (SocketAddr, Mock) {
    mock_api(decision, delay, 200).await
}

/// A backend that is "down": every request returns `status` (e.g. 529).
async fn mock_down(status: u16) -> (SocketAddr, Mock) {
    mock_api(serde_json::Value::Null, Duration::ZERO, status).await
}

async fn mock_api(decision: serde_json::Value, delay: Duration, status: u16) -> (SocketAddr, Mock) {
    let text = serde_json::json!({
        "summary": "lon1 failing health; lon2 healthy but failing the customer serve check",
        "decisions": [decision],
    })
    .to_string();
    let reply = if status != 200 {
        serde_json::json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})
    } else {
        serde_json::json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5-5",
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": text}],
            "usage": {"input_tokens": 2100, "output_tokens": 120, "cache_read_input_tokens": 1500},
        })
    };
    let mock = Mock {
        status,
        reply: Arc::new(Mutex::new(reply)),
        delay,
        seen: Arc::default(),
    };
    let app = Router::new()
        .route("/v1/messages", post(messages))
        .with_state(mock.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, mock)
}

fn config(api: SocketAddr, mode: &str, timeout: &str) -> Config {
    config_with(api, mode, timeout, "")
}

/// `extra` is appended to the `[agent]` table (e.g. `[[agent.backends]]`).
fn config_with(api: SocketAddr, mode: &str, timeout: &str, extra: &str) -> Config {
    let text = format!(
        r#"
consecutive_fail = 1
consecutive_ok = 1
ttl = 30

[agent]
mode = "{mode}"
api_base = "http://{api}"
timeout = "{timeout}"
{extra}

[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:9"
zone_name = "example.com"

[pops.lon1]
public_ipv4 = "{LON1}"
health_urls = ["http://127.0.0.1:9/healthz"]

[pops.lon2]
public_ipv4 = "{LON2}"
health_urls = ["http://127.0.0.1:9/healthz"]

[[hostnames]]
name = "{HOST}"
primary = "lon1"
secondary = "lon2"
"#
    );
    let mut cfg: Config = toml::from_str(&text).unwrap();
    cfg.validate().unwrap();
    cfg.agent.api_key = Some("test-key".into());
    cfg
}

struct Rig {
    cfg: Config,
    health: HealthTracker,
    policy: PolicyEngine,
    provider: FakeProvider,
    metrics: FailoverMetrics,
    audit: Arc<AuditLog>,
    agent: Arc<Agent>,
}

impl Rig {
    fn new(cfg: Config) -> Self {
        let metrics = FailoverMetrics::new();
        let audit = Arc::new(AuditLog::new(None).unwrap());
        let agent = Agent::from_config(&cfg, &metrics, audit.clone()).expect("agent enabled");
        Self {
            health: HealthTracker::new(&cfg).unwrap(),
            policy: PolicyEngine::new(&cfg),
            provider: FakeProvider::default(),
            metrics,
            audit,
            agent,
            cfg,
        }
    }

    async fn round(&mut self, inline: bool) {
        reconcile_all(
            &self.cfg,
            &self.health,
            &mut self.policy,
            &self.provider,
            &self.metrics,
            &self.audit,
            Some(&self.agent),
            inline,
            true,
        )
        .await;
    }

    /// Both POPs healthy, DNS written to lon1; then lon1 fails and lon2's
    /// customer serve check returns 502 for three rounds.
    async fn lon1_fails_lon2_cannot_serve(&mut self) {
        self.health.force_sample("lon1", true);
        self.health.force_sample("lon2", true);
        self.round(true).await;
        assert_eq!(self.provider.current.lock().clone(), Some(vec![LON1]));
        self.health.force_sample("lon1", false);
        for _ in 0..3 {
            self.health.force_serve_check("lon2", SERVE_URL, 502);
        }
    }
}

fn hold_decision() -> serde_json::Value {
    serde_json::json!({
        "hostname": HOST,
        "action": "hold",
        "hold_seconds": 120,
        "confidence": 0.86,
        "rationale": "lon2 returns 502 for www.customer.example (streak 3); moving traffic there trades one outage for another.",
        "risks": ["lon1 is failing health checks"],
    })
}

#[tokio::test]
async fn act_mode_hold_keeps_dns_and_records_every_step() {
    let (addr, mock) = mock_claude(hold_decision(), Duration::ZERO).await;
    let mut rig = Rig::new(config(addr, "act", "5s"));
    rig.lon1_fails_lon2_cannot_serve().await;

    rig.round(false).await;

    // The deterministic plan (fail over to lon2) was held: DNS still lon1.
    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON1]));
    assert_eq!(rig.provider.writes.lock().len(), 1);

    // Request shape: auth + version headers, structured output, the snapshot.
    let seen = mock.seen.lock().clone();
    assert_eq!(seen.len(), 1);
    let (headers, body) = &seen[0];
    assert_eq!(headers["x-api-key"], "test-key");
    assert_eq!(headers["anthropic-version"], ANTHROPIC_VERSION);
    assert_eq!(body["output_config"]["format"]["type"], "json_schema");
    let user = body["messages"][0]["content"].as_str().unwrap();
    assert!(user.contains(SERVE_URL) && user.contains("\"failover\""));

    // Decision record: four steps, accepted, executed.
    let rec = rig.agent.decisions(1).remove(0);
    let steps: Vec<_> = rec.steps.iter().map(|s| s.step).collect();
    assert_eq!(steps, ["snapshot", "llm", "guardrails", "execute"]);
    assert_eq!(rec.trigger, "failover");
    let d = &rec.decisions[0];
    assert_eq!(d.outcome, "executed");
    assert_eq!(d.verdict, "accepted");
    assert_eq!(d.hold_seconds, Some(120));
    assert_eq!(rig.agent.status().directives.len(), 1);

    let m = rig.metrics.render().unwrap();
    for needle in [
        r#"nebula_dns_failover_agent_invocations_total{trigger="failover",result="ok"} 1"#,
        r#"nebula_dns_failover_agent_decisions_total{hostname="app.example.com",action="hold",outcome="executed"} 1"#,
        r#"nebula_dns_failover_agent_directives_active{kind="hold"} 1"#,
        r#"nebula_dns_failover_agent_tokens_total{kind="cache_read"} 1500"#,
        r#"nebula_dns_failover_agent_step_duration_seconds_count{step="llm"} 1"#,
        r#"nebula_dns_failover_agent_mode{mode="act"} 1"#,
    ] {
        assert!(m.contains(needle), "missing {needle}\n{m}");
    }

    // Same situation next round: cooldown, no second call, still held.
    rig.round(false).await;
    assert_eq!(mock.seen.lock().len(), 1);
    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON1]));

    // Kill switch: dropping to shadow releases the hold at once.
    rig.agent.set_mode(AgentMode::Shadow).unwrap();
    rig.round(false).await;
    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON2]));
    assert!(rig.agent.set_mode(AgentMode::Act).is_ok());
}

#[tokio::test]
async fn timeout_falls_back_to_deterministic_failover() {
    let (addr, _mock) = mock_claude(hold_decision(), Duration::from_secs(3)).await;
    let mut rig = Rig::new(config(addr, "act", "300ms"));
    rig.lon1_fails_lon2_cannot_serve().await;

    let started = std::time::Instant::now();
    rig.round(false).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "round waited past the agent timeout"
    );

    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON2]));
    let rec = rig.agent.decisions(1).remove(0);
    assert_eq!(rec.result, "timeout");
    assert_eq!(rec.decisions[0].outcome, "fallback");
    let backends = rig.agent.status().backends;
    assert_eq!(backends.len(), 1);
    assert!(backends[0]
        .last_error
        .as_deref()
        .unwrap()
        .contains("timeout"));
    assert_eq!(rec.attempts[0].result, "timeout");
    assert!(rig.metrics.render().unwrap().contains(
        r#"nebula_dns_failover_agent_invocations_total{trigger="failover",result="timeout"} 1"#
    ));
}

#[tokio::test]
async fn shadow_mode_records_but_never_changes_dns() {
    let (addr, _mock) = mock_claude(hold_decision(), Duration::ZERO).await;
    let mut rig = Rig::new(config(addr, "shadow", "5s"));
    rig.lon1_fails_lon2_cannot_serve().await;

    rig.round(true).await;

    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON2]));
    let rec = rig.agent.decisions(1).remove(0);
    assert_eq!(rec.decisions[0].outcome, "shadow");
    assert_eq!(
        rec.decisions[0]
            .requested
            .map(nebula_dns_failover::agent::Action::as_str),
        Some("hold")
    );
    assert!(rig.agent.status().directives.is_empty());
    // Shadow cannot be raised to act at runtime.
    assert!(rig.agent.set_mode(AgentMode::Act).is_err());
}

#[tokio::test]
async fn guardrail_blocks_failover_to_a_down_pop() {
    let decision = serde_json::json!({
        "hostname": HOST, "action": "failover", "hold_seconds": 0,
        "confidence": 0.99, "rationale": "r", "risks": [],
    });
    let (addr, _mock) = mock_claude(decision, Duration::ZERO).await;
    let mut rig = Rig::new(config(addr, "act", "5s"));
    rig.health.force_sample("lon1", true);
    rig.health.force_sample("lon2", false);
    rig.round(true).await;
    // lon1 serving and failing its serve check -> review; lon2 is down.
    for _ in 0..3 {
        rig.health.force_serve_check("lon1", SERVE_URL, 503);
    }
    rig.round(false).await;

    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON1]));
    let rec = rig.agent.decisions(1).remove(0);
    assert_eq!(rec.trigger, "serving_pop_degraded");
    assert_eq!(rec.decisions[0].verdict, "rejected:target_not_up");
    assert!(rig.metrics.render().unwrap().contains(
        r#"nebula_dns_failover_agent_guardrail_rejections_total{rule="target_not_up"} 1"#
    ));
}

fn chain(first: SocketAddr, first_timeout: &str, second: SocketAddr) -> String {
    format!(
        r#"breaker_failures = 1

[[agent.backends]]
name = "opus"
model = "claude-opus-5-5"
api_base = "http://{first}"
timeout = "{first_timeout}"

[[agent.backends]]
name = "sonnet"
model = "claude-sonnet-5-5"
api_base = "http://{second}"
"#
    )
}

#[tokio::test]
async fn overloaded_primary_backend_falls_through_to_the_next() {
    let (down, down_mock) = mock_down(529).await;
    let (up, up_mock) = mock_claude(hold_decision(), Duration::ZERO).await;
    let mut rig = Rig::new(config_with(up, "act", "5s", &chain(down, "5s", up)));
    rig.lon1_fails_lon2_cannot_serve().await;

    rig.round(false).await;

    // Sonnet answered "hold", so DNS stays on lon1.
    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON1]));
    assert_eq!(down_mock.seen.lock().len(), 1);
    assert_eq!(up_mock.seen.lock()[0].1["model"], "claude-sonnet-5-5");

    let rec = rig.agent.decisions(1).remove(0);
    assert_eq!(rec.result, "ok");
    assert_eq!(rec.backend.as_deref(), Some("sonnet"));
    assert_eq!(rec.model, "claude-sonnet-5-5");
    let path: Vec<_> = rec
        .attempts
        .iter()
        .map(|a| (a.backend.as_str(), a.result))
        .collect();
    assert_eq!(path, [("opus", "api_error"), ("sonnet", "ok")]);
    assert!(rec.steps[1]
        .detail
        .as_deref()
        .unwrap()
        .contains("opus=api_error -> sonnet=ok"));

    // breaker_failures = 1: the opus breaker is open now.
    let st = rig.agent.status();
    assert_eq!(st.backends[0].breaker, "open");
    assert_eq!(st.backends[1].breaker, "closed");

    let m = rig.metrics.render().unwrap();
    for needle in [
        r#"nebula_dns_failover_agent_chain_failovers_total{from="opus",to="sonnet"} 1"#,
        r#"nebula_dns_failover_agent_backend_requests_total{backend="opus",result="api_error"} 1"#,
        r#"nebula_dns_failover_agent_backend_requests_total{backend="sonnet",result="ok"} 1"#,
        r#"nebula_dns_failover_agent_backend_breaker_state{backend="opus"} 2"#,
    ] {
        assert!(m.contains(needle), "missing {needle}\n{m}");
    }
}

#[tokio::test]
async fn open_breaker_skips_the_backend_without_a_request() {
    let (down, down_mock) = mock_down(503).await;
    let (up, up_mock) = mock_claude(hold_decision(), Duration::ZERO).await;
    let mut cfg = config_with(up, "act", "5s", &chain(down, "5s", up));
    cfg.agent.reevaluate_after = Duration::ZERO;
    let mut rig = Rig::new(cfg);
    rig.lon1_fails_lon2_cannot_serve().await;

    rig.round(false).await; // opus 503 -> open; sonnet answers
                            // New evidence changes the fingerprint and asks again.
    rig.health.force_serve_check("lon2", SERVE_URL, 504);
    rig.round(false).await;

    assert_eq!(down_mock.seen.lock().len(), 1, "open breaker must not send");
    assert_eq!(up_mock.seen.lock().len(), 2);
    let rec = rig.agent.decisions(1).remove(0);
    assert_eq!(rec.attempts[0].result, "breaker_open");
    assert_eq!(rec.backend.as_deref(), Some("sonnet"));
}

#[tokio::test]
async fn slow_primary_times_out_and_the_chain_still_answers_in_budget() {
    let (slow, _) = mock_claude(hold_decision(), Duration::from_secs(3)).await;
    let (fast, _) = mock_claude(hold_decision(), Duration::ZERO).await;
    let mut rig = Rig::new(config_with(fast, "act", "4s", &chain(slow, "400ms", fast)));
    rig.lon1_fails_lon2_cannot_serve().await;

    let t = std::time::Instant::now();
    rig.round(false).await;
    assert!(t.elapsed() < Duration::from_secs(2));
    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON1]));
    let rec = rig.agent.decisions(1).remove(0);
    assert_eq!(rec.attempts[0].result, "timeout");
    assert_eq!(rec.backend.as_deref(), Some("sonnet"));
}

#[tokio::test]
async fn whole_chain_down_keeps_the_deterministic_failover() {
    let (a, _) = mock_down(529).await;
    let (b, _) = mock_down(500).await;
    let mut rig = Rig::new(config_with(a, "act", "5s", &chain(a, "5s", b)));
    rig.lon1_fails_lon2_cannot_serve().await;

    rig.round(false).await;

    // No agent answer: the policy's failover to lon2 is written, on time.
    assert_eq!(rig.provider.current.lock().clone(), Some(vec![LON2]));
    let rec = rig.agent.decisions(1).remove(0);
    assert_eq!(rec.result, "api_error");
    assert_eq!(rec.decisions[0].outcome, "fallback");
    assert!(rig
        .metrics
        .render()
        .unwrap()
        .contains("nebula_dns_failover_agent_chain_exhausted_total 1"));

    // Both breakers open: the next review is skipped outright.
    let st = rig.agent.status();
    assert!(st.backends.iter().all(|b| b.breaker == "open"));
    assert!(st.error_backoff_s.is_some());
}
