//! Retention ownership across sibling agents and internal tool rounds.
use super::*;
use crate::types::model_capabilities::{ModelCapabilities, ModelOverride};
use crate::types::request_response::ServingHintsBackend;
use crate::types::serving_policy::ServingHintPolicy;
use std::collections::BTreeMap;

#[tokio::test]
async fn retention_owners_distinguish_siblings_and_survive_internal_rounds() {
    for stream in [false, true] {
        for session_id in [None, Some("caller-session")] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (exec, server) = setup_with_compaction_gate(None, false, None, Some(requests.clone())).await;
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
