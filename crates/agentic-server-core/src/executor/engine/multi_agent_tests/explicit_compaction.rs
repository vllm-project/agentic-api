//! Automatic and explicit compaction preserve agent state and client-call ownership.
use super::*;
use crate::executor::{pending_calls::CallLedger, rehydrate::rehydrate};
use crate::types::agent_tree::StoredTreeSnapshot;
use crate::utils::common::deserialize_from_value;

fn trigger(previous: Option<&str>, stream: bool) -> RequestPayload {
    RequestPayload {
        model: "test".into(),
        store: true,
        stream,
        previous_response_id: previous.map(str::to_owned),
        input: ResponsesInput::from(vec![InputItem::CompactionTrigger]),
        ..Default::default()
    }
}

async fn stored_tree(previous: &str, exec: &ExecutionContext) -> StoredTreeSnapshot {
    rehydrate(trigger(Some(previous), false), exec, None)
        .await
        .unwrap()
        .multi_agent_tree
        .unwrap()
        .into_snapshot()
}

pub(super) async fn compact_checkpoint(previous: &str, stream: bool, exec: Arc<ExecutionContext>) -> String {
    let before = stored_tree(previous, &exec).await;
    let response = response(trigger(Some(previous), stream), exec.clone()).await;
    assert_eq!(response.status, "completed");
    assert_eq!(response.usage.unwrap().total_tokens, 3, "only one summary inference");
    assert!(matches!(response.output.as_slice(), [OutputItem::Compaction(item)]
        if item.agent.as_ref().unwrap().agent_name == "/root"));
    let after = stored_tree(&response.id, &exec).await;
    assert_eq!(
        serde_json::to_value(&before.client_calls).unwrap(),
        serde_json::to_value(&after.client_calls).unwrap()
    );
    assert_eq!(before.agents.len(), after.agents.len());
    for (mut original, compacted) in before.agents.into_iter().zip(after.agents) {
        if original.identity.is_root() {
            let suffix = &original.history[CallLedger::scan(&original.history).unwrap().resolved_prefix_len()..];
            assert_eq!(
                serde_json::to_value(suffix).unwrap(),
                serde_json::to_value(&compacted.history[compacted.history.len() - suffix.len()..]).unwrap()
            );
            assert!(
                compacted
                    .history
                    .iter()
                    .any(|item| matches!(item, InputItem::Compaction(_)))
            );
            original.history.clone_from(&compacted.history);
        }
        assert_eq!(
            serde_json::to_value(original).unwrap(),
            serde_json::to_value(compacted).unwrap(),
            "only the root's resolved history may change"
        );
    }
    response.id
}

#[tokio::test]
async fn explicit_compaction_initializes_a_tree_without_running_agents() {
    for stream in [false, true] {
        let (exec, server) = setup().await;
        let mut request = trigger(None, stream);
        request.multi_agent = Some(MultiAgentConfig {
            enabled: true,
            max_concurrent_subagents: Some(3),
        });
        request.input = serde_json::from_value(json!([
            {"type":"message","role":"user","content":"remember this context"},
            {"type":"compaction_trigger"}
        ]))
        .unwrap();
        (request.temperature, request.top_p) = (Some(0.3), Some(0.5));
        let compacted = response(request, exec.clone()).await;
        assert_eq!(compacted.usage.unwrap().total_tokens, 3);
        let fields = serde_json::to_value(&compacted.standard_fields).unwrap();
        assert_eq!(fields["temperature"], 0.6);
        assert_eq!(fields["top_p"], 1.0, "the summary ran without the request's value");
        assert!(matches!(compacted.output.as_slice(), [OutputItem::Compaction(item)]
            if item.agent.as_ref().unwrap().agent_name == "/root"));
        let tree = stored_tree(&compacted.id, &exec).await;
        assert_eq!(tree.agents.len(), 1);
        assert_eq!(tree.agents[0].rounds, 0);
        assert!(tree.agents[0].history.iter().all(|item| !item.is_compaction_trigger()));
        server.abort();
    }
}

#[tokio::test]
async fn explicit_compaction_rejects_empty_root_context() {
    let (exec, server) = setup().await;
    let mut request = trigger(None, false);
    request.multi_agent = Some(MultiAgentConfig {
        enabled: true,
        max_concurrent_subagents: Some(3),
    });
    assert!(matches!(
        ExecuteRequest::new(request, exec).run().await,
        Err(ExecutorError::InvalidRequest(_))
    ));
    server.abort();
}

#[tokio::test]
async fn automatic_compaction_is_attributed_and_usage_is_counted_once() {
    let (exec, server) = setup().await;
    for (store, stream) in [(true, false), (true, true), (false, false), (false, true)] {
        let request = RequestPayload {
            model: "test".into(),
            store,
            stream,
            input: ResponsesInput::Text("simple compaction test".into()),
            multi_agent: Some(MultiAgentConfig {
                enabled: true,
                max_concurrent_subagents: Some(3),
            }),
            context_management: Some(vec![ContextManagement {
                type_: "compaction".into(),
                compact_threshold: Some(1),
            }]),
            temperature: Some(0.3),
            ..Default::default()
        };
        let result = tokio::time::timeout(Duration::from_secs(10), response(request.clone(), exec.clone())).await;
        let result = result.unwrap();
        assert_eq!(result.usage.unwrap().total_tokens, 6);
        let temperature = result.standard_fields.sampling.temperature;
        assert_eq!(temperature, Some(0.7), "the answer's, not its summary's");
        assert!(matches!(result.output.first(), Some(OutputItem::Compaction(item))
        if item.agent.as_ref().is_some_and(|agent| agent.agent_name == "/root")));
        assert_eq!(result.output.len(), 2);
        if !store {
            let mut history = request.input.clone().into_canonical_items();
            history.extend(result.output.into_iter().map(Into::into));
            let mut continuation = request;
            continuation.input = deserialize_from_value(serde_json::to_value(history).unwrap()).unwrap();
            let ctx = rehydrate(continuation, &exec, None).await.unwrap();
            assert!(ctx.multi_agent_tree.is_none());
            assert!(ctx.enriched_request.input.contains_compaction());
            assert!(
                exec.resp_handler
                    .get_snapshot("default_tenant", &result.id)
                    .await
                    .is_err()
            );
        }
    }
    server.abort();
}
