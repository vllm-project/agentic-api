//! Retention ownership across sibling agents and internal tool rounds.
use super::*;
use crate::types::model_capabilities::{ModelCapabilities, ModelOverride};
use crate::types::request_response::ServingHintsBackend;
use crate::types::serving_policy::ServingHintPolicy;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[tokio::test]
async fn retention_owners_distinguish_siblings_and_survive_internal_rounds() {
    for stream in [false, true] {
        for session_id in [None, Some("caller-session")] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (exec, server) = retention_model(requests.clone()).await;
            let mut exec = (*exec).clone();
            exec.model_capabilities = ModelCapabilities::new(BTreeMap::from([(
                "test".into(),
                ModelOverride {
                    serving_hints_backend: Some(ServingHintsBackend::VllmKvHints),
                    serving_hint_policy: Some(ServingHintPolicy::Lifecycle),
                    ..Default::default()
                },
            )]));
            let request = RequestPayload {
                model: "test".into(),
                store: true,
                stream,
                session_id: session_id.map(str::to_owned),
                input: ResponsesInput::Text("Compare proposals retention owners".into()),
                multi_agent: Some(MultiAgentConfig {
                    enabled: true,
                    max_concurrent_subagents: Some(2),
                }),
                ..Default::default()
            };
            let result = tokio::time::timeout(Duration::from_secs(15), response(request, Arc::new(exec))).await;
            server.abort();
            assert_eq!(result.unwrap().status, "completed");
            let requests = requests.lock().unwrap();
            let mut owners = Vec::new();
            for child in ["alpha", "beta"] {
                let rounds: Vec<_> = requests
                    .iter()
                    .filter(|request| {
                        request["input"].as_array().unwrap().last().unwrap()["content"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("You are `/root/{child}`"))
                    })
                    .collect();
                assert_eq!(rounds.len(), 2, "each child resumes after its gateway tool call");
                let owner = rounds[0]["session_id"].as_str().unwrap();
                assert_eq!(rounds[1]["session_id"], owner, "same child must renew the same owner");
                for round in rounds {
                    assert_eq!(round["kv_hints"]["actions"][0]["action_type"], "vllm.set_priority");
                }
                if let Some(explicit) = session_id {
                    assert_eq!(owner, explicit);
                }
                owners.push(owner);
            }
            if session_id.is_none() {
                assert_ne!(
                    owners[0], owners[1],
                    "siblings must not replace each other's retention hold"
                );
            }
        }
    }
}

async fn retention_model(requests: Arc<Mutex<Vec<Value>>>) -> (Arc<ExecutionContext>, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(request): Json<Value>| {
            requests.lock().unwrap().push(request.clone());
            async move {
                let input = request["input"].as_array().unwrap();
                let guidance = input.last().unwrap()["content"].as_str().unwrap();
                let child = ["alpha", "beta"]
                    .into_iter()
                    .find(|name| guidance.contains(&format!("You are `/root/{name}`")));
                let output = if let Some(child) = child {
                    let call_id = format!("list_{child}");
                    if input
                        .iter()
                        .any(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
                    {
                        vec![message(&format!("{child} finished"))]
                    } else {
                        vec![function(&call_id, "list_agents", json!({}))]
                    }
                } else if input
                    .iter()
                    .any(|item| item["type"] == "function_call_output" && item["call_id"] == "spawn_alpha")
                {
                    if input
                        .iter()
                        .filter(|item| {
                            item["content"]
                                .as_str()
                                .is_some_and(|text| text.contains("Message Type: FINAL_ANSWER"))
                        })
                        .count()
                        == 2
                    {
                        vec![message("both children finished")]
                    } else {
                        vec![function(
                            &format!("wait_{}", input.len()),
                            "wait_agent",
                            json!({"timeout_ms":10000}),
                        )]
                    }
                } else {
                    ["alpha", "beta"]
                        .into_iter()
                        .map(|name| {
                            function(
                                &format!("spawn_{name}"),
                                "spawn_agent",
                                json!({"task_name":name,"message":"inspect the agent list","fork_turns":"all"}),
                            )
                        })
                        .collect()
                };
                let payload = json!({"id":"upstream","object":"response","created_at":0,"model":"test",
                "status":"completed","output":output,"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}});
                if request["stream"] == true {
                    ([("content-type", "text/event-stream")], upstream_events(&payload)).into_response()
                } else {
                    Json(payload).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
    let exec = TestContext::new(format!("http://{address}"))
        .handlers(
            ConversationHandler::new(ConversationStore::new(pool.clone())),
            ResponseHandler::new(ResponseStore::new(pool)),
        )
        .build()
        .await;
    (Arc::new(exec), server)
}
