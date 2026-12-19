//! Fallback chain of Claude backends with per-backend circuit breakers.
//!
//! One review walks the chain in order inside a single deadline
//! (`agent.timeout`). A backend whose breaker is open is skipped without a
//! request; a failure moves on to the next backend; the first answer wins.
//! When every backend fails, is skipped, or the deadline runs out, the
//! caller keeps the deterministic plan. The chain never makes DNS worse than
//! running without an agent: it can only add latency, bounded by the
//! deadline.

use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;

use super::llm::{ClaudeClient, LlmError, LlmOutput};
use super::metrics::AgentMetrics;
use crate::config::{AgentConfig, ResolvedBackend};

/// Below this much remaining budget an attempt is not started.
const MIN_ATTEMPT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    Closed,
    HalfOpen,
    Open,
}

impl BreakerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::HalfOpen => "half_open",
            Self::Open => "open",
        }
    }

    pub fn gauge(self) -> i64 {
        match self {
            Self::Closed => 0,
            Self::HalfOpen => 1,
            Self::Open => 2,
        }
    }
}

/// Classic three-state breaker. Time is passed in so tests are exact.
#[derive(Debug, Clone)]
pub struct Breaker {
    threshold: u32,
    base: Duration,
    max: Duration,
    failures: u32,
    cooldown: Duration,
    open_until: Option<Instant>,
    half_open: bool,
}

impl Breaker {
    pub fn new(threshold: u32, base: Duration, max: Duration) -> Self {
        Self {
            threshold: threshold.max(1),
            base,
            max: max.max(base),
            failures: 0,
            cooldown: base,
            open_until: None,
            half_open: false,
        }
    }

    pub fn state(&self, now: Instant) -> BreakerState {
        match self.open_until {
            Some(t) if now < t => BreakerState::Open,
            Some(_) => BreakerState::HalfOpen,
            None if self.half_open => BreakerState::HalfOpen,
            None => BreakerState::Closed,
        }
    }

    /// May a request go out now? An expired open period becomes one
    /// half-open trial.
    pub fn allow(&mut self, now: Instant) -> bool {
        match self.state(now) {
            BreakerState::Closed => true,
            BreakerState::Open => false,
            BreakerState::HalfOpen => {
                self.open_until = None;
                self.half_open = true;
                true
            }
        }
    }

    pub fn on_success(&mut self) {
        self.failures = 0;
        self.cooldown = self.base;
        self.open_until = None;
        self.half_open = false;
    }

    /// Returns true when this failure opened the breaker.
    pub fn on_failure(&mut self, now: Instant) -> bool {
        if self.half_open {
            // Failed trial: open again for twice as long.
            self.half_open = false;
            self.cooldown = (self.cooldown * 2).min(self.max);
            self.open_until = Some(now + self.cooldown);
            return true;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= self.threshold {
            self.failures = 0;
            self.open_until = Some(now + self.cooldown);
            return true;
        }
        false
    }

    pub fn open_for(&self, now: Instant) -> Option<Duration> {
        self.open_until
            .filter(|t| *t > now)
            .map(|t| t.duration_since(now))
    }
}

#[derive(Debug)]
struct Link {
    name: String,
    model: String,
    host: String,
    client: Option<ClaudeClient>,
    breaker: Mutex<Breaker>,
    last_error: Mutex<Option<String>>,
    last_ok_unix_ms: Mutex<Option<u64>>,
}

/// One attempt (or skip) on one backend, for the decision record.
#[derive(Debug, Clone, Serialize)]
pub struct Attempt {
    pub backend: String,
    pub model: String,
    /// `ok`, an [`LlmError::label`], `breaker_open`, `no_credentials` or
    /// `no_budget`.
    pub result: &'static str,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendStatus {
    pub name: String,
    pub model: String,
    pub api_host: String,
    pub credentials: bool,
    pub breaker: &'static str,
    pub open_for_s: Option<u64>,
    pub last_error: Option<String>,
    pub last_ok_unix_ms: Option<u64>,
}

#[derive(Debug)]
pub struct ChainResult {
    pub output: Result<(LlmOutput, String, String), LlmError>,
    pub attempts: Vec<Attempt>,
}

#[derive(Debug)]
pub struct Chain {
    links: Vec<Link>,
    deadline: Duration,
}

impl Chain {
    pub fn new(cfg: &AgentConfig, metrics: &AgentMetrics) -> Result<Self, reqwest::Error> {
        let links = cfg
            .resolved_backends()
            .into_iter()
            .map(|b: ResolvedBackend| {
                let client = if b.has_credentials() {
                    Some(ClaudeClient::new(&b)?)
                } else {
                    None
                };
                let host = reqwest::Url::parse(&b.api_base)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_default();
                metrics.breaker_state(&b.name, BreakerState::Closed);
                Ok(Link {
                    breaker: Mutex::new(Breaker::new(
                        cfg.breaker_failures,
                        cfg.breaker_cooldown,
                        cfg.breaker_max_cooldown,
                    )),
                    name: b.name,
                    model: b.model,
                    host,
                    client,
                    last_error: Mutex::new(None),
                    last_ok_unix_ms: Mutex::new(None),
                })
            })
            .collect::<Result<Vec<_>, reqwest::Error>>()?;
        Ok(Self {
            links,
            deadline: cfg.timeout,
        })
    }

    pub fn primary_model(&self) -> &str {
        self.links.first().map_or("", |l| l.model.as_str())
    }

    pub fn len(&self) -> usize {
        self.links.len()
    }

    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// True when no backend could take a request right now.
    pub fn all_open(&self, now: Instant) -> bool {
        self.links
            .iter()
            .all(|l| l.client.is_none() || l.breaker.lock().state(now) == BreakerState::Open)
    }

    /// Walk the chain once. Returns the first answer, or the last error.
    #[allow(clippy::too_many_lines)]
    pub async fn decide(&self, snapshot: &str, metrics: &AgentMetrics) -> ChainResult {
        let started = Instant::now();
        let mut attempts = Vec::with_capacity(self.links.len());
        let mut last_err: Option<LlmError> = None;
        let mut prev_failed: Option<&str> = None;

        for link in &self.links {
            let skip = |result: &'static str, attempts: &mut Vec<Attempt>| {
                metrics.backend_request(&link.name, result);
                attempts.push(Attempt {
                    backend: link.name.clone(),
                    model: link.model.clone(),
                    result,
                    duration_ms: 0,
                    error: None,
                });
            };
            let Some(client) = &link.client else {
                skip("no_credentials", &mut attempts);
                continue;
            };
            let now = Instant::now();
            let remaining = self.deadline.saturating_sub(now.duration_since(started));
            if remaining < MIN_ATTEMPT {
                skip("no_budget", &mut attempts);
                continue;
            }
            let allowed = {
                let mut b = link.breaker.lock();
                let ok = b.allow(now);
                metrics.breaker_state(&link.name, b.state(now));
                ok
            };
            if !allowed {
                skip("breaker_open", &mut attempts);
                continue;
            }
            if let Some(from) = prev_failed {
                metrics.chain_failover(from, &link.name);
            }

            let t = Instant::now();
            let res = client.decide(snapshot, remaining).await;
            let elapsed = t.elapsed();
            metrics.backend_latency(&link.name, elapsed.as_secs_f64());
            let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);

            match res {
                Ok(out) => {
                    {
                        let mut b = link.breaker.lock();
                        b.on_success();
                        metrics.breaker_state(&link.name, b.state(Instant::now()));
                    }
                    *link.last_ok_unix_ms.lock() = Some(crate::audit::unix_ms());
                    metrics.backend_request(&link.name, "ok");
                    attempts.push(Attempt {
                        backend: link.name.clone(),
                        model: link.model.clone(),
                        result: "ok",
                        duration_ms,
                        error: None,
                    });
                    return ChainResult {
                        output: Ok((out, link.name.clone(), link.model.clone())),
                        attempts,
                    };
                }
                Err(err) => {
                    let label = err.label();
                    metrics.backend_request(&link.name, label);
                    if err.is_availability() {
                        let now = Instant::now();
                        let mut b = link.breaker.lock();
                        if b.on_failure(now) {
                            tracing::warn!(
                                backend = %link.name,
                                open_for_s = b.open_for(now).map_or(0, |d| d.as_secs()),
                                "agent backend circuit breaker opened"
                            );
                        }
                        metrics.breaker_state(&link.name, b.state(now));
                    }
                    tracing::warn!(backend = %link.name, error = %err, "agent backend failed; trying next in chain");
                    *link.last_error.lock() = Some(err.to_string());
                    attempts.push(Attempt {
                        backend: link.name.clone(),
                        model: link.model.clone(),
                        result: label,
                        duration_ms,
                        error: Some(err.to_string()),
                    });
                    prev_failed = Some(link.name.as_str());
                    last_err = Some(err);
                }
            }
        }

        metrics.chain_exhausted();
        let err = last_err.unwrap_or_else(|| {
            LlmError::Unavailable(
                attempts
                    .iter()
                    .map(|a| format!("{}={}", a.backend, a.result))
                    .collect::<Vec<_>>()
                    .join(","),
            )
        });
        ChainResult {
            output: Err(err),
            attempts,
        }
    }

    pub fn status(&self) -> Vec<BackendStatus> {
        let now = Instant::now();
        self.links
            .iter()
            .map(|l| {
                let b = l.breaker.lock();
                BackendStatus {
                    name: l.name.clone(),
                    model: l.model.clone(),
                    api_host: l.host.clone(),
                    credentials: l.client.is_some(),
                    breaker: b.state(now).as_str(),
                    open_for_s: b.open_for(now).map(|d| d.as_secs()),
                    last_error: l.last_error.lock().clone(),
                    last_ok_unix_ms: *l.last_ok_unix_ms.lock(),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaker_opens_after_threshold_and_half_opens() {
        let t0 = Instant::now();
        let mut b = Breaker::new(2, Duration::from_secs(60), Duration::from_secs(600));
        assert!(b.allow(t0));
        assert!(!b.on_failure(t0));
        assert_eq!(b.state(t0), BreakerState::Closed);
        assert!(b.on_failure(t0));
        assert_eq!(b.state(t0), BreakerState::Open);
        assert!(!b.allow(t0 + Duration::from_secs(59)));

        // Cooldown over: exactly one trial.
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(b.state(t1), BreakerState::HalfOpen);
        assert!(b.allow(t1));
        // Failed trial doubles the cooldown.
        assert!(b.on_failure(t1));
        assert_eq!(b.open_for(t1), Some(Duration::from_secs(120)));

        let t2 = t1 + Duration::from_secs(120);
        assert!(b.allow(t2));
        b.on_success();
        assert_eq!(b.state(t2), BreakerState::Closed);
        // Reset: back to the base cooldown on the next opening.
        b.on_failure(t2);
        b.on_failure(t2);
        assert_eq!(b.open_for(t2), Some(Duration::from_secs(60)));
    }

    #[test]
    fn breaker_cooldown_is_capped() {
        let t = Instant::now();
        let mut b = Breaker::new(1, Duration::from_secs(60), Duration::from_secs(100));
        b.on_failure(t);
        let mut now = t;
        for _ in 0..5 {
            now += Duration::from_secs(1000);
            assert!(b.allow(now));
            b.on_failure(now);
        }
        assert_eq!(b.open_for(now), Some(Duration::from_secs(100)));
    }
}
