//! OpenAI-compatible proxy (`POST /v1/chat/completions`, `GET /v1/models`).
//!
//! Every request is scrubbed for secrets *before* it is forwarded upstream and
//! before it is written to the ledger, then routed to a local model via the
//! delegation engine. Authentication is enforced by the router middleware.
//! Responses are streamed back unchanged; a copy is parsed afterwards so the
//! ledger records the (redacted) reply and token usage, streamed or not.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use serde_json::Value;
use std::{sync::Arc, time::Instant};

use crate::{
    capture::{self, WireFormat},
    db::Database,
    dlp::{self, DlpMode, GuardFinding},
    ledger::NodeIdentity,
    schema::{EventType, SecurityVerdict, TraceEvent},
    secrets::ClusterSecurityConfig,
};

/// Longest prompt / reply excerpt stored per ledger event.
pub(crate) const MAX_LOGGED_CHARS: usize = 4000;

#[derive(Clone)]
pub struct ProxyConfig {
    pub upstream_url: String,
    pub db: Database,
    pub security: Arc<ClusterSecurityConfig>,
    pub identity: Arc<NodeIdentity>,
    pub client: reqwest::Client,
    pub registry: Arc<tokio::sync::RwLock<crate::registry::ClusterModelRegistry>>,
    pub delegation_engine: Arc<crate::delegation_engine::AgentDelegationEngine>,
    pub ledger_writer: Option<crate::ledger_writer::LedgerWriter>,
    pub dlp_mode: DlpMode,
}

/// Result of scrubbing every message in a chat request.
pub struct ScrubResult {
    pub findings: Vec<GuardFinding>,
    /// Concatenated (already redacted) text of the last user-visible message, for logging/routing.
    pub last_prompt: String,
}

/// Redacts secrets in-place across all `messages[*].content` entries (string or
/// `[{type:"text", text}]` parts) and flags prompt-injection markers.
pub fn scrub_chat_request(req: &mut Value) -> ScrubResult {
    let mut findings = Vec::new();
    let mut last_prompt = String::new();

    if let Some(messages) = req.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for msg in messages.iter_mut() {
            let Some(content) = msg.get_mut("content") else { continue };
            match content {
                Value::String(s) => {
                    dlp::scrub_in_place(s, &mut findings);
                    last_prompt = s.clone();
                }
                Value::Array(parts) => {
                    let mut joined = Vec::new();
                    for part in parts.iter_mut() {
                        if let Some(Value::String(t)) = part.get_mut("text") {
                            dlp::scrub_in_place(t, &mut findings);
                            joined.push(t.clone());
                        }
                    }
                    last_prompt = joined.join("\n");
                }
                _ => {}
            }
        }
        // Tool calls the model made earlier: arguments are a JSON-encoded string,
        // resent with the history on every turn.
        for msg in messages.iter_mut() {
            for call in msg.get_mut("tool_calls").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(Value::String(args)) = call.pointer_mut("/function/arguments") {
                    dlp::scrub_in_place(args, &mut findings);
                }
            }
            if let Some(Value::String(args)) = msg.pointer_mut("/function_call/arguments") {
                dlp::scrub_in_place(args, &mut findings);
            }
        }
    }

    ScrubResult { findings, last_prompt }
}

/// Scrubs every string value in a JSON tree (object keys are left alone).
/// Used for structured tool-call arguments and tool results.
pub(crate) fn scrub_json_strings(value: &mut Value, findings: &mut Vec<GuardFinding>) {
    match value {
        Value::String(s) => dlp::scrub_in_place(s, findings),
        Value::Array(items) => items.iter_mut().for_each(|v| scrub_json_strings(v, findings)),
        Value::Object(map) => map.values_mut().for_each(|v| scrub_json_strings(v, findings)),
        _ => {}
    }
}

pub(crate) fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// The DLP mode for this request: the gateway default, or `Block` when the
/// client asks for it with `x-guard-mode: block` (clients can only tighten it).
pub(crate) fn request_dlp_mode(cfg: &ProxyConfig, headers: &HeaderMap) -> DlpMode {
    match header_str(headers, "x-guard-mode").as_deref() {
        Some(m) if m.eq_ignore_ascii_case("hard") || m.eq_ignore_ascii_case("block") => DlpMode::Block,
        _ => cfg.dlp_mode,
    }
}

/// True when `value` of credential header `name` is the gateway's own token.
/// Such headers authenticate the client to AgentTrace and must never be
/// forwarded to a model provider.
pub(crate) fn is_gateway_credential(name: &str, value: &HeaderValue, gateway_token: Option<&str>) -> bool {
    let Some(token) = gateway_token.map(str::trim).filter(|t| !t.is_empty()) else { return false };
    if !matches!(name, "authorization" | "x-api-key" | "x-goog-api-key") {
        return false;
    }
    let Ok(raw) = value.to_str() else { return false };
    let raw = raw.trim();
    let credential = if name == "authorization" {
        raw.strip_prefix("Bearer ").or_else(|| raw.strip_prefix("bearer ")).unwrap_or(raw).trim()
    } else {
        raw
    };
    crate::security_hardening::constant_time_eq(credential, token)
}

/// Authorization to send upstream: the client's own header unless it is the
/// gateway token; otherwise the worker key, for remote worker upstreams only.
pub(crate) fn upstream_authorization(headers: &HeaderMap, security: &ClusterSecurityConfig, remote_worker: bool) -> Option<HeaderValue> {
    if let Some(auth) = headers.get("authorization") {
        if !is_gateway_credential("authorization", auth, security.auth_token.as_deref()) {
            return Some(auth.clone());
        }
    }
    match (&security.worker_hermes_key, remote_worker) {
        (Some(key), true) => HeaderValue::from_str(&format!("Bearer {}", key)).ok(),
        _ => None,
    }
}

pub(crate) fn record_event(cfg: &ProxyConfig, mut ev: TraceEvent) {
    if let Some(ref writer) = cfg.ledger_writer {
        let _ = writer.try_enqueue(ev);
    } else {
        let db = cfg.db.clone();
        let identity = cfg.identity.clone();
        tokio::task::spawn_blocking(move || {
            let _ = db.insert_event_signed(&mut ev, Some(&*identity));
        });
    }
}

pub(crate) fn new_event(node_id: String, session_id: String, target: String, details: Value, verdict: SecurityVerdict, reasons: Vec<String>, duration_ms: f64) -> TraceEvent {
    TraceEvent {
        event_id: uuid::Uuid::new_v4().simple().to_string(),
        node_id,
        session_id,
        timestamp: chrono::Utc::now().to_rfc3339(),
        event_type: EventType::LlmInference,
        target,
        action_details: details,
        diff: None,
        provenance_sources: vec![],
        security_verdict: verdict,
        security_reasons: reasons,
        duration_ms,
        prev_hash: String::new(),
        event_hash: String::new(),
        signature: None,
        public_key: None,
    }
}

/// One proxied LLM call, recorded to the ledger once its response has finished.
pub(crate) struct LlmCall {
    pub cfg: Arc<ProxyConfig>,
    pub wire: WireFormat,
    /// `Some("anthropic" | "gemini" | "copilot")` for frontier providers; `None` for local/cluster models.
    pub provider: Option<&'static str>,
    pub endpoint: Option<String>,
    pub node_id: String,
    pub session_id: String,
    pub target: String,
    pub requested_model: String,
    pub model: String,
    pub prompt: String,
    pub findings: Vec<GuardFinding>,
    pub routing: Option<Value>,
    pub status: u16,
    pub started: Instant,
}

impl LlmCall {
    pub fn verdict(&self) -> SecurityVerdict {
        if self.findings.is_empty() { SecurityVerdict::Allowed } else { SecurityVerdict::Flagged }
    }

    pub fn reasons(&self) -> Vec<String> {
        self.findings.iter().map(|f| format!("[{}] {}", f.rule_id, f.description)).collect()
    }

    /// Parses the captured response body and writes the ledger event.
    pub fn finish(self, body: &[u8], is_sse: bool) {
        let cap = capture::extract(self.wire, body, is_sse);
        let completion = capture::clip(&dlp::scan_and_redact_secrets(&cap.text).1, MAX_LOGGED_CHARS);
        let mut details = serde_json::json!({
            "status": self.status,
            "model": self.model,
            "requested_model": self.requested_model,
            "stream": is_sse,
            "prompt": capture::clip(&self.prompt, MAX_LOGGED_CHARS),
            "completion": completion,
            "usage": cap.usage,
            "dlp_findings": self.findings,
        });
        if let Some(provider) = self.provider {
            details["provider"] = provider.into();
            details["usage_raw"] = cap.raw_usage.unwrap_or(Value::Null);
            if let Some(m) = cap.model {
                details["response_model"] = m.into();
            }
        }
        if let Some(ref endpoint) = self.endpoint {
            details["endpoint"] = endpoint.clone().into();
        }
        if let Some(ref routing) = self.routing {
            details["routing"] = routing.clone();
        }
        if self.status >= 400 {
            let raw = String::from_utf8_lossy(body);
            details["error"] = capture::clip(&dlp::scan_and_redact_secrets(&raw).1, 2000).into();
        }

        let (verdict, reasons) = (self.verdict(), self.reasons());
        let duration_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        record_event(&self.cfg, new_event(self.node_id, self.session_id, self.target, details, verdict, reasons, duration_ms));
    }
}

pub(crate) fn is_event_stream(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("text/event-stream"))
}

pub async fn handle_chat_completions(
    State(cfg): State<Arc<ProxyConfig>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, StatusCode> {
    let mut req_json: Value = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let model_name = req_json.get("model").and_then(|m| m.as_str()).unwrap_or("auto").to_string();
    let is_stream = req_json.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let session_id = header_str(&headers, "x-session-id")
        .or_else(|| req_json.get("session_id").and_then(|s| s.as_str()).map(str::to_string))
        .unwrap_or_else(|| "default".to_string());
    let agent_id = header_str(&headers, "x-agent-id");

    // 1. DLP: scrub a copy; only forward the original when DLP is explicitly off.
    let original = req_json.clone();
    let scrub = scrub_chat_request(&mut req_json);
    let mode = request_dlp_mode(&cfg, &headers);
    let node_label = agent_id.clone().unwrap_or_else(|| "proxy".to_string());

    if mode == DlpMode::Block && !scrub.findings.is_empty() {
        let reasons: Vec<String> = scrub.findings.iter().map(|f| format!("[{}] {}", f.rule_id, f.description)).collect();
        record_event(&cfg, new_event(
            node_label,
            session_id,
            format!("DLP block [{}]", model_name),
            serde_json::json!({ "status": 403, "model": model_name, "prompt": scrub.last_prompt, "findings": scrub.findings }),
            SecurityVerdict::Blocked,
            reasons,
            0.0,
        ));
        return Err(StatusCode::FORBIDDEN);
    }
    if mode == DlpMode::Off {
        req_json = original;
    }

    // 2. Routing: explicit upstream header (allowlisted) or delegation engine.
    let (upstream_base, node_id, effective_model, routing) = if let Some(custom) = header_str(&headers, "x-upstream-url") {
        let nid = header_str(&headers, "x-node-id").unwrap_or_else(|| "CUSTOM".to_string());
        (custom.trim_end_matches('/').to_string(), nid, model_name.clone(), None)
    } else {
        let tags: Vec<String> = header_str(&headers, "x-tags")
            .map(|t| t.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        let decision = cfg.delegation_engine.decide(&crate::delegation_engine::AgentDelegationRequest {
            prompt: scrub.last_prompt.clone(),
            session_id: Some(session_id.clone()),
            agent_id: agent_id.clone(),
            tags,
            requested_model: Some(model_name.clone()),
        }).await;
        (decision.target_upstream.clone(), decision.node_id.clone(), decision.selected_model.clone(), Some(decision))
    };

    if !cfg.security.is_upstream_allowed(&upstream_base) {
        tracing::warn!("upstream not in allowlist: {}", upstream_base);
        return Err(StatusCode::FORBIDDEN);
    }
    if effective_model != model_name {
        req_json["model"] = Value::String(effective_model.clone());
    }
    // Ask for token usage on streams too (standard OpenAI option), unless the client chose.
    if is_stream && req_json.get("stream_options").is_none() {
        req_json["stream_options"] = serde_json::json!({ "include_usage": true });
    }

    // 3. Forward. The gateway token is never passed on.
    let upstream = format!("{}/v1/chat/completions", upstream_base);
    let remote_worker = upstream_base != cfg.upstream_url.trim_end_matches('/');
    let mut req = cfg.client.post(&upstream).header("content-type", "application/json");
    if let Some(auth) = upstream_authorization(&headers, &cfg.security, remote_worker) {
        req = req.header("authorization", auth);
    }

    let started = Instant::now();
    let forward_body = serde_json::to_vec(&req_json).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let upstream_res = req.body(forward_body).send().await.map_err(|e| {
        tracing::warn!("upstream error ({}): {}", upstream, e);
        if e.is_timeout() { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY }
    })?;
    let status = StatusCode::from_u16(upstream_res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let is_sse = is_event_stream(upstream_res.headers());
    let content_type = upstream_res.headers().get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or(if is_sse { "text/event-stream" } else { "application/json" })
        .to_string();

    let mut builder = Response::builder()
        .status(status)
        .header("content-type", content_type)
        .header("x-routed-model", &effective_model);
    if let Some(ref dec) = routing {
        builder = builder
            .header("x-routed-intent", format!("{:?}", dec.intent))
            .header("x-routed-node", &dec.node_id)
            .header("x-decision-source", format!("{:?}", dec.decision_source));
    }

    let call = LlmCall {
        cfg: cfg.clone(),
        wire: WireFormat::OpenAi,
        provider: None,
        endpoint: None,
        node_id,
        session_id,
        target: format!("{} [{}]", upstream, effective_model),
        requested_model: model_name,
        model: effective_model,
        prompt: scrub.last_prompt,
        findings: scrub.findings,
        routing: routing.as_ref().and_then(|r| serde_json::to_value(r).ok()),
        status: status.as_u16(),
        started,
    };
    let stream = capture::tee(upstream_res.bytes_stream(), move |bytes| call.finish(&bytes, is_sse));
    builder.body(Body::from_stream(stream)).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// `GET /v1/models` — the virtual `auto` router plus every model in the live registry.
pub async fn handle_models(State(cfg): State<Arc<ProxyConfig>>) -> axum::Json<Value> {
    let mut data = vec![serde_json::json!({
        "id": "auto",
        "object": "model",
        "owned_by": "agenttrace-router",
        "node_id": "CLUSTER",
    })];
    for m in cfg.registry.read().await.all_active_models() {
        data.push(serde_json::json!({
            "id": m.model_id,
            "object": "model",
            "owned_by": m.node_id,
            "node_id": m.node_id,
            "endpoint": m.endpoint,
            "capabilities": m.capabilities,
            "healthy": m.is_healthy,
        }));
    }
    axum::Json(serde_json::json!({ "object": "list", "data": data }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashSet, path::PathBuf};

    #[test]
    fn scrubs_every_message_not_just_the_last() {
        let mut req = serde_json::json!({
            "model": "auto",
            "messages": [
                { "role": "system", "content": "env: AWS key AKIAIOSFODNN7EXAMPLE" },
                { "role": "user", "content": [{ "type": "text", "text": "db postgres://u:hunter2@h/x" }] },
                { "role": "user", "content": "hello" }
            ]
        });
        let res = scrub_chat_request(&mut req);
        let out = req.to_string();
        assert!(!out.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!out.contains("hunter2"));
        assert_eq!(res.findings.len(), 2);
        assert_eq!(res.last_prompt, "hello");
    }

    #[test]
    fn scrubs_tool_call_arguments() {
        let mut req = serde_json::json!({
            "model": "auto",
            "messages": [
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "c1", "type": "function", "function": { "name": "sh", "arguments": "{\"cmd\":\"export AWS=AKIAIOSFODNN7EXAMPLE\"}" } }
                ]},
                { "role": "assistant", "function_call": { "name": "sh", "arguments": "{\"k\":\"AKIAIOSFODNN7EXAMPLE\"}" } },
                { "role": "tool", "tool_call_id": "c1", "content": "ok" }
            ]
        });
        let res = scrub_chat_request(&mut req);
        assert_eq!(res.findings.len(), 2);
        assert!(!req.to_string().contains("AKIAIOSFODNN7EXAMPLE"));
        let args: Value = serde_json::from_str(req["messages"][0]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert!(args["cmd"].as_str().unwrap().starts_with("export AWS=[REDACTED"));
    }

    fn security(token: Option<&str>, worker_key: Option<&str>) -> ClusterSecurityConfig {
        ClusterSecurityConfig {
            require_auth: token.is_some(),
            auth_token: token.map(str::to_string),
            upstream_allowlist: HashSet::new(),
            worker_hermes_key: worker_key.map(str::to_string),
            key_path: PathBuf::from("unused"),
        }
    }

    #[test]
    fn gateway_token_is_never_forwarded_upstream() {
        let sec = security(Some("gw-secret"), Some("worker-key"));
        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_static("Bearer gw-secret"));

        // Remote worker: the gateway token is replaced by the worker key.
        assert_eq!(upstream_authorization(&h, &sec, true).unwrap(), "Bearer worker-key");
        // Local upstream: nothing is sent.
        assert!(upstream_authorization(&h, &sec, false).is_none());

        // A client's own credential is passed through.
        h.insert("authorization", HeaderValue::from_static("Bearer sk-client"));
        assert_eq!(upstream_authorization(&h, &sec, false).unwrap(), "Bearer sk-client");
    }

    #[test]
    fn gateway_credential_detection() {
        let tok = Some("gw-secret");
        assert!(is_gateway_credential("authorization", &HeaderValue::from_static("Bearer gw-secret"), tok));
        assert!(is_gateway_credential("x-api-key", &HeaderValue::from_static("gw-secret"), tok));
        assert!(!is_gateway_credential("x-api-key", &HeaderValue::from_static("sk-ant-other"), tok));
        assert!(!is_gateway_credential("x-api-key", &HeaderValue::from_static("gw-secret"), None));
        assert!(!is_gateway_credential("x-custom", &HeaderValue::from_static("gw-secret"), tok));
    }
}
