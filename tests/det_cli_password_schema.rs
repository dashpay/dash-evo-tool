//! Exercise password discovery against an HTTP peer with an isolated XDG tool cache.

#![cfg(all(feature = "cli", feature = "mcp", target_os = "linux"))]

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use serde_json::{Value, json};
use tokio::process::Command;

const FIXTURE_SESSION: &str = "fixture-session";

struct ObservedRequest {
    method: String,
    session: Option<String>,
}

fn observed_methods(events: &Mutex<Vec<ObservedRequest>>) -> Vec<String> {
    events
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.method.clone())
        .collect()
}

async fn start_endpoint(expire_session: bool) -> (String, Arc<Mutex<Vec<ObservedRequest>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let endpoint = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(message): Json<Value>| {
            let events = recorded.clone();
            async move {
                let method = message["method"].as_str().unwrap();
                let session = headers
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok());
                events.lock().unwrap().push(ObservedRequest {
                    method: method.to_owned(),
                    session: session.map(str::to_owned),
                });
                if expire_session
                    && matches!(method, "tools/list" | "tools/call")
                    && session != Some(FIXTURE_SESSION)
                {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": message["params"]["protocolVersion"],
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fixture", "version": "1"}
                    }),
                    "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                    "tools/list" => json!({"tools": [
                        {"name": "accepts_password", "inputSchema": {"type": "object",
                            "properties": {"password": {"type": "string"}, "mnemonic": {"type": "string"}}}},
                        {"name": "no_password", "inputSchema": {"type": "object"}},
                        {"name": "forbids_password", "inputSchema": {"type": "object",
                            "properties": {"password": false}}},
                        {"name": "forbids_mnemonic", "inputSchema": {"type": "object",
                            "properties": {"password": true, "mnemonic": false}}}
                    ]}),
                    "tools/call" => {
                        if expire_session {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        assert_eq!(message["params"]["name"], "accepts_password");
                        assert!(message["params"]["arguments"]["password"].is_string());
                        assert!(message["params"]["arguments"]["mnemonic"].is_string());
                        json!({"content": []})
                    }
                    _ => panic!("unexpected MCP method {method}"),
                };
                let response = Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
                if expire_session && method == "initialize" {
                    ([("mcp-session-id", FIXTURE_SESSION)], response).into_response()
                } else {
                    response.into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, endpoint).into_future());

    (addr, events)
}

fn cli(addr: &str, directory: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_det-cli"));
    command
        .current_dir(directory)
        .env("XDG_CACHE_HOME", directory)
        .env("DASH_EVO_DATA_DIR", directory)
        .env("MCP_API_KEY", rand::random::<u64>().to_string())
        .env("RUST_LOG", "off")
        .args(["--addr", addr]);
    command
}

#[tokio::test]
async fn password_input_requires_the_connected_tools_schema() {
    let (addr, events) = start_endpoint(false).await;
    let isolated = tempfile::tempdir().unwrap();
    let cli = || {
        events.lock().unwrap().clear();
        cli(&addr, isolated.path())
    };
    let invalid = cli()
        .args([
            "unknown-tool",
            "--password-stdin",
            "--mnemonic-file",
            "unavailable-secret-source",
            "mnemonic=invalid",
        ])
        .output()
        .await
        .unwrap();
    assert!(!invalid.status.success());
    assert!(events.lock().unwrap().is_empty());

    let cache_dir = isolated.path().join("det-cli");
    std::fs::create_dir(&cache_dir).unwrap();
    for (tool, expected) in [
        ("unknown-tool", "Unknown tool 'unknown-tool'"),
        ("no-password", "does not take a password"),
        ("forbids-password", "does not take a password"),
        ("forbids-mnemonic", "does not take a recovery phrase"),
    ] {
        if tool == "no-password" {
            // A different endpoint previously advertised this tool with a password.
            let cached = json!({"version": env!("CARGO_PKG_VERSION"), "tools": [{
                "name": "no_password", "inputSchema": {"type": "object", "properties": {
                    "password": {"type": "string"}, "mnemonic": {"type": "string"}
                }}
            }]});
            std::fs::write(cache_dir.join("tools.json"), cached.to_string()).unwrap();
            let help = cli().args([tool, "--help"]).output().await.unwrap();
            assert!(help.status.success());
            assert!(String::from_utf8_lossy(&help.stdout).contains("--password-stdin"));
            assert!(events.lock().unwrap().is_empty());
        }
        let result = cli()
            .args([
                tool,
                "--mnemonic-file",
                "unavailable-secret-source",
                "--password-stdin",
            ])
            .output()
            .await
            .unwrap();
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(!result.status.success());
        assert!(error.contains(expected), "{error}");
        assert_eq!(
            observed_methods(&events),
            ["initialize", "notifications/initialized", "tools/list"]
        );
    }
}

#[tokio::test]
async fn cached_schema_refuses_a_mnemonic_before_opening_its_source() {
    let (addr, events) = start_endpoint(false).await;
    let isolated = tempfile::tempdir().unwrap();
    let cache_dir = isolated.path().join("det-cli");
    std::fs::create_dir(&cache_dir).unwrap();
    let cached = json!({"version": env!("CARGO_PKG_VERSION"), "tools": [{
        "name": "forbids_mnemonic",
        "inputSchema": {"type": "object", "properties": {"mnemonic": false}}
    }]});
    std::fs::write(cache_dir.join("tools.json"), cached.to_string()).unwrap();

    for flags in [
        &["--mnemonic-stdin"][..],
        &["--mnemonic-file", "unavailable-secret-source"][..],
    ] {
        let result = cli(&addr, isolated.path())
            .arg("forbids-mnemonic")
            .args(flags)
            .output()
            .await
            .unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains("does not take a recovery phrase"), "{error}");
        assert!(events.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn combined_secret_sources_use_the_same_live_tool_schema() {
    let (addr, events) = start_endpoint(false).await;
    let isolated = tempfile::tempdir().unwrap();
    let cache_dir = isolated.path().join("det-cli");
    std::fs::create_dir(&cache_dir).unwrap();
    let cached = json!({"version": env!("CARGO_PKG_VERSION"), "tools": [{
        "name": "accepts_password", "inputSchema": {"type":"object"}
    }]});
    std::fs::write(cache_dir.join("tools.json"), cached.to_string()).unwrap();
    let input = tempfile::NamedTempFile::new_in(&isolated).unwrap();
    std::fs::write(input.path(), rand::random::<u64>().to_string()).unwrap();
    let result = cli(&addr, isolated.path())
        .args(["accepts-password", "--password-file"])
        .arg(input.path())
        .arg("--mnemonic-file")
        .arg(input.path())
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        observed_methods(&events),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );
}

#[tokio::test]
async fn password_call_ends_when_its_verified_session_expires() {
    let (addr, events) = start_endpoint(true).await;
    let isolated = tempfile::tempdir().unwrap();
    let input = tempfile::NamedTempFile::new_in(&isolated).unwrap();
    std::fs::write(input.path(), rand::random::<u64>().to_string()).unwrap();
    let result = cli(&addr, isolated.path())
        .args(["accepts-password", "--password-file"])
        .arg(input.path())
        .output()
        .await
        .unwrap();
    assert!(!result.status.success());
    assert_eq!(
        observed_methods(&events),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );

    for request in events.lock().unwrap().iter() {
        if matches!(request.method.as_str(), "tools/list" | "tools/call") {
            assert_eq!(request.session.as_deref(), Some(FIXTURE_SESSION));
        }
    }

    events.lock().unwrap().clear();
    let ordinary_result = cli(&addr, isolated.path())
        .arg("no-password")
        .output()
        .await
        .unwrap();
    assert!(!ordinary_result.status.success());
    assert_eq!(
        observed_methods(&events),
        [
            "initialize",
            "notifications/initialized",
            "tools/call",
            "initialize",
            "notifications/initialized",
            "tools/call"
        ]
    );
}
