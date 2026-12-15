use agent_trace_gw::{
    agent_interface::AgentInterfaceState,
    db::Database,
    delegation_engine::{AgentDelegationEngine, RouteOverrideStore},
    handlers::{create_router, create_router_with_providers, AppState},
    ledger::NodeIdentity,
    dlp::DlpMode,
    providers::ProviderGateway,
    proxy::ProxyConfig,
    registry::ClusterModelRegistry,
    schema::{EventType, SecurityVerdict, TraceEvent},
    secrets::ClusterSecurityConfig,
};
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::{collections::HashSet, sync::Arc};
use tokio::sync::{broadcast, RwLock};
use tower::ServiceExt;

/// Creates a fully configured in-memory/temp test instance of the AgentTrace Gateway Axum router.
fn create_test_app(auth_token: Option<String>, loopback_only: bool) -> (axum::Router, Database, tempfile::TempDir) {
    create_test_app_with(auth_token, loopback_only, None)
}

/// Same, with every frontier provider pointed at `provider_upstream` (a mock server).
fn create_test_app_with(auth_token: Option<String>, loopback_only: bool, provider_upstream: Option<&str>) -> (axum::Router, Database, tempfile::TempDir) {
    let tmp_dir = tempfile::tempdir().expect("failed to create tempdir");
    let db_path = tmp_dir.path().join("test_http_telemetry.db");
    let db = Database::new(db_path.to_str().expect("valid path")).expect("failed to init db");

    let key_path = tmp_dir.path().join("test_node_key.pk8");
    let identity = Arc::new(
        NodeIdentity::load_or_generate(key_path.to_str().expect("valid key path"))
            .expect("failed to generate identity"),
    );

    let mut allowlist = HashSet::new();
    allowlist.insert("http://127.0.0.1:11434".to_string());
    allowlist.insert("http://localhost:11434".to_string());
    allowlist.insert("http://192.168.1.102:8642".to_string());

    let security_cfg = Arc::new(ClusterSecurityConfig {
        require_auth: false,
        auth_token,
        upstream_allowlist: allowlist,
        worker_hermes_key: None,
        key_path,
    });

    let (tx_events, _) = broadcast::channel(100);
    let client = reqwest::Client::new();
    let registry = Arc::new(RwLock::new(ClusterModelRegistry::new()));
    let override_store = Arc::new(RwLock::new(RouteOverrideStore::new()));
    let upstream_url = "http://127.0.0.1:11434".to_string();

    let delegation_engine = Arc::new(AgentDelegationEngine::new(
        override_store.clone(),
        registry.clone(),
        upstream_url.clone(),
    ));

    let (ledger_writer, _) = agent_trace_gw::ledger_writer::LedgerWriter::spawn(
        db.clone(),
        Some(identity.clone()),
        Some(tx_events.clone()),
        1024,
    );

    let proxy_cfg = Arc::new(ProxyConfig {
        upstream_url: upstream_url.clone(),
        db: db.clone(),
        security: security_cfg.clone(),
        identity: identity.clone(),
        client,
        registry: registry.clone(),
        delegation_engine: delegation_engine.clone(),
        ledger_writer: Some(ledger_writer.clone()),
        dlp_mode: DlpMode::Redact,
    });

    let state = AppState {
        db: db.clone(),
        proxy_cfg: proxy_cfg.clone(),
        tx_events,
        security: security_cfg.clone(),
        identity: identity.clone(),
        ledger_writer: Some(ledger_writer),
        loopback_only,
    };

    let agent_state = AgentInterfaceState {
        db: db.clone(),
        registry,
        security: security_cfg,
        identity,
        upstream_url,
        override_store,
        delegation_engine,
    };

    let router = match provider_upstream {
        Some(base) => create_router_with_providers(state, agent_state, ProviderGateway::with_upstreams(proxy_cfg, base, base, base)),
        None => create_router(state, agent_state),
    };
    (router, db, tmp_dir)
}

fn req(uri: &str, host: &str) -> Request<Body> {
    Request::builder().uri(uri).header(header::HOST, host).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn static_pages_are_public_even_with_token() {
    let (app, _db, _tmp) = create_test_app(Some("s3cret".into()), true);
    for uri in ["/", "/dashboard", "/console"] {
        let res = app.clone().oneshot(req(uri, "localhost:8080")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
    }
}

#[tokio::test]
async fn token_required_for_api_routes() {
    let (app, _db, _tmp) = create_test_app(Some("s3cret".into()), true);
    let res = app.clone().oneshot(req("/api/v1/events", "localhost")).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    let ok = Request::builder()
        .uri("/api/v1/events")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, "Bearer s3cret")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.clone().oneshot(ok).await.unwrap().status(), StatusCode::OK);

    let bad = Request::builder()
        .uri("/api/v1/events")
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, "Bearer wrong")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(bad).await.unwrap().status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn foreign_host_header_rejected_when_loopback_bound() {
    let (app, _db, _tmp) = create_test_app(None, true);
    let res = app.clone().oneshot(req("/api/v1/summary", "evil.example")).await.unwrap();
    assert_eq!(res.status(), StatusCode::MISDIRECTED_REQUEST);

    for host in ["localhost:8080", "127.0.0.1:8080", "[::1]:8080"] {
        let res = app.clone().oneshot(req("/api/v1/summary", host)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{host}");
    }

    // Not loopback-bound: Host check disabled.
    let (app, _db, _tmp) = create_test_app(None, false);
    let res = app.oneshot(req("/api/v1/summary", "evil.example")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test]
async fn no_cors_headers_for_cross_origin_requests() {
    let (app, _db, _tmp) = create_test_app(None, true);
    let r = Request::builder()
        .uri("/api/v1/summary")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "https://evil.example")
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(r).await.unwrap();
    assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
}

#[tokio::test]
async fn dlp_scan_redacts_aws_key() {
    let (app, _db, _tmp) = create_test_app(None, true);
    let r = Request::builder()
        .method("POST")
        .uri("/api/v1/dlp/scan")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"text": "key=AKIAIOSFODNN7EXAMPLE ok"}).to_string()))
        .unwrap();
    let res = app.oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    let redacted = v["redacted"].as_str().unwrap();
    assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"), "{redacted}");
    assert!(!v["findings"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn ingest_event_redacts_and_ledger_verifies() {
    let (app, db, _tmp) = create_test_app(None, true);
    let ev = TraceEvent {
        event_id: "ev_http_1".into(),
        node_id: "PC-1".into(),
        session_id: "s1".into(),
        timestamp: "2026-10-07T12:00:00Z".into(),
        event_type: EventType::CommandRun,
        target: "echo AKIAIOSFODNN7EXAMPLE".into(),
        action_details: json!({}),
        diff: None,
        provenance_sources: vec![],
        security_verdict: SecurityVerdict::Allowed,
        security_reasons: vec![],
        duration_ms: 1.0,
        prev_hash: String::new(),
        event_hash: String::new(),
        signature: None,
        public_key: None,
    };
    let r = Request::builder()
        .method("POST")
        .uri("/api/v1/events")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_string(&ev).unwrap()))
        .unwrap();
    let res = app.clone().oneshot(r).await.unwrap();
    assert!(res.status().is_success(), "{}", res.status());

    // The ledger writer is asynchronous; poll briefly.
    let mut found = false;
    for _ in 0..60 {
        let evs = db.get_recent_events_filtered(10, None, None).unwrap();
        if let Some(e) = evs.first() {
            let s = e.to_string();
            assert!(!s.contains("AKIAIOSFODNN7EXAMPLE"), "secret stored raw: {s}");
            found = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(found, "event never persisted");

    let res = app.oneshot(req("/api/v1/ledger/verify", "localhost")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

/// What a mock provider received.
type Seen = Arc<std::sync::Mutex<Vec<(String, axum::http::HeaderMap, Value)>>>;

/// Starts a mock provider on a free port. Every POST is recorded and answered
/// with `reply` using `content_type`.
async fn mock_provider(content_type: &'static str, reply: &'static str) -> (String, Seen) {
    let seen: Seen = Arc::default();
    let s = seen.clone();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: axum::body::Bytes| {
        let s = s.clone();
        async move {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            s.lock().unwrap().push((uri.to_string(), headers, v));
            ([(header::CONTENT_TYPE, content_type)], reply)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{}", addr), seen)
}

async fn wait_for_event(db: &Database, node_id: &str) -> Value {
    for _ in 0..100 {
        if let Some(e) = db.get_recent_events_filtered(10, Some(node_id), None).unwrap().into_iter().next() {
            return e;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    panic!("no ledger event for {node_id}");
}

const ANTHROPIC_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-test\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done.\"}}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n",
);

#[tokio::test]
async fn anthropic_passthrough_scrubs_strips_gateway_token_and_logs_usage() {
    let (upstream, seen) = mock_provider("text/event-stream", ANTHROPIC_SSE).await;
    let (app, db, _tmp) = create_test_app_with(Some("s3cret".into()), true, Some(&upstream));

    let body = json!({
        "model": "claude-test",
        "stream": true,
        "messages": [{ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "t1", "content": "AWS_SECRET_ACCESS_KEY=abcd1234efgh5678" },
            { "type": "text", "text": "deploy it" }
        ]}]
    });
    let r = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header(header::HOST, "localhost:8080")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-agenttrace-token", "s3cret")
        .header("x-api-key", "sk-ant-client-own-key-123456")
        .header("anthropic-version", "2023-06-01")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers()[header::CONTENT_TYPE].to_str().unwrap().contains("text/event-stream"));
    let streamed = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(streamed, ANTHROPIC_SSE.as_bytes(), "reply must pass through unchanged");

    let (uri, headers, sent) = seen.lock().unwrap().pop().expect("upstream not called");
    assert_eq!(uri, "/v1/messages");
    assert_eq!(headers["x-api-key"], "sk-ant-client-own-key-123456");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(headers.get("x-agenttrace-token").is_none(), "gateway token leaked upstream");
    assert!(!sent.to_string().contains("abcd1234efgh5678"), "secret forwarded: {sent}");
    assert!(sent.to_string().contains("deploy it"));

    let ev = wait_for_event(&db, "ANTHROPIC").await;
    let d = &ev["action_details"];
    assert_eq!(d["provider"], "anthropic");
    assert_eq!(d["completion"], "Done.");
    assert_eq!(d["usage"]["prompt_tokens"], 12);
    assert_eq!(d["usage"]["completion_tokens"], 5);
    assert_eq!(ev["security_verdict"], "Flagged");

    // Frontier traffic is reported separately, not as local savings.
    let r = Request::builder().uri("/api/v1/savings").header(header::HOST, "localhost").header("x-agenttrace-token", "s3cret").body(Body::empty()).unwrap();
    let v: Value = serde_json::from_slice(&app.oneshot(r).await.unwrap().into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["requests"], 0);
    assert_eq!(v["frontier"]["anthropic"]["requests"], 1);
    assert_eq!(v["frontier"]["anthropic"]["total_tokens"], 17);
}

#[tokio::test]
async fn copilot_and_gemini_routes_forward_paths_and_never_the_gateway_bearer() {
    let reply = r#"{"model":"gpt-x","choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
    let (upstream, seen) = mock_provider("application/json", reply).await;
    let (app, db, _tmp) = create_test_app_with(Some("s3cret".into()), true, Some(&upstream));

    // Copilot: gateway token sent as Bearer must not reach the provider.
    let r = Request::builder()
        .method("POST")
        .uri("/copilot/chat/completions")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer s3cret")
        .header("copilot-integration-id", "vscode-chat")
        .body(Body::from(json!({ "model": "gpt-x", "messages": [{ "role": "user", "content": "hi" }] }).to_string()))
        .unwrap();
    let res = app.clone().oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.into_body().collect().await.unwrap().to_bytes(), reply.as_bytes());
    let (uri, headers, _) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(uri, "/chat/completions");
    assert!(headers.get(header::AUTHORIZATION).is_none(), "gateway bearer leaked upstream");
    assert_eq!(headers["copilot-integration-id"], "vscode-chat");
    let ev = wait_for_event(&db, "COPILOT").await;
    assert_eq!(ev["action_details"]["usage"]["total_tokens"], 4);

    // Gemini: path and query (API key) are forwarded as-is; the query is not logged.
    let r = Request::builder()
        .method("POST")
        .uri("/v1beta/models/gemini-test:generateContent?key=AIzaSyClientOwnKey1234567890")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-agenttrace-token", "s3cret")
        .body(Body::from(json!({ "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }] }).to_string()))
        .unwrap();
    let res = app.oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let _ = res.into_body().collect().await.unwrap();
    let (uri, _, _) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(uri, "/v1beta/models/gemini-test:generateContent?key=AIzaSyClientOwnKey1234567890");
    let ev = wait_for_event(&db, "GEMINI").await;
    assert_eq!(ev["action_details"]["model"], "gemini-test");
    assert!(!ev.to_string().contains("AIzaSyClientOwnKey"), "API key logged: {ev}");
}

#[tokio::test]
async fn agent_tools_endpoint_lists_all_tools() {
    let (app, _db, _tmp) = create_test_app(None, true);
    let res = app.oneshot(req("/api/v1/agent/tools", "localhost")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["tools"].as_array().unwrap().len(), 17);
}
