//! Minimal Claude Messages API client (raw HTTP: there is no official Rust SDK).
//!
//! One non-streaming request per invocation with structured JSON output
//! (`output_config.format`), adaptive thinking (the model default; not sent),
//! an explicit `effort`, and the server-side refusal fallback when enabled.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::prompt::{output_schema, SYSTEM_PROMPT, USER_PREAMBLE};
use super::Action;
use crate::config::ResolvedBackend;

pub const ANTHROPIC_VERSION: &str = "2026-10-21";
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

#[derive(Debug, Error)]
pub enum LlmError {
    #[error("timeout after {0:?}")]
    Timeout(Duration),
    #[error("transport: {0}")]
    Transport(String),
    #[error("http {status}: {body}")]
    Status { status: u16, body: String },
    #[error("refusal ({0})")]
    Refusal(String),
    #[error("truncated: stop_reason={0}")]
    Truncated(String),
    #[error("invalid response: {0}")]
    Invalid(String),
    /// No backend of the chain could be tried (all open, no credentials or
    /// no budget left).
    #[error("no backend available ({0})")]
    Unavailable(String),
}

impl LlmError {
    /// Whether this failure says the backend is unavailable (counts toward its
    /// circuit breaker). A refusal is about the content, not availability.
    pub fn is_availability(&self) -> bool {
        !matches!(self, Self::Refusal(_))
    }

    /// Short label for `agent_invocations_total{result}`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Timeout(_) => "timeout",
            Self::Transport(_) => "transport_error",
            Self::Status { status, .. } if *status == 429 => "rate_limited",
            Self::Status { status, .. } if *status >= 500 => "api_error",
            Self::Status { .. } => "request_error",
            Self::Refusal(_) => "refusal",
            Self::Truncated(_) => "truncated",
            Self::Invalid(_) => "invalid",
            Self::Unavailable(_) => "chain_unavailable",
        }
    }
}

/// What the model returned, parsed from the JSON text block.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentResponse {
    pub summary: String,
    pub decisions: Vec<RawDecision>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawDecision {
    pub hostname: String,
    pub action: Action,
    #[serde(default)]
    pub hold_seconds: i64,
    pub confidence: f64,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub risks: Vec<String>,
}

/// Field names are the API's.
#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct LlmOutput {
    pub response: AgentResponse,
    pub usage: Usage,
    /// Model that actually served the turn (differs on a refusal fallback).
    pub served_model: String,
}

#[derive(Debug, Deserialize)]
struct WireResponse {
    #[serde(default)]
    model: String,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    stop_details: Option<serde_json::Value>,
    #[serde(default)]
    content: Vec<serde_json::Value>,
    #[serde(default)]
    usage: Usage,
}

pub struct ClaudeClient {
    http: reqwest::Client,
    url: String,
    model: String,
    effort: String,
    max_tokens: u32,
    refusal_fallback: bool,
    timeout: Duration,
    api_key: Option<String>,
    auth_token: Option<String>,
}

impl std::fmt::Debug for ClaudeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeClient")
            .field("url", &self.url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl ClaudeClient {
    pub fn new(cfg: &ResolvedBackend) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            // Hard ceiling; the caller also races `timeout`.
            .timeout(cfg.timeout + Duration::from_secs(1))
            .user_agent(concat!("nebula-dns-failover/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            http,
            url: format!("{}/v1/messages", cfg.api_base.trim_end_matches('/')),
            model: cfg.model.clone(),
            effort: cfg.effort.clone(),
            max_tokens: cfg.max_tokens,
            refusal_fallback: cfg.refusal_fallback,
            timeout: cfg.timeout,
            api_key: cfg.api_key.clone(),
            auth_token: cfg.auth_token.clone(),
        })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Request body for one review. Public for tests and audit.
    pub fn request_body(&self, snapshot_json: &str) -> serde_json::Value {
        let mut body = serde_json::json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": [{
                "type": "text",
                "text": SYSTEM_PROMPT,
                "cache_control": {"type": "ephemeral"}
            }],
            "messages": [{
                "role": "user",
                "content": format!("{USER_PREAMBLE}{snapshot_json}")
            }],
            "output_config": {
                "effort": self.effort,
                "format": {"type": "json_schema", "schema": output_schema()}
            }
        });
        if self.refusal_fallback {
            body["fallbacks"] = serde_json::json!("default");
        }
        body
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// One attempt, bounded by `min(own timeout, budget)`.
    pub async fn decide(
        &self,
        snapshot_json: &str,
        budget: Duration,
    ) -> Result<LlmOutput, LlmError> {
        let limit = self.timeout.min(budget);
        let mut req = self
            .http
            .post(&self.url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&self.request_body(snapshot_json));
        if let Some(key) = &self.api_key {
            req = req.header("x-api-key", key);
        } else if let Some(tok) = &self.auth_token {
            req = req.bearer_auth(tok);
        }
        if self.refusal_fallback {
            req = req.header("anthropic-beta", FALLBACK_BETA);
        }

        let started = std::time::Instant::now();
        let resp = match tokio::time::timeout(limit, req.send()).await {
            Err(_) => return Err(LlmError::Timeout(limit)),
            Ok(Err(e)) if e.is_timeout() => return Err(LlmError::Timeout(limit)),
            Ok(Err(e)) => return Err(LlmError::Transport(e.without_url().to_string())),
            Ok(Ok(r)) => r,
        };
        let status = resp.status();
        let left = limit.saturating_sub(started.elapsed());
        let text = match tokio::time::timeout(left, resp.text()).await {
            Err(_) => return Err(LlmError::Timeout(limit)),
            Ok(Err(e)) => return Err(LlmError::Transport(e.without_url().to_string())),
            Ok(Ok(t)) => t,
        };
        if !status.is_success() {
            return Err(LlmError::Status {
                status: status.as_u16(),
                body: truncate(&text, 512),
            });
        }
        parse_response(&text)
    }
}

/// Parse a Messages API response body. Checks `stop_reason` before content.
pub fn parse_response(text: &str) -> Result<LlmOutput, LlmError> {
    let wire: WireResponse =
        serde_json::from_str(text).map_err(|e| LlmError::Invalid(format!("envelope: {e}")))?;
    match wire.stop_reason.as_deref() {
        Some("refusal") => {
            let category = wire
                .stop_details
                .as_ref()
                .and_then(|d| d.get("category"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unspecified")
                .to_string();
            return Err(LlmError::Refusal(category));
        }
        Some(r @ ("max_tokens" | "model_context_window_exceeded")) => {
            return Err(LlmError::Truncated(r.to_string()));
        }
        _ => {}
    }
    let json_text: String = wire
        .content
        .iter()
        .filter(|b| b.get("type").and_then(serde_json::Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(serde_json::Value::as_str))
        .collect();
    if json_text.trim().is_empty() {
        return Err(LlmError::Invalid("no text block".into()));
    }
    let response: AgentResponse = serde_json::from_str(json_text.trim())
        .map_err(|e| LlmError::Invalid(format!("decision json: {e}")))?;
    Ok(LlmOutput {
        response,
        usage: wire.usage,
        served_model: wire.model,
    })
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(stop: &str, text: &str) -> String {
        serde_json::json!({
            "id": "msg_1",
            "type": "message",
            "model": "claude-opus-5-5",
            "stop_reason": stop,
            "content": [
                {"type": "thinking", "thinking": "", "signature": "x"},
                {"type": "text", "text": text}
            ],
            "usage": {"input_tokens": 1200, "output_tokens": 80, "cache_read_input_tokens": 900}
        })
        .to_string()
    }

    #[test]
    fn parses_decision() {
        let body = wire(
            "end_turn",
            r#"{"summary":"lon1 down","decisions":[{"hostname":"a.example","action":"hold","hold_seconds":60,"confidence":0.9,"rationale":"r","risks":[]}]}"#,
        );
        let out = parse_response(&body).unwrap();
        assert_eq!(out.response.decisions[0].action, Action::Hold);
        assert_eq!(out.usage.cache_read_input_tokens, 900);
        assert_eq!(out.served_model, "claude-opus-5-5");
    }

    #[test]
    fn refusal_and_truncation_are_errors() {
        let mut v: serde_json::Value = serde_json::from_str(&wire("refusal", "")).unwrap();
        v["stop_details"] = serde_json::json!({"type": "refusal", "category": "cyber"});
        assert!(matches!(
            parse_response(&v.to_string()),
            Err(LlmError::Refusal(c)) if c == "cyber"
        ));
        assert!(matches!(
            parse_response(&wire("max_tokens", "{\"summ")),
            Err(LlmError::Truncated(_))
        ));
    }

    #[test]
    fn malformed_json_is_invalid() {
        assert!(matches!(
            parse_response(&wire("end_turn", "not json")),
            Err(LlmError::Invalid(_))
        ));
        let unknown_action = wire(
            "end_turn",
            r#"{"summary":"s","decisions":[{"hostname":"a","action":"delete_zone","hold_seconds":0,"confidence":1,"rationale":"","risks":[]}]}"#,
        );
        assert!(matches!(
            parse_response(&unknown_action),
            Err(LlmError::Invalid(_))
        ));
    }

    #[test]
    fn request_shape() {
        let mut cfg = crate::config::AgentConfig::default();
        cfg.api_key = Some("k".into());
        let c = ClaudeClient::new(&cfg.resolved_backends()[0]).unwrap();
        let b = c.request_body("{}");
        assert_eq!(b["model"], "claude-opus-5-5");
        assert_eq!(b["output_config"]["effort"], "medium");
        assert_eq!(b["output_config"]["format"]["type"], "json_schema");
        assert_eq!(b["fallbacks"], "default");
        assert!(b.get("thinking").is_none());
        assert!(b.get("temperature").is_none());
        assert!(b["system"][0]["cache_control"].is_object());

        // Haiku has no server-side fallback: the field must not be sent.
        cfg.model = "claude-haiku-5-5".into();
        let c = ClaudeClient::new(&cfg.resolved_backends()[0]).unwrap();
        assert!(c.request_body("{}").get("fallbacks").is_none());
    }
}
