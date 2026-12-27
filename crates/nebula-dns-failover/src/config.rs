//! YAML/TOML-shaped configuration for the failover controller.
//!
//! Config is TOML (NebulaDNS convention). Duration fields accept `"10s"`, `"2m"`,
//! or integer seconds.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("read config: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("{0}")]
    Validation(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Bind for `/livez`, `/readyz`, `/metrics`, `/v1/status`.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// When true, log planned DNS writes but never call the provider mutate path.
    #[serde(default)]
    pub dry_run: bool,
    #[serde(
        default = "default_interval",
        deserialize_with = "deserialize_duration"
    )]
    pub interval: Duration,
    #[serde(
        default = "default_probe_timeout",
        deserialize_with = "deserialize_duration"
    )]
    pub probe_timeout: Duration,
    #[serde(default = "default_consecutive_fail")]
    pub consecutive_fail: u32,
    #[serde(default = "default_consecutive_ok")]
    pub consecutive_ok: u32,
    /// Optional soak before failback after primary recovers.
    #[serde(default, deserialize_with = "deserialize_opt_duration")]
    pub failback_delay: Option<Duration>,
    #[serde(default = "default_ttl")]
    pub ttl: u32,
    /// `all` (default) or `any` — how multiple health URLs combine.
    #[serde(default = "default_require")]
    pub require: RequireMode,
    pub provider: ProviderConfig,
    pub pops: BTreeMap<String, PopConfig>,
    pub hostnames: Vec<HostnameConfig>,
    /// Optional shared bearer for mutating `/v1/hostnames/...` endpoints.
    /// Env `FAILOVER_API_TOKEN` overrides when set.
    #[serde(default)]
    pub api_token: Option<String>,
    /// Optional Claude-backed reviewer for failover decisions (`[agent]`).
    #[serde(default)]
    pub agent: AgentConfig,
    /// Optional controller chain (`[ha]`): several controllers watch each
    /// other and only the most-preferred healthy one writes DNS.
    #[serde(default)]
    pub ha: Option<HaConfig>,
}

/// How much authority the AI agent has.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    /// Never called.
    #[default]
    Off,
    /// Decides and records (metrics, audit, `/v1/agent/decisions`) but never
    /// changes what DNS is written.
    Shadow,
    /// Decisions that pass the guardrails change the written DNS target.
    Act,
}

impl AgentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Act => "act",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "act" => Some(Self::Act),
            _ => None,
        }
    }
}

/// `[agent]`: an LLM reviews proposed transitions and anomalies. Deterministic
/// guardrails bound everything it can do, and any failure falls back to the
/// deterministic policy. The API key comes from `ANTHROPIC_API_KEY` (or a
/// bearer from `ANTHROPIC_AUTH_TOKEN`), never from this file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    #[serde(default)]
    pub mode: AgentMode,
    #[serde(default = "default_agent_model")]
    pub model: String,
    #[serde(default = "default_agent_api_base")]
    pub api_base: String,
    /// `low` | `medium` | `high` | `xhigh` | `max`.
    #[serde(default = "default_agent_effort")]
    pub effort: String,
    #[serde(default = "default_agent_max_tokens")]
    pub max_tokens: u32,
    /// Server-side refusal fallback (`fallbacks: "default"`). Turn off for
    /// gateways / platforms that reject the beta.
    #[serde(default = "default_true")]
    pub refusal_fallback: bool,
    /// Whole-chain deadline for one review: every backend attempt together.
    /// In `act` mode the reconcile round waits at most this long.
    #[serde(
        default = "default_agent_timeout",
        deserialize_with = "deserialize_duration"
    )]
    pub timeout: Duration,
    /// Below this the decision is discarded and the deterministic one stands.
    #[serde(default = "default_agent_min_confidence")]
    pub min_confidence: f64,
    /// LLM call budget per rolling hour.
    #[serde(default = "default_agent_max_calls")]
    pub max_calls_per_hour: u32,
    /// Agent-initiated DNS changes (failover / failback / hold) per rolling hour.
    #[serde(default = "default_agent_max_actions")]
    pub max_actions_per_hour: u32,
    /// Longest a hold may delay a deterministic transition.
    #[serde(
        default = "default_agent_max_hold",
        deserialize_with = "deserialize_duration"
    )]
    pub max_hold: Duration,
    /// After a hold ends, no new hold for the same hostname for this long.
    #[serde(
        default = "default_agent_hold_cooldown",
        deserialize_with = "deserialize_duration"
    )]
    pub hold_cooldown: Duration,
    /// Lifetime of an agent failover / failback pin before deterministic
    /// policy takes over again (the agent may renew it).
    #[serde(
        default = "default_agent_directive_ttl",
        deserialize_with = "deserialize_duration"
    )]
    pub directive_ttl: Duration,
    /// Re-ask about an unchanged situation at most this often.
    #[serde(
        default = "default_agent_reevaluate",
        deserialize_with = "deserialize_duration"
    )]
    pub reevaluate_after: Duration,
    /// Consecutive failing rounds of one serve check on the serving POP that
    /// count as a `serving_pop_degraded` trigger.
    #[serde(default = "default_agent_serve_rounds")]
    pub serve_check_trigger_rounds: u32,
    /// Up/down flips in a POP's recent probe history that count as flapping.
    #[serde(default = "default_agent_flap_flips")]
    pub flap_flips: u32,
    /// Decisions kept for `/v1/agent/decisions`.
    #[serde(default = "default_agent_history")]
    pub history: usize,
    /// Fallback chain (`[[agent.backends]]`), tried in order until one
    /// answers. Empty: one backend built from the fields above. When every
    /// backend fails the deterministic plan stands.
    #[serde(default)]
    pub backends: Vec<AgentBackendConfig>,
    /// Consecutive failures that open a backend's circuit breaker.
    #[serde(default = "default_breaker_failures")]
    pub breaker_failures: u32,
    /// First open period; doubles on each failed half-open trial.
    #[serde(
        default = "default_breaker_cooldown",
        deserialize_with = "deserialize_duration"
    )]
    pub breaker_cooldown: Duration,
    #[serde(
        default = "default_breaker_max_cooldown",
        deserialize_with = "deserialize_duration"
    )]
    pub breaker_max_cooldown: Duration,
    #[serde(skip)]
    pub api_key: Option<String>,
    #[serde(skip)]
    pub auth_token: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            mode: AgentMode::Off,
            model: default_agent_model(),
            api_base: default_agent_api_base(),
            effort: default_agent_effort(),
            max_tokens: default_agent_max_tokens(),
            refusal_fallback: true,
            timeout: default_agent_timeout(),
            min_confidence: default_agent_min_confidence(),
            max_calls_per_hour: default_agent_max_calls(),
            max_actions_per_hour: default_agent_max_actions(),
            max_hold: default_agent_max_hold(),
            hold_cooldown: default_agent_hold_cooldown(),
            directive_ttl: default_agent_directive_ttl(),
            reevaluate_after: default_agent_reevaluate(),
            serve_check_trigger_rounds: default_agent_serve_rounds(),
            flap_flips: default_agent_flap_flips(),
            history: default_agent_history(),
            backends: Vec::new(),
            breaker_failures: default_breaker_failures(),
            breaker_cooldown: default_breaker_cooldown(),
            breaker_max_cooldown: default_breaker_max_cooldown(),
            api_key: None,
            auth_token: None,
        }
    }
}

/// One link of the agent's fallback chain. Unset fields inherit `[agent]`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AgentBackendConfig {
    pub name: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Per attempt; capped by what is left of `agent.timeout`.
    #[serde(default, deserialize_with = "deserialize_opt_duration")]
    pub timeout: Option<Duration>,
    /// Default: `agent.refusal_fallback`, except Haiku models (no
    /// server-side fallback; the API rejects the field).
    #[serde(default)]
    pub refusal_fallback: Option<bool>,
    /// Env var holding this backend's API key (default: the agent's key).
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Env var holding a bearer token instead of an API key.
    #[serde(default)]
    pub auth_token_env: Option<String>,
    #[serde(skip)]
    pub api_key: Option<String>,
    #[serde(skip)]
    pub auth_token: Option<String>,
}

/// A backend with every inherited field filled in.
#[derive(Debug, Clone)]
pub struct ResolvedBackend {
    pub name: String,
    pub model: String,
    pub api_base: String,
    pub effort: String,
    pub max_tokens: u32,
    pub timeout: Duration,
    pub refusal_fallback: bool,
    pub api_key: Option<String>,
    pub auth_token: Option<String>,
}

impl ResolvedBackend {
    pub fn has_credentials(&self) -> bool {
        self.api_key.is_some() || self.auth_token.is_some()
    }
}

fn is_haiku(model: &str) -> bool {
    model.starts_with("claude-haiku")
}

impl AgentConfig {
    /// True when at least one backend of the chain can authenticate.
    pub fn has_credentials(&self) -> bool {
        self.resolved_backends()
            .iter()
            .any(ResolvedBackend::has_credentials)
    }

    /// The fallback chain in order.
    pub fn resolved_backends(&self) -> Vec<ResolvedBackend> {
        if self.backends.is_empty() {
            return vec![ResolvedBackend {
                name: "primary".into(),
                model: self.model.clone(),
                api_base: self.api_base.clone(),
                effort: self.effort.clone(),
                max_tokens: self.max_tokens,
                timeout: self.timeout,
                refusal_fallback: self.refusal_fallback && !is_haiku(&self.model),
                api_key: self.api_key.clone(),
                auth_token: self.auth_token.clone(),
            }];
        }
        self.backends
            .iter()
            .map(|b| {
                let model = b.model.clone().unwrap_or_else(|| self.model.clone());
                let own_creds = b.api_key_env.is_some() || b.auth_token_env.is_some();
                ResolvedBackend {
                    name: b.name.clone(),
                    api_base: b.api_base.clone().unwrap_or_else(|| self.api_base.clone()),
                    effort: b.effort.clone().unwrap_or_else(|| self.effort.clone()),
                    max_tokens: b.max_tokens.unwrap_or(self.max_tokens),
                    timeout: b.timeout.unwrap_or(self.timeout).min(self.timeout),
                    refusal_fallback: b
                        .refusal_fallback
                        .unwrap_or_else(|| self.refusal_fallback && !is_haiku(&model)),
                    api_key: if own_creds {
                        b.api_key.clone()
                    } else {
                        self.api_key.clone()
                    },
                    auth_token: if own_creds {
                        b.auth_token.clone()
                    } else {
                        self.auth_token.clone()
                    },
                    model,
                }
            })
            .collect()
    }
}

/// `[ha]`: controller fallback chain. Every node runs the same config and
/// probes; the node with the lowest `priority` among those that are
/// reachable and healthy writes DNS, the rest stay passive (read-only
/// planning, metrics, heartbeats). A passive node takes over after
/// `takeover_after` consecutive rounds in which every more-preferred peer
/// is unreachable or reports itself unhealthy, and yields once one has
/// been healthy for `yield_after` rounds.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HaConfig {
    /// Groups the nodes of one chain in metrics (`cluster` label).
    pub cluster: String,
    /// This node's name (must not appear in `peers`).
    pub node: String,
    /// Lower is preferred. Must be unique across the chain.
    pub priority: u32,
    #[serde(default)]
    pub peers: Vec<HaPeerConfig>,
    #[serde(default = "default_ha_takeover")]
    pub takeover_after: u32,
    #[serde(default = "default_ha_yield")]
    pub yield_after: u32,
    #[serde(
        default = "default_ha_peer_timeout",
        deserialize_with = "deserialize_duration"
    )]
    pub peer_timeout: Duration,
    /// A node whose last good reconcile is older than this reports unhealthy.
    #[serde(
        default = "default_ha_stale_after",
        deserialize_with = "deserialize_duration"
    )]
    pub stale_after: Duration,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HaPeerConfig {
    pub name: String,
    /// Base URL of the peer's status listener, e.g. `http://10.0.0.2:9126`.
    pub url: String,
    pub priority: u32,
}

fn default_ha_takeover() -> u32 {
    3
}
fn default_ha_yield() -> u32 {
    3
}
fn default_ha_peer_timeout() -> Duration {
    Duration::from_secs(3)
}
fn default_ha_stale_after() -> Duration {
    Duration::from_secs(120)
}
fn default_breaker_failures() -> u32 {
    2
}
fn default_breaker_cooldown() -> Duration {
    Duration::from_secs(60)
}
fn default_breaker_max_cooldown() -> Duration {
    Duration::from_secs(600)
}

fn default_agent_model() -> String {
    "claude-opus-5-5".into()
}
fn default_agent_api_base() -> String {
    "https://api.anthropic.com".into()
}
fn default_agent_effort() -> String {
    "medium".into()
}
fn default_agent_max_tokens() -> u32 {
    16_000
}
fn default_agent_timeout() -> Duration {
    Duration::from_secs(25)
}
fn default_agent_min_confidence() -> f64 {
    0.7
}
fn default_agent_max_calls() -> u32 {
    60
}
fn default_agent_max_actions() -> u32 {
    6
}
fn default_agent_max_hold() -> Duration {
    Duration::from_secs(180)
}
fn default_agent_hold_cooldown() -> Duration {
    Duration::from_secs(1800)
}
fn default_agent_directive_ttl() -> Duration {
    Duration::from_secs(900)
}
fn default_agent_reevaluate() -> Duration {
    Duration::from_secs(600)
}
fn default_agent_serve_rounds() -> u32 {
    3
}
fn default_agent_flap_flips() -> u32 {
    4
}
fn default_agent_history() -> usize {
    200
}

fn default_listen() -> String {
    "127.0.0.1:9119".into()
}
fn default_interval() -> Duration {
    Duration::from_secs(10)
}
fn default_probe_timeout() -> Duration {
    Duration::from_secs(3)
}
fn default_consecutive_fail() -> u32 {
    3
}
fn default_consecutive_ok() -> u32 {
    3
}
fn default_ttl() -> u32 {
    30
}
fn default_require() -> RequireMode {
    RequireMode::All
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RequireMode {
    All,
    Any,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    #[serde(rename = "type")]
    pub kind: ProviderKind,
    /// NebulaDNS admin API base, e.g. `http://127.0.0.1:8080`.
    #[serde(default)]
    pub api_base: Option<String>,
    /// Bearer for NebulaDNS record API (`NEBULA_API_TOKEN` env overrides).
    #[serde(default)]
    pub api_token: Option<String>,
    /// Zone origin without trailing dot, e.g. `fictionally.org`.
    pub zone_name: String,
    /// Cloudflare zone id (optional; resolved from `zone_name` when absent).
    #[serde(default)]
    pub zone_id: Option<String>,
    /// Cloudflare API token (`CF_API_TOKEN` env overrides).
    #[serde(default)]
    pub cf_api_token: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Nebuladns,
    Cloudflare,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PopConfig {
    #[serde(default)]
    pub display_name: Option<String>,
    pub public_ipv4: Ipv4Addr,
    pub health_urls: Vec<String>,
    /// Only for raw-IP probes with a Host header / broken certs. Document the risk.
    #[serde(default)]
    pub insecure_skip_verify: bool,
    #[serde(default)]
    pub host_header: Option<String>,
    /// Real-hostname URLs probed **at this POP's `public_ipv4`** (DNS for the
    /// URL host is pinned to the POP; TLS SNI and Host stay the real name).
    /// Answers "can this POP actually serve that site?" — e.g. the standby
    /// returning 502 for one vhost while its `/healthz` is fine. Exported as
    /// `nebula_dns_failover_serve_check_*`. Never drives the deterministic
    /// policy; the `[agent]` reviewer reads them as evidence.
    #[serde(default)]
    pub serve_checks: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostnameConfig {
    pub name: String,
    /// Override `provider.zone_name` when this hostname lives in another zone
    /// (e.g. apex of a second delegated child).
    #[serde(default)]
    pub zone_name: Option<String>,
    #[serde(default = "default_mode")]
    pub mode: FailoverMode,
    pub primary: String,
    pub secondary: String,
    /// Active-passive only: further POPs, in order, used when primary and
    /// secondary are both down. The first one that is up is served. Empty
    /// keeps the old behaviour (both down = hold the last good answer).
    #[serde(default)]
    pub fallbacks: Vec<String>,
    #[serde(default = "default_record_type")]
    pub record_type: RecordType,
    /// CNAME targets keyed by POP id when `record_type = cname`.
    #[serde(default)]
    pub cname_targets: BTreeMap<String, String>,
    /// Cloudflare orange-cloud. Prefer false for edge IP failover.
    #[serde(default)]
    pub proxied: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_mode() -> FailoverMode {
    FailoverMode::ActivePassive
}
fn default_record_type() -> RecordType {
    RecordType::A
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FailoverMode {
    ActivePassive,
    ActiveActive,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum RecordType {
    A,
    Cname,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path)?;
        let mut cfg: Self = toml::from_str(&text)?;
        cfg.apply_env_overrides();
        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_env_overrides(&mut self) {
        if let Ok(t) = std::env::var("FAILOVER_API_TOKEN") {
            if !t.is_empty() {
                self.api_token = Some(t);
            }
        }
        if let Ok(t) = std::env::var("NEBULA_API_TOKEN") {
            if !t.is_empty() {
                self.provider.api_token = Some(t);
            }
        }
        if let Ok(t) = std::env::var("CF_API_TOKEN") {
            if !t.is_empty() {
                self.provider.cf_api_token = Some(t);
            }
        }
        if let Ok(t) = std::env::var("ANTHROPIC_API_KEY") {
            if !t.is_empty() {
                self.agent.api_key = Some(t);
            }
        }
        if let Ok(t) = std::env::var("ANTHROPIC_AUTH_TOKEN") {
            if !t.is_empty() {
                self.agent.auth_token = Some(t);
            }
        }
        for b in &mut self.agent.backends {
            let read = |var: &Option<String>| {
                var.as_deref()
                    .and_then(|v| std::env::var(v).ok())
                    .filter(|t| !t.is_empty())
            };
            b.api_key = read(&b.api_key_env);
            b.auth_token = read(&b.auth_token_env);
        }
        if let Ok(m) = std::env::var("FAILOVER_AGENT_MODE") {
            if let Some(mode) = AgentMode::parse(m.trim()) {
                self.agent.mode = mode;
            }
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.pops.is_empty() {
            return Err(ConfigError::Validation("pops must not be empty".into()));
        }
        if self.consecutive_fail == 0 || self.consecutive_ok == 0 {
            return Err(ConfigError::Validation(
                "consecutive_fail and consecutive_ok must be >= 1".into(),
            ));
        }
        if self.ttl == 0 {
            return Err(ConfigError::Validation("ttl must be >= 1".into()));
        }
        match self.provider.kind {
            ProviderKind::Nebuladns => {
                if self
                    .provider
                    .api_base
                    .as_ref()
                    .map_or(true, String::is_empty)
                {
                    return Err(ConfigError::Validation(
                        "provider.api_base required for nebuladns provider".into(),
                    ));
                }
            }
            ProviderKind::Cloudflare => {
                if self
                    .provider
                    .cf_api_token
                    .as_ref()
                    .map_or(true, String::is_empty)
                {
                    return Err(ConfigError::Validation(
                        "CF_API_TOKEN or provider.cf_api_token required for cloudflare".into(),
                    ));
                }
            }
        }
        self.validate_agent()?;
        self.validate_ha()?;
        for (id, pop) in &self.pops {
            for url in &pop.serve_checks {
                let parsed = reqwest::Url::parse(url).map_err(|e| {
                    ConfigError::Validation(format!("pops.{id}.serve_checks: {url:?}: {e}"))
                })?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    return Err(ConfigError::Validation(format!(
                        "pops.{id}.serve_checks: {url:?} must be an http(s) URL with a host"
                    )));
                }
            }
        }
        for h in &self.hostnames {
            if !h.enabled {
                continue;
            }
            if !self.pops.contains_key(&h.primary) {
                return Err(ConfigError::Validation(format!(
                    "hostname {} primary pop '{}' not in pops",
                    h.name, h.primary
                )));
            }
            if !self.pops.contains_key(&h.secondary) {
                return Err(ConfigError::Validation(format!(
                    "hostname {} secondary pop '{}' not in pops",
                    h.name, h.secondary
                )));
            }
            Self::validate_fallbacks(h, &self.pops)?;
            if h.record_type == RecordType::Cname {
                for pop in [&h.primary, &h.secondary]
                    .into_iter()
                    .chain(h.fallbacks.iter())
                {
                    if !h.cname_targets.contains_key(pop) {
                        return Err(ConfigError::Validation(format!(
                            "hostname {} missing cname_targets.{pop}",
                            h.name
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_fallbacks<V>(
        h: &HostnameConfig,
        pops: &BTreeMap<String, V>,
    ) -> Result<(), ConfigError> {
        if !h.fallbacks.is_empty() && h.mode != FailoverMode::ActivePassive {
            return Err(ConfigError::Validation(format!(
                "hostname {} fallbacks need mode active-passive",
                h.name
            )));
        }
        for (i, fb) in h.fallbacks.iter().enumerate() {
            if !pops.contains_key(fb) {
                return Err(ConfigError::Validation(format!(
                    "hostname {} fallback pop '{fb}' not in pops",
                    h.name
                )));
            }
            if *fb == h.primary || *fb == h.secondary || h.fallbacks[..i].contains(fb) {
                return Err(ConfigError::Validation(format!(
                    "hostname {} fallback pop '{fb}' is listed twice",
                    h.name
                )));
            }
        }
        Ok(())
    }

    fn validate_agent(&self) -> Result<(), ConfigError> {
        let a = &self.agent;
        let bad = |m: &str| Err(ConfigError::Validation(format!("agent.{m}")));
        if !(0.0..=1.0).contains(&a.min_confidence) {
            return bad("min_confidence must be within 0.0..=1.0");
        }
        if !is_effort(&a.effort) {
            return bad("effort must be low|medium|high|xhigh|max");
        }
        if a.model.trim().is_empty() {
            return bad("model must not be empty");
        }
        if a.max_tokens == 0 || a.history == 0 {
            return bad("max_tokens and history must be >= 1");
        }
        if a.timeout.is_zero() {
            return bad("timeout must be > 0");
        }
        if a.breaker_failures == 0 || a.breaker_cooldown.is_zero() {
            return bad("breaker_failures and breaker_cooldown must be > 0");
        }
        if a.breaker_max_cooldown < a.breaker_cooldown {
            return bad("breaker_max_cooldown must be >= breaker_cooldown");
        }
        let mut names = std::collections::BTreeSet::new();
        for b in &a.backends {
            if b.name.trim().is_empty() || !names.insert(b.name.as_str()) {
                return bad("backends[].name must be non-empty and unique");
            }
        }
        for b in a.resolved_backends() {
            let n = &b.name;
            if b.model.trim().is_empty() {
                return bad(&format!("backends.{n}.model must not be empty"));
            }
            if !is_effort(&b.effort) {
                return bad(&format!(
                    "backends.{n}.effort must be low|medium|high|xhigh|max"
                ));
            }
            if b.max_tokens == 0 || b.timeout.is_zero() {
                return bad(&format!("backends.{n}.max_tokens and timeout must be > 0"));
            }
            if b.refusal_fallback && is_haiku(&b.model) {
                return bad(&format!(
                    "backends.{n}.refusal_fallback: Haiku models have no server-side fallback"
                ));
            }
            if !is_http_url(&b.api_base) {
                return bad(&format!("backends.{n}.api_base must be an http(s) URL"));
            }
        }
        Ok(())
    }

    fn validate_ha(&self) -> Result<(), ConfigError> {
        let Some(ha) = &self.ha else { return Ok(()) };
        let bad = |m: &str| Err(ConfigError::Validation(format!("ha.{m}")));
        if ha.cluster.trim().is_empty() || ha.node.trim().is_empty() {
            return bad("cluster and node must not be empty");
        }
        if ha.takeover_after == 0 || ha.yield_after == 0 {
            return bad("takeover_after and yield_after must be >= 1");
        }
        if ha.peer_timeout.is_zero() || ha.stale_after.is_zero() {
            return bad("peer_timeout and stale_after must be > 0");
        }
        let mut names = std::collections::BTreeSet::from([ha.node.as_str()]);
        let mut prios = std::collections::BTreeSet::from([ha.priority]);
        for p in &ha.peers {
            if !names.insert(p.name.as_str()) {
                return bad("peer names must be unique and differ from node");
            }
            if !prios.insert(p.priority) {
                return bad("priorities must be unique across node and peers");
            }
            if !is_http_url(&p.url) {
                return bad(&format!("peers.{}.url must be an http(s) URL", p.name));
            }
        }
        Ok(())
    }

    pub fn marker_comment(hostname: &str, primary: &str) -> String {
        format!("nebula-dns-failover | hostname={hostname} | policy={primary}-primary | v=1")
    }
}

fn is_effort(e: &str) -> bool {
    matches!(e, "low" | "medium" | "high" | "xhigh" | "max")
}

fn is_http_url(s: &str) -> bool {
    reqwest::Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

fn deserialize_duration<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = TomlDuration::deserialize(deserializer)?;
    Ok(v.0)
}

fn deserialize_opt_duration<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<TomlDuration>::deserialize(deserializer)?;
    Ok(opt.map(|d| d.0))
}

#[derive(Debug, Clone)]
struct TomlDuration(Duration);

impl<'de> Deserialize<'de> for TomlDuration {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{self, Visitor};
        struct V;
        impl Visitor<'_> for V {
            type Value = TomlDuration;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a duration string like \"10s\" or an integer number of seconds")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(TomlDuration(Duration::from_secs(v)))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                let n = u64::try_from(v).map_err(|_| E::custom("duration must be non-negative"))?;
                Ok(TomlDuration(Duration::from_secs(n)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                parse_duration(v).map(TomlDuration).map_err(E::custom)
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    if let Ok(secs) = s.parse::<u64>() {
        return Ok(Duration::from_secs(secs));
    }
    if let Some(num) = s.strip_suffix("ms") {
        let n: u64 = num.parse().map_err(|_| format!("invalid duration {s:?}"))?;
        return Ok(Duration::from_millis(n));
    }
    let (num, unit) = s.split_at(s.len() - 1);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("invalid duration number in {s:?}"))?;
    match unit {
        "s" => Ok(Duration::from_secs(n)),
        "m" => Ok(Duration::from_secs(n * 60)),
        "h" => Ok(Duration::from_secs(n * 3600)),
        _ => Err(format!("unknown duration unit in {s:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_config() {
        let toml = r#"
listen = "127.0.0.1:9119"
dry_run = true
interval = "10s"
probe_timeout = "3s"
consecutive_fail = 3
consecutive_ok = 3
ttl = 30

[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:8080"
zone_name = "fictionally.org"

[pops.lon1]
display_name = "London lon1"
public_ipv4 = "195.20.255.201"
health_urls = ["https://lon1.pop0.uk/healthz"]

[pops.lon2]
display_name = "London lon2"
public_ipv4 = "85.190.106.189"
health_urls = ["https://lon2.pop0.uk/healthz"]

[[hostnames]]
name = "abtesting.fictionally.org"
mode = "active-passive"
primary = "lon1"
secondary = "lon2"
record_type = "A"
enabled = true
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.interval, Duration::from_secs(10));
        assert!(cfg.dry_run);
        assert_eq!(cfg.pops.len(), 2);
    }

    #[test]
    fn serve_checks_parse_and_validate() {
        let base = r#"
hostnames = []
[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:8080"
zone_name = "example.com"
[pops.lon1]
public_ipv4 = "195.20.255.201"
health_urls = ["https://lon1.example/healthz"]
"#;
        let ok = format!("{base}serve_checks = [\"https://www.example.com/\"]\n");
        let cfg: Config = toml::from_str(&ok).unwrap();
        cfg.validate().unwrap();
        assert_eq!(
            cfg.pops["lon1"].serve_checks,
            vec!["https://www.example.com/"]
        );

        let bad = format!("{base}serve_checks = [\"not a url\"]\n");
        let cfg: Config = toml::from_str(&bad).unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn agent_section_defaults_and_validation() {
        let base = r#"
hostnames = []
[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:8080"
zone_name = "example.com"
[pops.lon1]
public_ipv4 = "195.20.255.201"
health_urls = ["https://lon1.example/healthz"]
"#;
        let cfg: Config = toml::from_str(base).unwrap();
        assert_eq!(cfg.agent.mode, AgentMode::Off);
        assert_eq!(cfg.agent.model, "claude-opus-5-5");

        let on =
            format!("{base}[agent]\nmode = \"shadow\"\neffort = \"high\"\nmax_hold = \"2m\"\n");
        let cfg: Config = toml::from_str(&on).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.agent.mode, AgentMode::Shadow);
        assert_eq!(cfg.agent.max_hold, Duration::from_secs(120));
        assert!(AgentMode::Act > AgentMode::Shadow);

        for bad in [
            "min_confidence = 1.5",
            "effort = \"turbo\"",
            "api_base = \"ftp://x\"",
        ] {
            let cfg: Config = toml::from_str(&format!("{base}[agent]\n{bad}\n")).unwrap();
            assert!(cfg.validate().is_err(), "{bad} should be rejected");
        }
        // A key in the file is not accepted: credentials come from the env.
        assert!(toml::from_str::<Config>(&format!("{base}[agent]\napi_key = \"x\"\n")).is_err());
    }

    #[test]
    fn backend_chain_inherits_and_validates() {
        let base = r#"
hostnames = []
[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:8080"
zone_name = "example.com"
[pops.lon1]
public_ipv4 = "195.20.255.201"
health_urls = ["https://lon1.example/healthz"]
[agent]
mode = "act"
timeout = "20s"
"#;
        let chain = format!(
            "{base}[[agent.backends]]\nname = \"opus\"\n\
             [[agent.backends]]\nname = \"sonnet\"\nmodel = \"claude-sonnet-5-5\"\ntimeout = \"1m\"\n\
             [[agent.backends]]\nname = \"haiku\"\nmodel = \"claude-haiku-5-5\"\neffort = \"low\"\n\
             api_key_env = \"HAIKU_KEY_FOR_TEST_UNSET\"\n"
        );
        let mut cfg: Config = toml::from_str(&chain).unwrap();
        cfg.agent.api_key = Some("k".into());
        cfg.validate().unwrap();
        let r = cfg.agent.resolved_backends();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].model, "claude-opus-5-5");
        assert!(r[0].refusal_fallback && r[0].has_credentials());
        // Per-backend timeout is capped by the chain deadline.
        assert_eq!(r[1].timeout, Duration::from_secs(20));
        // Haiku: no server-side fallback; own key env (unset) => no creds.
        assert!(!r[2].refusal_fallback);
        assert!(!r[2].has_credentials());
        assert!(cfg.agent.has_credentials());

        let dup =
            format!("{base}[[agent.backends]]\nname = \"a\"\n[[agent.backends]]\nname = \"a\"\n");
        assert!(toml::from_str::<Config>(&dup).unwrap().validate().is_err());
        let haiku_fb = format!(
            "{base}[[agent.backends]]\nname = \"h\"\nmodel = \"claude-haiku-5-5\"\nrefusal_fallback = true\n"
        );
        assert!(toml::from_str::<Config>(&haiku_fb)
            .unwrap()
            .validate()
            .is_err());
    }

    #[test]
    fn ha_section_validates() {
        let base = r#"
hostnames = []
[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:8080"
zone_name = "example.com"
[pops.lon1]
public_ipv4 = "195.20.255.201"
health_urls = ["https://lon1.example/healthz"]
[ha]
cluster = "pop0-uk"
node = "ns2"
priority = 1
"#;
        let ok = format!("{base}[[ha.peers]]\nname = \"ns1\"\nurl = \"http://72.62.211.28:9126\"\npriority = 0\n");
        let cfg: Config = toml::from_str(&ok).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.ha.as_ref().unwrap().takeover_after, 3);

        let same_prio =
            format!("{base}[[ha.peers]]\nname = \"ns1\"\nurl = \"http://a:1\"\npriority = 1\n");
        assert!(toml::from_str::<Config>(&same_prio)
            .unwrap()
            .validate()
            .is_err());
        let self_peer =
            format!("{base}[[ha.peers]]\nname = \"ns2\"\nurl = \"http://a:1\"\npriority = 0\n");
        assert!(toml::from_str::<Config>(&self_peer)
            .unwrap()
            .validate()
            .is_err());
    }

    #[test]
    fn rejects_unknown_primary() {
        let toml = r#"
[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:8080"
zone_name = "example.com"
[pops.lon1]
public_ipv4 = "195.20.255.201"
health_urls = ["https://lon1.example/healthz"]
[[hostnames]]
name = "app.example.com"
primary = "missing"
secondary = "lon1"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.validate().is_err());
    }

    const FALLBACK_BASE: &str = r#"
[provider]
type = "nebuladns"
api_base = "http://127.0.0.1:8080"
zone_name = "pop0.uk"
[pops.lon1]
public_ipv4 = "195.20.255.201"
health_urls = ["https://lon1.pop0.uk/healthz"]
[pops.lon2]
public_ipv4 = "85.190.106.189"
health_urls = ["https://lon2.pop0.uk/healthz"]
[pops.bru1]
public_ipv4 = "207.175.19.167"
health_urls = ["https://bru1.pop0.uk/healthz"]
[[hostnames]]
name = "edge.pop0.uk"
primary = "lon1"
secondary = "lon2"
record_type = "CNAME"
"#;

    fn fallback_cfg(extra: &str) -> Result<(), ConfigError> {
        let cfg: Config = toml::from_str(&format!("{FALLBACK_BASE}{extra}")).unwrap();
        cfg.validate()
    }

    #[test]
    fn fallbacks_default_empty_and_parse() {
        let cfg: Config = toml::from_str(FALLBACK_BASE).unwrap();
        assert!(cfg.hostnames[0].fallbacks.is_empty());
        fallback_cfg(
            r#"fallbacks = ["bru1"]
cname_targets = { lon1 = "lon1.pop0.uk.", lon2 = "lon2.pop0.uk.", bru1 = "bru1.pop0.uk." }"#,
        )
        .unwrap();
    }

    #[test]
    fn fallbacks_validated() {
        let targets = r#"cname_targets = { lon1 = "lon1.pop0.uk.", lon2 = "lon2.pop0.uk.", bru1 = "bru1.pop0.uk." }"#;
        // Unknown POP.
        assert!(fallback_cfg(&format!("fallbacks = [\"ams1\"]\n{targets}")).is_err());
        // Repeats primary / secondary / itself.
        assert!(fallback_cfg(&format!("fallbacks = [\"lon2\"]\n{targets}")).is_err());
        assert!(fallback_cfg(&format!("fallbacks = [\"bru1\", \"bru1\"]\n{targets}")).is_err());
        // CNAME target missing for the fallback.
        assert!(fallback_cfg(
            r#"fallbacks = ["bru1"]
cname_targets = { lon1 = "lon1.pop0.uk.", lon2 = "lon2.pop0.uk." }"#
        )
        .is_err());
        // Active-active cannot use fallbacks.
        assert!(fallback_cfg(&format!(
            "mode = \"active-active\"\nfallbacks = [\"bru1\"]\n{targets}"
        ))
        .is_err());
    }
}
