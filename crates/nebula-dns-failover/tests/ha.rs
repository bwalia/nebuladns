//! Controller fallback chain over real HTTP: a standby polls the primary's
//! `/v1/ha/heartbeat`, stays passive (no DNS writes) while the primary is
//! healthy, takes over when it dies, and hands back when it returns.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use nebula_dns_failover::api::{router, ApiState, StatusSnapshot};
use nebula_dns_failover::apply::reconcile_all;
use nebula_dns_failover::audit::AuditLog;
use nebula_dns_failover::ha::HaNode;
use nebula_dns_failover::health::HealthTracker;
use nebula_dns_failover::metrics::FailoverMetrics;
use nebula_dns_failover::policy::PolicyEngine;
use nebula_dns_failover::provider::{ApplyOutcome, DnsRecord, Provider, ProviderError};
use nebula_dns_failover::Config;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::sync::RwLock;

const HOST: &str = "edge.example.com";
const LON1: Ipv4Addr = Ipv4Addr::new(195, 20, 255, 201);
const LON2: Ipv4Addr = Ipv4Addr::new(85, 190, 106, 189);

#[derive(Default)]
struct FakeProvider {
    current: Mutex<Option<Vec<Ipv4Addr>>>,
    writes: Mutex<u32>,
}

#[async_trait]
impl Provider for FakeProvider {
    async fn ready(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    async fn get_records(&self, _: &str) -> Result<Vec<DnsRecord>, ProviderError> {
        Ok(Vec::new())
    }
    async fn upsert_a(
        &self,
        _: &str,
        ips: &[Ipv4Addr],
        _: u32,
        _: &str,
        _: bool,
        dry_run: bool,
    ) -> Result<ApplyOutcome, ProviderError> {
        let mut cur = self.current.lock();
        if cur.as_deref() == Some(ips) {
            return Ok(ApplyOutcome::Noop);
        }
        if dry_run {
            return Ok(ApplyOutcome::Planned);
        }
        *cur = Some(ips.to_vec());
        drop(cur);
        *self.writes.lock() += 1;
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

fn config(node: &str, priority: u32, peer: &str, peer_url: &str, peer_priority: u32) -> Config {
    let text = format!(
        r#"
consecutive_fail = 1
consecutive_ok = 1

[ha]
cluster = "pop0-uk"
node = "{node}"
priority = {priority}
takeover_after = 2
yield_after = 2
peer_timeout = "1s"

[[ha.peers]]
name = "{peer}"
url = "{peer_url}"
priority = {peer_priority}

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
    let cfg: Config = toml::from_str(&text).unwrap();
    cfg.validate().unwrap();
    cfg
}

/// Serve a node's operator API (heartbeat included) on `listener`.
fn serve(cfg: &Config, node: Arc<HaNode>, listener: TcpListener) -> tokio::task::JoinHandle<()> {
    let (reconcile_tx, rx) = tokio::sync::mpsc::channel(1);
    let state = ApiState {
        metrics: FailoverMetrics::new(),
        status: Arc::new(RwLock::new(StatusSnapshot {
            dry_run: false,
            ready: true,
            pops: vec![],
            hostnames: vec![],
        })),
        policy: Arc::new(RwLock::new(PolicyEngine::new(cfg))),
        api_token_sha256: None,
        reconcile_tx,
        agent: None,
        ha: Some(node),
    };
    tokio::spawn(async move {
        let _keep = rx;
        axum::serve(listener, router(state)).await.unwrap();
    })
}

async fn listener() -> (TcpListener, SocketAddr) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    (l, a)
}

struct Writer {
    cfg: Config,
    node: Arc<HaNode>,
    health: HealthTracker,
    policy: PolicyEngine,
    metrics: FailoverMetrics,
    audit: AuditLog,
}

impl Writer {
    fn new(cfg: Config) -> Self {
        let metrics = FailoverMetrics::new();
        let node = Arc::new(HaNode::new(cfg.ha.as_ref().unwrap(), metrics.ha()).unwrap());
        node.set_provider_ready(true);
        Self {
            health: HealthTracker::new(&cfg).unwrap(),
            policy: PolicyEngine::new(&cfg),
            audit: AuditLog::new(None).unwrap(),
            node,
            metrics,
            cfg,
        }
    }

    /// One daemon round: poll peers, then reconcile with the role.
    async fn round(&mut self, dns: &FakeProvider) -> bool {
        let active = self.node.evaluate().await;
        let s = reconcile_all(
            &self.cfg,
            &self.health,
            &mut self.policy,
            dns,
            &self.metrics,
            &self.audit,
            None,
            false,
            active,
        )
        .await;
        self.node.record_round(!s.apply_failed);
        active
    }
}

#[tokio::test]
async fn standby_takes_over_when_primary_dies_and_hands_back() {
    let dns = FakeProvider::default();
    let (l1, a1) = listener().await;
    let (l2, a2) = listener().await;
    let ns1_cfg = config("ns1", 0, "ns2", &format!("http://{a2}"), 1);
    let ns2_cfg = config("ns2", 1, "ns1", &format!("http://{a1}"), 0);

    // Primary ns1 (priority 0) writes at once.
    let mut ns1 = Writer::new(ns1_cfg.clone());
    let ns1_task = serve(&ns1.cfg, ns1.node.clone(), l1);
    ns1.health.force_sample("lon1", true);
    ns1.health.force_sample("lon2", true);
    assert!(ns1.round(&dns).await, "most preferred node writes at once");
    assert_eq!(dns.current.lock().clone(), Some(vec![LON1]));

    // Standby ns2 (priority 1) watches ns1 and stays passive.
    let mut ns2 = Writer::new(ns2_cfg);
    let _ns2_task = serve(&ns2.cfg, ns2.node.clone(), l2);
    ns2.health.force_sample("lon1", true);
    ns2.health.force_sample("lon2", true);
    for _ in 0..3 {
        assert!(!ns2.round(&dns).await, "ns1 healthy: ns2 stays passive");
    }

    // ns1 dies, then lon1 dies: ns2 must cover both failures.
    ns1_task.abort();
    let _ = ns1_task.await;
    drop(ns1);
    ns2.health.force_sample("lon1", false);
    assert!(!ns2.round(&dns).await, "one missed heartbeat is not enough");
    assert_eq!(*dns.writes.lock(), 1, "passive node never writes");
    assert_eq!(dns.current.lock().clone(), Some(vec![LON1]));
    assert!(ns2.round(&dns).await, "second missed heartbeat: take over");
    assert_eq!(dns.current.lock().clone(), Some(vec![LON2]));

    let st = ns2.node.status();
    assert!(st.active && st.reason.contains("ns1 down"), "{st:?}");
    let m = ns2.metrics.render().unwrap();
    for needle in [
        r#"nebula_dns_failover_ha_active{cluster="pop0-uk",node="ns2"} 1"#,
        r#"nebula_dns_failover_ha_peer_up{cluster="pop0-uk",peer="ns1"} 0"#,
        r#"nebula_dns_failover_ha_role_changes_total{to="active"} 1"#,
        r#"nebula_dns_failover_ha_peer_polls_total{peer="ns1",result="unreachable"} 2"#,
    ] {
        assert!(m.contains(needle), "missing {needle}\n{m}");
    }

    // ns1 restarts on the same address and sees ns2 active: it waits.
    let l1 = TcpListener::bind(a1).await.unwrap();
    let mut ns1 = Writer::new(ns1_cfg);
    let _ns1_task = serve(&ns1.cfg, ns1.node.clone(), l1);
    ns1.health.force_sample("lon1", false);
    ns1.health.force_sample("lon2", true);
    assert!(
        !ns1.round(&dns).await,
        "returning primary waits for hand-back"
    );
    assert!(ns1.node.status().reason.contains("hand back"));

    // ns2 needs yield_after (2) healthy heartbeats from ns1 to yield.
    assert!(ns2.round(&dns).await);
    assert!(!ns2.round(&dns).await, "ns2 yields");
    assert!(ns1.round(&dns).await, "primary writes again");
    assert_eq!(*dns.writes.lock(), 2, "no write during the hand-back");
}

#[tokio::test]
async fn passive_round_plans_but_never_writes() {
    let dns = FakeProvider::default();
    let mut w = Writer::new(config("ns2", 1, "ns1", "http://127.0.0.1:9", 0));
    w.health.force_sample("lon1", true);
    w.health.force_sample("lon2", true);
    assert!(!w.round(&dns).await);
    assert_eq!(*dns.writes.lock(), 0);
    let m = w.metrics.render().unwrap();
    assert!(
        m.contains(r#"dns_apply_total{hostname="edge.example.com",result="standby"} 1"#),
        "{m}"
    );
    // The passive node still reports itself healthy (its reads worked).
    assert!(w.node.heartbeat().healthy);
}
