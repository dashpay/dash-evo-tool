//! Exercise password discovery against an HTTP peer with an isolated XDG tool cache.

#![cfg(all(feature = "cli", feature = "mcp", target_os = "linux"))]

use std::sync::{Arc, Mutex};

use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use tokio::process::Command;

#[tokio::test]
async fn password_input_requires_the_connected_tools_schema() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let endpoint = Router::new().route(
        "/mcp",
        post(move |Json(message): Json<Value>| {
            let events = recorded.clone();
            async move {
                let method = message["method"].as_str().unwrap();
                events.lock().unwrap().push(method.to_owned());
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": message["params"]["protocolVersion"],
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fixture", "version": "1"}
                    }),
                    "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
                    "tools/list" => json!({"tools": [
                        {"name": "accepts_password", "inputSchema": {"type": "object",
                            "properties": {"password": {"type": "string"}}}},
                        {"name": "no_password", "inputSchema": {"type": "object"}},
                        {"name": "forbids_password", "inputSchema": {"type": "object",
                            "properties": {"password": false}}}
                    ]}),
                    "tools/call" => {
                        assert_eq!(message["params"]["name"], "accepts_password");
                        assert!(message["params"]["arguments"]["password"].is_string());
                        json!({"content": []})
                    }
                    _ => panic!("unexpected MCP method {method}"),
                };
                Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}))
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, endpoint).into_future());

    let isolated = tempfile::tempdir().unwrap();
    let cli = || {
        events.lock().unwrap().clear();
        let mut command = Command::new(env!("CARGO_BIN_EXE_det-cli"));
        command
            .current_dir(isolated.path())
            .env("XDG_CACHE_HOME", isolated.path())
            .env("DASH_EVO_DATA_DIR", isolated.path())
            .env("MCP_API_KEY", rand::random::<u64>().to_string())
            .env("RUST_LOG", "off")
            .args(["--addr", &addr]);
        command
    };

    let cache_dir = isolated.path().join("det-cli");
    std::fs::create_dir(&cache_dir).unwrap();
    for tool in ["unknown-tool", "no-password", "forbids-password"] {
        if tool == "no-password" {
            // A different endpoint previously advertised this tool with a password.
            let cached = json!({"version": env!("CARGO_PKG_VERSION"), "tools": [{
                "name": "no_password", "inputSchema": {"type": "object", "properties": {
                    "password": {"type": "string"}, "mnemonic": {"type": "string"}
                }}
            }, {
                "name": "accepts_password", "inputSchema": {"type": "object"}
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
        assert!(error.contains("does not take a password"), "{error}");
        assert_eq!(
            *events.lock().unwrap(),
            ["initialize", "notifications/initialized", "tools/list"]
        );
    }

    let input = tempfile::NamedTempFile::new_in(&isolated).unwrap();
    std::fs::write(input.path(), rand::random::<u64>().to_string()).unwrap();
    let result = cli()
        .args(["accepts-password", "--password-file"])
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
        *events.lock().unwrap(),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/call"
        ]
    );
}
