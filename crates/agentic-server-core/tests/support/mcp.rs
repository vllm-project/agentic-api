//! A local MCP server that keeps the calls it runs.
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// A stateless MCP server that keeps the calls it ran, as `[tool, arguments]`.
pub struct Records {
    pub url: String,
    calls: Arc<Mutex<Vec<Value>>>,
}

impl Records {
    pub async fn spawn(tools: &[&str]) -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let ran = Arc::clone(&calls);
        let schema = json!({"type": "object", "properties": {}});
        let tools: Vec<_> = tools
            .iter()
            .map(|name| json!({"name": name, "inputSchema": schema}))
            .collect();
        let app = Router::new().route(
            "/mcp",
            post(move |axum::Json(request): axum::Json<Value>| {
                let (ran, tools) = (Arc::clone(&ran), tools.clone());
                async move {
                    let id = request["id"].clone();
                    if id.is_null() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                            "serverInfo": {"name": "records", "version": "0"}}),
                        "tools/list" => json!({"tools": tools}),
                        "tools/call" => {
                            let params = &request["params"];
                            ran.lock().await.push(json!([params["name"], params["arguments"]]));
                            let text = format!("done: {}", params["arguments"]["record"]);
                            json!({"content": [{"type": "text", "text": text}], "isError": false})
                        }
                        other => panic!("unexpected MCP operation {other}"),
                    };
                    axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, calls }
    }

    pub async fn calls(&self) -> Vec<Value> {
        self.calls.lock().await.clone()
    }

    pub fn tool(&self, label: &str, require_approval: &Value) -> Value {
        json!({"type": "mcp", "server_label": label, "server_url": self.url, "require_approval": require_approval})
    }
}
