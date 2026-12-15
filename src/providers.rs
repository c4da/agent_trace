//! Pass-through proxies for frontier model APIs:
//!
//! | Provider       | Gateway path                                | Upstream (override with)                                       |
//! |----------------|---------------------------------------------|----------------------------------------------------------------|
//! | Anthropic      | `/v1/messages`, `/v1/messages/count_tokens` | `https://api.anthropic.com` (`ANTHROPIC_UPSTREAM_URL`)         |
//! | Gemini         | `/v1beta/...`                               | `https://generativelanguage.googleapis.com` (`GEMINI_UPSTREAM_URL`) |
//! | GitHub Copilot | `/copilot/...`                              | `https://api.githubcopilot.com` (`COPILOT_UPSTREAM_URL`)       |
//!
//! Clients keep their own provider credentials. The gateway scrubs secrets from
//! the request text (never touching signed thinking blocks), drops its own token
//! and control headers, forwards everything else unchanged, streams the reply
//! back, and records a ledger event with the redacted prompt, reply and usage.

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use std::{sync::Arc, time::{Duration, Instant}};

use crate::{
    capture::{self, WireFormat},
    dlp::{self, DlpMode, GuardFinding},
    proxy::{self, LlmCall, ProxyConfig, ScrubResult},
    schema::SecurityVerdict,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    Gemini,
    Copilot,
}

impl Provider {
    fn label(self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::Gemini => "gemini",
            Provider::Copilot => "copilot",
        }
    }

    fn node_id(self) -> &'static str {
        match self {
            Provider::Anthropic => "ANTHROPIC",
            Provider::Gemini => "GEMINI",
            Provider::Copilot => "COPILOT",
        }
    }

    fn wire(self) -> WireFormat {
        match self {
            Provider::Anthropic => WireFormat::Anthropic,
            Provider::Gemini => WireFormat::Gemini,
            Provider::Copilot => WireFormat::OpenAi,
        }
    }

    /// Endpoints that generate a reply (and are always logged).
    fn is_generation(self, path: &str) -> bool {
        match self {
            Provider::Anthropic => path == "/v1/messages",
            Provider::Gemini => path.contains(":generateContent") || path.contains(":streamGenerateContent"),
            Provider::Copilot => path.ends_with("/chat/completions") || path.ends_with("/responses"),
        }
    }
}

/// Headers that belong to this hop or to the gateway itself, never forwarded.
const STRIPPED_REQUEST_HEADERS: &[&str] = &[
    "host", "content-length", "connection", "keep-alive", "proxy-connection", "transfer-encoding",
    "te", "trailer", "upgrade", "accept-encoding", "cookie",
    "x-agenttrace-token", "x-session-id", "x-agent-id", "x-guard-mode", "x-tags", "x-upstream-url", "x-node-id",
];

const STRIPPED_RESPONSE_HEADERS: &[&str] = &[
    "content-length", "connection", "keep-alive", "transfer-encoding", "te", "trailer", "upgrade",
];

/// Shared state for the provider routes.
#[derive(Clone)]
pub struct ProviderGateway {
    proxy: Arc<ProxyConfig>,
    client: reqwest::Client,
    anthropic: String,
    gemini: String,
    copilot: String,
}

impl ProviderGateway {
    /// Upstreams come from `ANTHROPIC_UPSTREAM_URL`, `GEMINI_UPSTREAM_URL` and
    /// `COPILOT_UPSTREAM_URL` (env or `.secrets/agenttrace.env`), else the public APIs.
    /// They are operator configuration, never taken from a request.
    pub fn from_settings(proxy: Arc<ProxyConfig>) -> Self {
        let base = |name: &str, default: &str| crate::secrets::setting(name).unwrap_or_else(|| default.to_string());
        Self::with_upstreams(
            proxy,
            &base("ANTHROPIC_UPSTREAM_URL", "https://api.anthropic.com"),
            &base("GEMINI_UPSTREAM_URL", "https://generativelanguage.googleapis.com"),
            &base("COPILOT_UPSTREAM_URL", "https://api.githubcopilot.com"),
        )
    }

    /// Explicit upstream base URLs (used by tests and embedders).
    pub fn with_upstreams(proxy: Arc<ProxyConfig>, anthropic: &str, gemini: &str, copilot: &str) -> Self {
        // No overall timeout: long streamed generations are normal. A stalled
        // connection is cut by the read timeout instead.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(600))
            .build()
            .unwrap_or_default();
        let trim = |s: &str| s.trim_end_matches('/').to_string();
        Self { proxy, client, anthropic: trim(anthropic), gemini: trim(gemini), copilot: trim(copilot) }
    }

    fn base(&self, p: Provider) -> &str {
        match p {
            Provider::Anthropic => &self.anthropic,
            Provider::Gemini => &self.gemini,
            Provider::Copilot => &self.copilot,
        }
    }
}

/// `POST /v1/messages` and `/v1/messages/count_tokens` → Anthropic.
pub async fn anthropic(State(gw): State<ProviderGateway>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/v1/messages").to_string();
    forward(gw, Provider::Anthropic, Method::POST, pq, headers, body).await
}

/// `/v1beta/...` → Gemini, path and query unchanged.
pub async fn gemini(State(gw): State<ProviderGateway>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/").to_string();
    forward(gw, Provider::Gemini, method, pq, headers, body).await
}

/// `/copilot/...` → GitHub Copilot, with the `/copilot` prefix removed.
pub async fn copilot(State(gw): State<ProviderGateway>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let pq = pq.strip_prefix("/copilot").unwrap_or(pq).to_string();
    forward(gw, Provider::Copilot, method, pq, headers, body).await
}

fn error_response(status: StatusCode, kind: &str, message: &str) -> Response {
    let body = serde_json::json!({ "type": "error", "error": { "type": kind, "message": message } });
    (status, axum::Json(body)).into_response()
}

async fn forward(gw: ProviderGateway, provider: Provider, method: Method, path_and_query: String, headers: HeaderMap, body: Bytes) -> Response {
    let cfg = gw.proxy.clone();
    // The query is never logged: Gemini clients may put the API key there (`?key=`).
    let path = path_and_query.split('?').next().unwrap_or("").to_string();

    // 1. DLP on the request text.
    let mut json: Option<Value> = if body.is_empty() { None } else { serde_json::from_slice(&body).ok() };
    let scrub = json.as_mut().map(|v| scrub_request(provider, v)).unwrap_or(ScrubResult { findings: vec![], last_prompt: String::new() });
    let mode = proxy::request_dlp_mode(&cfg, &headers);
    let model = request_model(provider, &path, json.as_ref());
    let session_id = proxy::header_str(&headers, "x-session-id").unwrap_or_else(|| "default".to_string());
    let target = format!("{}{} [{}]", gw.base(provider), path, model);

    if mode == DlpMode::Block && !scrub.findings.is_empty() {
        let reasons: Vec<String> = scrub.findings.iter().map(|f| format!("[{}] {}", f.rule_id, f.description)).collect();
        proxy::record_event(&cfg, proxy::new_event(
            provider.node_id().to_string(),
            session_id,
            format!("DLP block {}", target),
            serde_json::json!({ "status": 403, "provider": provider.label(), "model": model, "prompt": capture::clip(&scrub.last_prompt, proxy::MAX_LOGGED_CHARS), "findings": scrub.findings }),
            SecurityVerdict::Blocked,
            reasons,
            0.0,
        ));
        return error_response(StatusCode::FORBIDDEN, "agenttrace_dlp_block", "AgentTrace blocked this request because it contains a secret. Remove it or set AGENTTRACE_DLP_MODE=redact.");
    }

    // Forward the original bytes unless redaction actually changed the text.
    let redacted = scrub.findings.iter().any(|f| f.category == dlp::ThreatCategory::DlpSecretLeak);
    let forward_body = match (&json, mode) {
        (Some(v), m) if redacted && m != DlpMode::Off => match serde_json::to_vec(v) {
            Ok(b) => Bytes::from(b),
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "agenttrace_error", "failed to re-encode request"),
        },
        _ => body,
    };

    // 2. Forward with the client's own credentials, minus anything meant for the gateway.
    let url = format!("{}{}", gw.base(provider), path_and_query);
    let req = gw.client
        .request(method, &url)
        .headers(forward_headers(&headers, cfg.security.auth_token.as_deref()))
        .body(forward_body);

    let started = Instant::now();
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("{} upstream error ({}): {}", provider.label(), gw.base(provider), e);
            let status = if e.is_timeout() { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY };
            return error_response(status, "agenttrace_upstream_error", &format!("{} is unreachable through AgentTrace", provider.label()));
        }
    };

    // 3. Stream the reply back; log it when it finishes.
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let is_sse = proxy::is_event_stream(upstream.headers());
    let mut builder = Response::builder().status(status);
    for (name, value) in upstream.headers() {
        if !STRIPPED_RESPONSE_HEADERS.contains(&name.as_str()) {
            builder = builder.header(name, value);
        }
    }

    let body = if provider.is_generation(&path) || !scrub.findings.is_empty() {
        let call = LlmCall {
            cfg,
            wire: provider.wire(),
            provider: Some(provider.label()),
            endpoint: Some(path),
            node_id: provider.node_id().to_string(),
            session_id,
            target,
            requested_model: model.clone(),
            model,
            prompt: scrub.last_prompt,
            findings: scrub.findings,
            routing: None,
            status: status.as_u16(),
            started,
        };
        Body::from_stream(capture::tee(upstream.bytes_stream(), move |bytes| call.finish(&bytes, is_sse)))
    } else {
        Body::from_stream(upstream.bytes_stream())
    };

    builder.body(body).unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "agenttrace_error", "invalid upstream response"))
}

/// Copies request headers for the upstream, dropping hop-by-hop headers, the
/// gateway's control headers and any credential equal to the gateway token.
pub(crate) fn forward_headers(src: &HeaderMap, gateway_token: Option<&str>) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in src {
        let n = name.as_str();
        if STRIPPED_REQUEST_HEADERS.contains(&n) || proxy::is_gateway_credential(n, value, gateway_token) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

fn request_model(provider: Provider, path: &str, json: Option<&Value>) -> String {
    let from_body = json.and_then(|v| v.get("model")).and_then(Value::as_str).map(str::to_string);
    match provider {
        // `/v1beta/models/{model}:generateContent`
        Provider::Gemini => path
            .split("/models/")
            .nth(1)
            .and_then(|rest| rest.split(':').next())
            .map(str::to_string)
            .or(from_body),
        _ => from_body,
    }
    .unwrap_or_else(|| "unknown".to_string())
}

/// Scrubs secrets from the text a provider request carries.
pub(crate) fn scrub_request(provider: Provider, req: &mut Value) -> ScrubResult {
    match provider {
        Provider::Anthropic => scrub_anthropic(req),
        Provider::Gemini => scrub_gemini(req),
        Provider::Copilot => {
            if req.get("messages").is_some() {
                proxy::scrub_chat_request(req)
            } else {
                scrub_responses_input(req)
            }
        }
    }
}

/// Anthropic Messages: `system` and every message's text, `tool_use` input,
/// `tool_result` content and text documents. Thinking blocks are signed by the
/// API and are left byte-identical.
fn scrub_anthropic(req: &mut Value) -> ScrubResult {
    let mut findings = Vec::new();
    let mut last_prompt = String::new();
    if let Some(system) = req.get_mut("system") {
        anthropic_blocks(system, &mut findings);
    }
    for msg in req.get_mut("messages").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(content) = msg.get_mut("content") {
            last_prompt = anthropic_blocks(content, &mut findings);
        }
    }
    ScrubResult { findings, last_prompt }
}

fn anthropic_blocks(content: &mut Value, findings: &mut Vec<GuardFinding>) -> String {
    match content {
        Value::String(s) => {
            dlp::scrub_in_place(s, findings);
            s.clone()
        }
        Value::Array(blocks) => {
            let mut texts = Vec::new();
            for block in blocks.iter_mut() {
                let kind = block.get("type").and_then(Value::as_str).map(str::to_owned);
                match kind.as_deref() {
                    Some("text") => {
                        if let Some(Value::String(t)) = block.get_mut("text") {
                            dlp::scrub_in_place(t, findings);
                            texts.push(t.clone());
                        }
                    }
                    Some("tool_result") => {
                        if let Some(inner) = block.get_mut("content") {
                            texts.push(anthropic_blocks(inner, findings));
                        }
                    }
                    // Tool calls the model made: their input (shell commands,
                    // file contents) is resent with the history every turn.
                    Some("tool_use" | "server_tool_use" | "mcp_tool_use") => {
                        if let Some(input) = block.get_mut("input") {
                            proxy::scrub_json_strings(input, findings);
                        }
                    }
                    // Plain-text documents attached by the client.
                    Some("document") if block.pointer("/source/type").and_then(Value::as_str) == Some("text") => {
                        if let Some(Value::String(data)) = block.pointer_mut("/source/data") {
                            dlp::scrub_in_place(data, findings);
                        }
                    }
                    _ => {}
                }
            }
            texts.join("\n")
        }
        _ => String::new(),
    }
}

/// Gemini: `systemInstruction` and each part's `text`, `functionCall.args` and
/// `functionResponse.response`. Parts that carry a thought signature are left
/// untouched, including a signed function call's arguments.
fn scrub_gemini(req: &mut Value) -> ScrubResult {
    let mut findings = Vec::new();
    let mut last_prompt = String::new();
    for key in ["systemInstruction", "system_instruction"] {
        if let Some(si) = req.get_mut(key) {
            gemini_parts(si, &mut findings);
        }
    }
    for content in req.get_mut("contents").and_then(Value::as_array_mut).into_iter().flatten() {
        last_prompt = gemini_parts(content, &mut findings);
    }
    ScrubResult { findings, last_prompt }
}

fn gemini_parts(content: &mut Value, findings: &mut Vec<GuardFinding>) -> String {
    let mut texts = Vec::new();
    for part in content.get_mut("parts").and_then(Value::as_array_mut).into_iter().flatten() {
        let signed = part.get("thoughtSignature").is_some() || part.get("thought_signature").is_some();
        if signed || part.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(Value::String(t)) = part.get_mut("text") {
            dlp::scrub_in_place(t, findings);
            texts.push(t.clone());
        }
        for key in ["functionCall", "function_call"] {
            if let Some(args) = part.get_mut(key).and_then(|c| c.get_mut("args")) {
                proxy::scrub_json_strings(args, findings);
            }
        }
        for key in ["functionResponse", "function_response"] {
            if let Some(response) = part.get_mut(key).and_then(|r| r.get_mut("response")) {
                proxy::scrub_json_strings(response, findings);
            }
        }
    }
    texts.join("\n")
}

/// OpenAI Responses API (`input`), used by some Copilot models. Reasoning items
/// are encrypted and left untouched.
fn scrub_responses_input(req: &mut Value) -> ScrubResult {
    let mut findings = Vec::new();
    let mut last_prompt = String::new();
    if let Some(Value::String(s)) = req.get_mut("instructions") {
        dlp::scrub_in_place(s, &mut findings);
    }
    match req.get_mut("input") {
        Some(Value::String(s)) => {
            dlp::scrub_in_place(s, &mut findings);
            last_prompt = s.clone();
        }
        Some(Value::Array(items)) => {
            for item in items.iter_mut() {
                if item.get("type").and_then(Value::as_str) == Some("reasoning") {
                    continue;
                }
                match item.get_mut("content") {
                    Some(Value::String(s)) => {
                        dlp::scrub_in_place(s, &mut findings);
                        last_prompt = s.clone();
                    }
                    Some(Value::Array(parts)) => {
                        let mut texts = Vec::new();
                        for part in parts.iter_mut() {
                            if let Some(Value::String(t)) = part.get_mut("text") {
                                dlp::scrub_in_place(t, &mut findings);
                                texts.push(t.clone());
                            }
                        }
                        last_prompt = texts.join("\n");
                    }
                    _ => {}
                }
                if let Some(Value::String(out)) = item.get_mut("output") {
                    dlp::scrub_in_place(out, &mut findings);
                }
                // Tool calls the model made: `function_call.arguments` and
                // `custom_tool_call.input` are strings, `local_shell_call.action` is JSON.
                for key in ["arguments", "input"] {
                    if let Some(Value::String(args)) = item.get_mut(key) {
                        dlp::scrub_in_place(args, &mut findings);
                    }
                }
                if let Some(action) = item.get_mut("action") {
                    proxy::scrub_json_strings(action, &mut findings);
                }
            }
        }
        _ => {}
    }
    ScrubResult { findings, last_prompt }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const AWS: &str = "AKIAIOSFODNN7EXAMPLE";

    #[test]
    fn anthropic_scrubs_text_and_tool_results_but_not_thinking() {
        let mut req = serde_json::json!({
            "model": "claude-x",
            "system": [{ "type": "text", "text": format!("key {AWS}") }],
            "messages": [
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": format!("saw {AWS}"), "signature": "sig" },
                    { "type": "tool_use", "id": "t1", "name": "read", "input": { "path": ".env" } }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "content": format!("AWS={AWS}") },
                    { "type": "tool_result", "tool_use_id": "t2", "content": [{ "type": "text", "text": "db postgres://u:hunter2@h/x" }] },
                    { "type": "text", "text": "fix it" }
                ]}
            ]
        });
        let res = scrub_request(Provider::Anthropic, &mut req);
        assert_eq!(res.findings.len(), 3);
        assert!(!req["system"].to_string().contains(AWS));
        assert!(!req["messages"][1].to_string().contains(AWS));
        assert!(!req.to_string().contains("hunter2"));
        // Signed thinking stays byte-identical.
        assert_eq!(req["messages"][0]["content"][0]["thinking"], format!("saw {AWS}"));
        assert!(res.last_prompt.ends_with("fix it"));
    }

    #[test]
    fn anthropic_scrubs_tool_use_input_and_text_documents() {
        let mut req = serde_json::json!({
            "messages": [
                { "role": "assistant", "content": [
                    { "type": "thinking", "thinking": format!("export {AWS}"), "signature": "sig" },
                    { "type": "tool_use", "id": "t1", "name": "bash", "input": { "command": format!("aws --key {AWS} s3 ls"), "opts": [format!("{AWS}")] } }
                ]},
                { "role": "user", "content": [
                    { "type": "document", "source": { "type": "text", "media_type": "text/plain", "data": format!("k={AWS}") } },
                    { "type": "text", "text": "go" }
                ]}
            ]
        });
        let res = scrub_request(Provider::Anthropic, &mut req);
        assert_eq!(res.findings.len(), 3);
        assert!(!req["messages"][0]["content"][1].to_string().contains(AWS));
        assert!(req["messages"][0]["content"][1]["input"]["command"].as_str().unwrap().starts_with("aws --key [REDACTED"));
        assert!(!req["messages"][1].to_string().contains(AWS));
        assert_eq!(req["messages"][0]["content"][0]["thinking"], format!("export {AWS}"));
    }

    #[test]
    fn gemini_scrubs_unsigned_function_calls_and_responses() {
        let mut req = serde_json::json!({
            "contents": [
                { "role": "model", "parts": [
                    { "functionCall": { "name": "sh", "args": { "cmd": format!("use {AWS}") } }, "thoughtSignature": "abc" },
                    { "functionCall": { "name": "sh", "args": { "cmd": format!("again {AWS}") } } }
                ]},
                { "role": "user", "parts": [
                    { "functionResponse": { "name": "sh", "response": { "out": format!("AWS={AWS}") } } }
                ]}
            ]
        });
        let res = scrub_request(Provider::Gemini, &mut req);
        assert_eq!(res.findings.len(), 2);
        assert!(req["contents"][0]["parts"][0].to_string().contains(AWS), "signed part must stay untouched");
        assert!(!req["contents"][0]["parts"][1].to_string().contains(AWS));
        assert!(!req["contents"][1].to_string().contains(AWS));
    }

    #[test]
    fn responses_scrubs_tool_call_arguments() {
        let mut req = serde_json::json!({
            "input": [
                { "type": "function_call", "call_id": "c", "name": "sh", "arguments": format!("{{\"cmd\":\"echo {AWS}\"}}") },
                { "type": "custom_tool_call", "call_id": "d", "name": "patch", "input": format!("{AWS}") },
                { "type": "local_shell_call", "call_id": "e", "action": { "type": "exec", "command": ["env", format!("K={AWS}")] } }
            ]
        });
        let res = scrub_request(Provider::Copilot, &mut req);
        assert_eq!(res.findings.len(), 3);
        assert!(!req.to_string().contains(AWS));
        let args: Value = serde_json::from_str(req["input"][0]["arguments"].as_str().unwrap()).unwrap();
        assert!(args["cmd"].as_str().unwrap().starts_with("echo [REDACTED"));
    }

    #[test]
    fn anthropic_plain_string_content() {
        let mut req = serde_json::json!({ "system": format!("k={AWS}"), "messages": [{ "role": "user", "content": "hi" }] });
        let res = scrub_request(Provider::Anthropic, &mut req);
        assert_eq!(res.findings.len(), 1);
        assert_eq!(res.last_prompt, "hi");
    }

    #[test]
    fn gemini_scrubs_parts_but_not_signed_thoughts() {
        let mut req = serde_json::json!({
            "systemInstruction": { "parts": [{ "text": format!("k {AWS}") }] },
            "contents": [
                { "role": "model", "parts": [{ "text": format!("thinking {AWS}"), "thoughtSignature": "abc" }] },
                { "role": "user", "parts": [{ "text": format!("use {AWS}") }] }
            ]
        });
        let res = scrub_request(Provider::Gemini, &mut req);
        assert_eq!(res.findings.len(), 2);
        assert!(!req["systemInstruction"].to_string().contains(AWS));
        assert!(!req["contents"][1].to_string().contains(AWS));
        assert!(req["contents"][0].to_string().contains(AWS));
    }

    #[test]
    fn copilot_chat_and_responses_formats() {
        let mut chat = serde_json::json!({ "messages": [{ "role": "user", "content": format!("{AWS}") }] });
        assert_eq!(scrub_request(Provider::Copilot, &mut chat).findings.len(), 1);
        assert!(!chat.to_string().contains(AWS));

        let mut resp = serde_json::json!({
            "instructions": format!("sys {AWS}"),
            "input": [
                { "type": "reasoning", "encrypted_content": format!("{AWS}") },
                { "role": "user", "content": [{ "type": "input_text", "text": format!("go {AWS}") }] },
                { "type": "function_call_output", "call_id": "c", "output": format!("AWS={AWS}") }
            ]
        });
        let res = scrub_request(Provider::Copilot, &mut resp);
        assert_eq!(res.findings.len(), 3);
        assert!(resp["input"][0].to_string().contains(AWS));
        assert!(!resp["input"][1].to_string().contains(AWS));
        assert!(!resp["input"][2].to_string().contains(AWS));
    }

    #[test]
    fn forward_headers_drop_gateway_credentials_and_hop_headers() {
        let mut h = HeaderMap::new();
        h.insert("host", HeaderValue::from_static("localhost:8080"));
        h.insert("x-agenttrace-token", HeaderValue::from_static("gw"));
        h.insert("x-session-id", HeaderValue::from_static("s1"));
        h.insert("authorization", HeaderValue::from_static("Bearer gw"));
        h.insert("x-api-key", HeaderValue::from_static("sk-ant-real-key"));
        h.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        h.insert("anthropic-beta", HeaderValue::from_static("x"));
        let out = forward_headers(&h, Some("gw"));
        assert!(out.get("host").is_none());
        assert!(out.get("x-agenttrace-token").is_none());
        assert!(out.get("x-session-id").is_none());
        assert!(out.get("authorization").is_none());
        assert_eq!(out.get("x-api-key").unwrap(), "sk-ant-real-key");
        assert_eq!(out.get("anthropic-version").unwrap(), "2023-06-01");
        assert!(out.get("anthropic-beta").is_some());

        // Without a gateway token, the client's Authorization is the provider's.
        let out = forward_headers(&h, None);
        assert_eq!(out.get("authorization").unwrap(), "Bearer gw");
    }

    #[test]
    fn model_and_generation_detection() {
        assert_eq!(request_model(Provider::Gemini, "/v1beta/models/gemini-2.5-pro:streamGenerateContent", None), "gemini-2.5-pro");
        assert_eq!(request_model(Provider::Anthropic, "/v1/messages", Some(&serde_json::json!({ "model": "claude-x" }))), "claude-x");
        assert!(Provider::Anthropic.is_generation("/v1/messages"));
        assert!(!Provider::Anthropic.is_generation("/v1/messages/count_tokens"));
        assert!(Provider::Gemini.is_generation("/v1beta/models/g:generateContent"));
        assert!(!Provider::Gemini.is_generation("/v1beta/models/g:countTokens"));
        assert!(Provider::Copilot.is_generation("/chat/completions"));
        assert!(Provider::Copilot.is_generation("/responses"));
        assert!(!Provider::Copilot.is_generation("/models"));
    }
}
