//! Controller fallback chain (`[ha]`).
//!
//! Several controllers run the same config (for example ns1 → ns2 → a third
//! box). Every node probes the POPs and plans every round, but only the
//! **active** node calls the DNS provider's write path; passive nodes plan
//! read-only (exactly like `dry_run`), so they stay warm and take over with
//! a correct view.
//!
//! Each round a node polls every peer's `GET /v1/ha/heartbeat`:
//!
//! * A more-preferred peer (lower `priority`) is **considered up** until it
//!   has been unreachable, wrong-cluster or self-reported unhealthy for
//!   `takeover_after` consecutive rounds, and considered up again once it
//!   has been healthy for `yield_after` consecutive rounds.
//! * A node is active iff no more-preferred peer is considered up **and** no
//!   less-preferred peer currently reports itself active and healthy (clean
//!   hand-back: the returning primary waits one round for the standby to
//!   yield instead of writing alongside it).
//!
//! A node reports itself healthy when its provider answered and its last
//! good reconcile is younger than `stale_after`. So a primary whose
//! Cloudflare token broke, or whose loop is wedged, is replaced as well as
//! one that is down.
//!
//! Split brain (both sides active) needs a partition between controllers in
//! which both still reach the DNS provider. Both then write from their own
//! probes, which agree unless the partition also splits their view of the
//! POPs. `nebula_dns_failover_ha_active` summed per `cluster` alerts on 0
//! (nobody writing) and on >1.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::{HaConfig, HaPeerConfig};

/// What `GET /v1/ha/heartbeat` returns.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Heartbeat {
    pub cluster: String,
    pub node: String,
    pub priority: u32,
    pub active: bool,
    pub healthy: bool,
    /// Seconds since the last good reconcile (None: never).
    pub last_good_reconcile_age_s: Option<u64>,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerStatus {
    pub name: String,
    pub url: String,
    pub priority: u32,
    pub considered_up: bool,
    pub healthy_streak: u32,
    pub unhealthy_streak: u32,
    pub last_result: &'static str,
    pub last_error: Option<String>,
    pub last_heartbeat: Option<Heartbeat>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HaStatus {
    pub cluster: String,
    pub node: String,
    pub priority: u32,
    pub active: bool,
    pub healthy: bool,
    pub reason: String,
    pub peers: Vec<PeerStatus>,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct NodeLabels {
    cluster: String,
    node: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PeerLabels {
    cluster: String,
    peer: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct PollLabels {
    peer: String,
    result: String,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq, EncodeLabelSet)]
struct RoleLabels {
    to: String,
}

/// `nebula_dns_failover_ha_*`.
#[derive(Debug, Clone, Default)]
pub struct HaMetrics {
    active: Family<NodeLabels, Gauge>,
    healthy: Family<NodeLabels, Gauge>,
    priority: Family<NodeLabels, Gauge>,
    peer_up: Family<PeerLabels, Gauge>,
    polls: Family<PollLabels, Counter>,
    role_changes: Family<RoleLabels, Counter>,
}

impl HaMetrics {
    pub fn register(parent: &mut Registry) -> Self {
        let m = Self::default();
        let r = parent.sub_registry_with_prefix("ha");
        r.register(
            "active",
            "1 when this controller is the chain's DNS writer.",
            m.active.clone(),
        );
        r.register(
            "healthy",
            "1 when this controller reports itself healthy to its peers.",
            m.healthy.clone(),
        );
        r.register(
            "priority",
            "This controller's place in the chain (0 = most preferred).",
            m.priority.clone(),
        );
        r.register(
            "peer_up",
            "1 while a peer is considered up (after takeover/yield hysteresis).",
            m.peer_up.clone(),
        );
        r.register(
            "peer_polls",
            "Heartbeat polls by peer and result (ok|unhealthy|unreachable|bad_response|wrong_cluster).",
            m.polls.clone(),
        );
        r.register(
            "role_changes",
            "Transitions of this controller to active or passive.",
            m.role_changes.clone(),
        );
        m
    }
}

#[derive(Debug)]
struct Peer {
    cfg: HaPeerConfig,
    considered_up: bool,
    healthy_streak: u32,
    unhealthy_streak: u32,
    last_result: &'static str,
    last_error: Option<String>,
    last: Option<Heartbeat>,
}

#[derive(Debug)]
struct State {
    active: bool,
    reason: String,
    provider_ready: bool,
    last_good: Option<Instant>,
    peers: Vec<Peer>,
}

#[derive(Debug)]
pub struct HaNode {
    cfg: HaConfig,
    http: reqwest::Client,
    metrics: HaMetrics,
    state: Mutex<State>,
}

/// Result of one poll, before hysteresis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollResult {
    Ok(Heartbeat),
    Unhealthy(Heartbeat),
    Unreachable(String),
    BadResponse(String),
    WrongCluster(String),
}

impl PollResult {
    fn label(&self) -> &'static str {
        match self {
            Self::Ok(_) => "ok",
            Self::Unhealthy(_) => "unhealthy",
            Self::Unreachable(_) => "unreachable",
            Self::BadResponse(_) => "bad_response",
            Self::WrongCluster(_) => "wrong_cluster",
        }
    }
}

impl HaNode {
    pub fn new(cfg: &HaConfig, metrics: &HaMetrics) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(cfg.peer_timeout)
            // Fresh connection per poll: a peer whose listener is gone must
            // fail even if an old keep-alive connection still answers.
            .pool_max_idle_per_host(0)
            .user_agent(concat!(
                "nebula-dns-failover-ha/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()?;
        let peers = cfg
            .peers
            .iter()
            .map(|p| Peer {
                cfg: p.clone(),
                // Conservative start: assume every peer is alive, so a
                // standby that boots never writes before `takeover_after`.
                considered_up: true,
                healthy_streak: 0,
                unhealthy_streak: 0,
                last_result: "never",
                last_error: None,
                last: None,
            })
            .collect();
        let top = cfg.peers.iter().all(|p| p.priority > cfg.priority);
        let node = Self {
            cfg: cfg.clone(),
            http,
            metrics: metrics.clone(),
            state: Mutex::new(State {
                active: false,
                reason: if top {
                    "starting (most preferred)".into()
                } else {
                    "starting (waiting for peers)".into()
                },
                provider_ready: false,
                last_good: None,
                peers,
            }),
        };
        node.publish();
        Ok(node)
    }

    pub fn is_active(&self) -> bool {
        self.state.lock().active
    }

    /// Provider reachability, as seen at startup or by the last round.
    pub fn set_provider_ready(&self, ready: bool) {
        self.state.lock().provider_ready = ready;
    }

    /// Call after every reconcile round. `ok` is false when any provider
    /// call failed.
    pub fn record_round(&self, ok: bool) {
        let mut st = self.state.lock();
        if ok {
            st.last_good = Some(Instant::now());
            st.provider_ready = true;
        }
        drop(st);
        self.publish();
    }

    fn healthy_locked(&self, st: &State) -> bool {
        st.provider_ready
            && st
                .last_good
                .is_some_and(|t| t.elapsed() <= self.cfg.stale_after)
    }

    pub fn heartbeat(&self) -> Heartbeat {
        let st = self.state.lock();
        Heartbeat {
            cluster: self.cfg.cluster.clone(),
            node: self.cfg.node.clone(),
            priority: self.cfg.priority,
            active: st.active,
            healthy: self.healthy_locked(&st),
            last_good_reconcile_age_s: st.last_good.map(|t| t.elapsed().as_secs()),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    async fn poll(&self, peer: &HaPeerConfig) -> PollResult {
        let url = format!("{}/v1/ha/heartbeat", peer.url.trim_end_matches('/'));
        let resp = match self.http.get(&url).send().await {
            Ok(r) => r,
            Err(e) => return PollResult::Unreachable(e.without_url().to_string()),
        };
        if !resp.status().is_success() {
            return PollResult::BadResponse(format!("http {}", resp.status().as_u16()));
        }
        let hb: Heartbeat = match resp.json().await {
            Ok(h) => h,
            Err(e) => return PollResult::BadResponse(e.without_url().to_string()),
        };
        if hb.cluster != self.cfg.cluster || hb.node != peer.name {
            return PollResult::WrongCluster(format!("{}/{}", hb.cluster, hb.node));
        }
        if hb.healthy {
            PollResult::Ok(hb)
        } else {
            PollResult::Unhealthy(hb)
        }
    }

    /// Poll every peer, then decide whether this node writes this round.
    pub async fn evaluate(&self) -> bool {
        let peers: Vec<HaPeerConfig> = self.cfg.peers.clone();
        let results = futures::future::join_all(peers.iter().map(|p| self.poll(p))).await;
        let by_name: BTreeMap<String, PollResult> =
            peers.iter().map(|p| p.name.clone()).zip(results).collect();
        self.apply_polls(&by_name)
    }

    /// Hysteresis and the role decision. Public for tests.
    pub fn apply_polls(&self, results: &BTreeMap<String, PollResult>) -> bool {
        let mut st = self.state.lock();
        for peer in &mut st.peers {
            let Some(res) = results.get(&peer.cfg.name) else {
                continue;
            };
            self.metrics
                .polls
                .get_or_create(&PollLabels {
                    peer: peer.cfg.name.clone(),
                    result: res.label().into(),
                })
                .inc();
            peer.last_result = res.label();
            match res {
                PollResult::Ok(hb) => {
                    peer.healthy_streak = peer.healthy_streak.saturating_add(1);
                    peer.unhealthy_streak = 0;
                    peer.last_error = None;
                    peer.last = Some(hb.clone());
                    if !peer.considered_up && peer.healthy_streak >= self.cfg.yield_after {
                        info!(peer = %peer.cfg.name, "ha peer healthy again");
                        peer.considered_up = true;
                    }
                }
                other => {
                    peer.unhealthy_streak = peer.unhealthy_streak.saturating_add(1);
                    peer.healthy_streak = 0;
                    match other {
                        PollResult::Unhealthy(hb) => {
                            peer.last = Some(hb.clone());
                            peer.last_error = Some("peer reports unhealthy".into());
                        }
                        PollResult::Unreachable(e)
                        | PollResult::BadResponse(e)
                        | PollResult::WrongCluster(e) => {
                            // A heartbeat we could not read says nothing
                            // about whether the peer is active.
                            peer.last = None;
                            peer.last_error = Some(e.clone());
                        }
                        PollResult::Ok(_) => unreachable!(),
                    }
                    if peer.considered_up && peer.unhealthy_streak >= self.cfg.takeover_after {
                        warn!(
                            peer = %peer.cfg.name,
                            rounds = peer.unhealthy_streak,
                            error = ?peer.last_error,
                            "ha peer considered down"
                        );
                        peer.considered_up = false;
                    }
                }
            }
        }

        let mine = self.cfg.priority;
        let blocker = st
            .peers
            .iter()
            .filter(|p| p.cfg.priority < mine && p.considered_up)
            .min_by_key(|p| p.cfg.priority)
            .map(|p| p.cfg.name.clone());
        let handing_back = st
            .peers
            .iter()
            .filter(|p| p.cfg.priority > mine)
            .find(|p| p.last.as_ref().is_some_and(|h| h.active && h.healthy))
            .map(|p| p.cfg.name.clone());
        let (active, reason) = match (blocker, handing_back) {
            (Some(b), _) => (false, format!("passive: {b} is more preferred and up")),
            (None, Some(l)) => (false, format!("passive: waiting for {l} to hand back")),
            (None, None) => {
                let down: Vec<&str> = st
                    .peers
                    .iter()
                    .filter(|p| p.cfg.priority < mine)
                    .map(|p| p.cfg.name.as_str())
                    .collect();
                if down.is_empty() {
                    (true, "active: most preferred".into())
                } else {
                    (true, format!("active: {} down", down.join(", ")))
                }
            }
        };
        if active != st.active {
            let to = if active { "active" } else { "passive" };
            warn!(node = %self.cfg.node, %reason, "ha role change -> {to}");
            self.metrics
                .role_changes
                .get_or_create(&RoleLabels { to: to.into() })
                .inc();
        }
        st.active = active;
        st.reason = reason;
        drop(st);
        self.publish();
        active
    }

    fn publish(&self) {
        let st = self.state.lock();
        let node = NodeLabels {
            cluster: self.cfg.cluster.clone(),
            node: self.cfg.node.clone(),
        };
        self.metrics
            .active
            .get_or_create(&node)
            .set(i64::from(st.active));
        self.metrics
            .healthy
            .get_or_create(&node)
            .set(i64::from(self.healthy_locked(&st)));
        self.metrics
            .priority
            .get_or_create(&node)
            .set(i64::from(self.cfg.priority));
        for p in &st.peers {
            self.metrics
                .peer_up
                .get_or_create(&PeerLabels {
                    cluster: self.cfg.cluster.clone(),
                    peer: p.cfg.name.clone(),
                })
                .set(i64::from(p.considered_up));
        }
    }

    pub fn status(&self) -> HaStatus {
        let st = self.state.lock();
        HaStatus {
            cluster: self.cfg.cluster.clone(),
            node: self.cfg.node.clone(),
            priority: self.cfg.priority,
            active: st.active,
            healthy: self.healthy_locked(&st),
            reason: st.reason.clone(),
            peers: st
                .peers
                .iter()
                .map(|p| PeerStatus {
                    name: p.cfg.name.clone(),
                    url: p.cfg.url.clone(),
                    priority: p.cfg.priority,
                    considered_up: p.considered_up,
                    healthy_streak: p.healthy_streak,
                    unhealthy_streak: p.unhealthy_streak,
                    last_result: p.last_result,
                    last_error: p.last_error.clone(),
                    last_heartbeat: p.last.clone(),
                })
                .collect(),
        }
    }

    pub fn takeover_rounds(&self) -> u32 {
        self.cfg.takeover_after
    }

    pub fn peer_timeout(&self) -> Duration {
        self.cfg.peer_timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(node: &str, priority: u32, peers: &[(&str, u32)]) -> HaConfig {
        HaConfig {
            cluster: "pop0-uk".into(),
            node: node.into(),
            priority,
            peers: peers
                .iter()
                .map(|(n, p)| HaPeerConfig {
                    name: (*n).into(),
                    url: format!("http://{n}.invalid:9126"),
                    priority: *p,
                })
                .collect(),
            takeover_after: 3,
            yield_after: 2,
            peer_timeout: Duration::from_secs(1),
            stale_after: Duration::from_secs(60),
        }
    }

    fn hb(node: &str, priority: u32, active: bool, healthy: bool) -> Heartbeat {
        Heartbeat {
            cluster: "pop0-uk".into(),
            node: node.into(),
            priority,
            active,
            healthy,
            last_good_reconcile_age_s: Some(1),
            version: "t".into(),
        }
    }

    fn polls(items: &[(&str, PollResult)]) -> BTreeMap<String, PollResult> {
        items
            .iter()
            .map(|(n, r)| ((*n).to_string(), r.clone()))
            .collect()
    }

    #[test]
    fn most_preferred_is_active_at_once() {
        let n = HaNode::new(&cfg("ns1", 0, &[("ns2", 1)]), &HaMetrics::default()).unwrap();
        assert!(n.apply_polls(&polls(&[("ns2", PollResult::Unreachable("x".into()))])));
    }

    #[test]
    fn standby_takes_over_after_n_rounds_and_yields_back() {
        let n = HaNode::new(&cfg("ns2", 1, &[("ns1", 0)]), &HaMetrics::default()).unwrap();
        let down = polls(&[("ns1", PollResult::Unreachable("refused".into()))]);
        assert!(!n.apply_polls(&down));
        assert!(!n.apply_polls(&down));
        assert!(n.apply_polls(&down), "third failed round takes over");

        // ns1 back and healthy: one round is not enough (yield_after = 2).
        let up = polls(&[("ns1", PollResult::Ok(hb("ns1", 0, false, true)))]);
        assert!(n.apply_polls(&up));
        assert!(!n.apply_polls(&up), "yields after two healthy rounds");
    }

    #[test]
    fn unhealthy_primary_is_replaced_like_a_dead_one() {
        let n = HaNode::new(&cfg("ns2", 1, &[("ns1", 0)]), &HaMetrics::default()).unwrap();
        let sick = polls(&[("ns1", PollResult::Unhealthy(hb("ns1", 0, true, false)))]);
        for _ in 0..2 {
            assert!(!n.apply_polls(&sick));
        }
        assert!(n.apply_polls(&sick));
    }

    #[test]
    fn returning_primary_waits_for_standby_to_hand_back() {
        let n = HaNode::new(&cfg("ns1", 0, &[("ns2", 1)]), &HaMetrics::default()).unwrap();
        let standby_writing = polls(&[("ns2", PollResult::Ok(hb("ns2", 1, true, true)))]);
        assert!(!n.apply_polls(&standby_writing));
        assert!(n.status().reason.contains("hand back"));
        let standby_yielded = polls(&[("ns2", PollResult::Ok(hb("ns2", 1, false, true)))]);
        assert!(n.apply_polls(&standby_yielded));
        // An unhealthy active standby does not block the primary.
        let n = HaNode::new(&cfg("ns1", 0, &[("ns2", 1)]), &HaMetrics::default()).unwrap();
        let sick = polls(&[("ns2", PollResult::Unhealthy(hb("ns2", 1, true, false)))]);
        assert!(n.apply_polls(&sick));
    }

    #[test]
    fn three_node_chain_promotes_in_order() {
        let c = HaNode::new(
            &cfg("ns3", 2, &[("ns1", 0), ("ns2", 1)]),
            &HaMetrics::default(),
        )
        .unwrap();
        let ns1_down_ns2_up = polls(&[
            ("ns1", PollResult::Unreachable("x".into())),
            ("ns2", PollResult::Ok(hb("ns2", 1, true, true))),
        ]);
        for _ in 0..5 {
            assert!(!c.apply_polls(&ns1_down_ns2_up), "ns2 covers for ns1");
        }
        let both_down = polls(&[
            ("ns1", PollResult::Unreachable("x".into())),
            ("ns2", PollResult::Unreachable("x".into())),
        ]);
        assert!(!c.apply_polls(&both_down));
        assert!(!c.apply_polls(&both_down));
        assert!(
            c.apply_polls(&both_down),
            "ns3 takes over once ns2 is down too"
        );
    }

    #[test]
    fn wrong_cluster_counts_as_down() {
        let n = HaNode::new(&cfg("ns2", 1, &[("ns1", 0)]), &HaMetrics::default()).unwrap();
        let wrong = polls(&[("ns1", PollResult::WrongCluster("other/ns1".into()))]);
        for _ in 0..2 {
            assert!(!n.apply_polls(&wrong));
        }
        assert!(n.apply_polls(&wrong));
    }

    #[test]
    fn health_needs_provider_and_fresh_reconcile() {
        let n = HaNode::new(&cfg("ns1", 0, &[]), &HaMetrics::default()).unwrap();
        assert!(!n.heartbeat().healthy);
        n.record_round(true);
        assert!(n.heartbeat().healthy);
    }
}
