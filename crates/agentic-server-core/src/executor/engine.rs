//! Stateful conversation executor.
//!
//! Exposes each step of the conversation pipeline as a public function so consumers
//! can compose them directly (e.g. as Praxis filters). [`ExecuteRequest`] is the
//! entry point.

mod agent_turn;
mod background;
mod execute;
mod multi_agent;
mod non_generating;
pub(crate) mod retained;
mod streaming;
mod usage;

#[cfg(test)]
pub(crate) use multi_agent::tests::upstream_events;

use crate::executor::inference::UpstreamHeaders;
pub use execute::ExecuteRequest;
pub use non_generating::NonGeneratingTurn;
pub use retained::PreparedRetainedResponse;
use usage::accumulate_usage;

use std::mem;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
use either::Either;

use super::compaction::summarize_items;
use super::gateway::emit_response_start_events;
#[cfg(test)]
use crate::config::DEFAULT_MAX_RETAINED_RESPONSE_BYTES;
use crate::executor::background::BackgroundRun;
use crate::executor::error::ExecutorResult;
use crate::executor::persist::{TurnOutput, persist};
use crate::executor::pipeline::AgentPipeline;
use crate::executor::relay::StreamRelay;
use crate::executor::request::{ExecutionContext, RequestContext};
use crate::executor::response_budget::ExecutorResponseBudget;
#[cfg(test)]
use crate::executor::response_budget::test_support::test_budget;
use crate::executor::telemetry::Api;
use crate::executor::telemetry::metrics::RoundCounter;
use crate::executor::telemetry::stages::CompactionTrigger;
use crate::tool::{McpDiscoveryState, ToolSearchMetadata, ToolSearchState};
use crate::types::agent_sessions::SessionTurnIdentity;
#[cfg(test)]
use crate::types::io::ResponsesInput;
use crate::types::io::{OutputItem, ResponseUsage};
#[cfg(test)]
use crate::types::request_response::RequestPayload;
use crate::types::request_response::{IncompleteDetails, ResponsePayload};
#[cfg(test)]
use agent_turn::build_tool_registry;
use agent_turn::{AgentTurn, RoundDecision, RoundResult};
use multi_agent::MultiAgentRun;

pub use crate::executor::inference::BoxStream;

pub(super) const MAX_GATEWAY_TOOL_ROUNDS: NonZeroUsize = NonZeroUsize::new(10).unwrap();

async fn run_until_gateway_tools_complete(
    agent: &mut AgentPipeline,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<(ResponsePayload, Option<ToolSearchMetadata>)> {
    if agent.request.original_request.input.has_compaction_trigger() {
        let tool_search_metadata = agent.take_tool_search_metadata();
        let payload = run_compaction_trigger(agent, exec_ctx).await?;
        let relay = agent.relay_mut();
        emit_response_start_events(&payload, relay).await?;
        relay.present_compaction(&payload.output[0], 0).await?;
        return Ok((payload, tool_search_metadata));
    }
    Box::pin(EngineOrchestration::new(agent, exec_ctx).await?.run()).await
}

/// Response-level orchestration. Owns the shared retained-byte budget and
/// response assembly, and advances per-agent execution through typed outcomes.
/// Owns either one agent turn or the tree coordinator. Both use the same
/// pipeline ingestion, delivery, and outer persistence boundary.
enum EngineOrchestration<'a> {
    Single(Box<SingleAgentRun<'a>>),
    Multi {
        coordinator: Box<MultiAgentRun>,
        pipeline: &'a mut AgentPipeline,
        exec_ctx: &'a ExecutionContext,
    },
}

impl<'a> EngineOrchestration<'a> {
    async fn new(agent: &'a mut AgentPipeline, exec_ctx: &'a ExecutionContext) -> ExecutorResult<Self> {
        if agent.request.enriched_request.multi_agent_enabled() {
            let coordinator = Box::new(MultiAgentRun::new(agent, exec_ctx).await?);
            Ok(Self::Multi {
                coordinator,
                pipeline: agent,
                exec_ctx,
            })
        } else {
            Ok(Self::Single(Box::new(SingleAgentRun::new(agent, exec_ctx).await?)))
        }
    }

    async fn run(self) -> ExecutorResult<(ResponsePayload, Option<ToolSearchMetadata>)> {
        match self {
            Self::Single(run) => run.run().await,
            Self::Multi {
                coordinator,
                pipeline,
                exec_ctx,
            } => Box::pin(coordinator.run(pipeline, exec_ctx))
                .await
                .map(|payload| (payload, None)),
        }
    }
}

struct SingleAgentRun<'a> {
    root: AgentTurn<'a>,
    response_budget: ExecutorResponseBudget,
    output: Vec<OutputItem>,
    usage: Option<ResponseUsage>,
    rounds: RoundCounter,
}

impl<'a> SingleAgentRun<'a> {
    async fn new(agent: &'a mut AgentPipeline, exec_ctx: &'a ExecutionContext) -> ExecutorResult<Self> {
        let response_budget = ExecutorResponseBudget::with_limit(exec_ctx.responses_config.max_retained_bytes);
        let root = AgentTurn::new(agent, exec_ctx, &response_budget, MAX_GATEWAY_TOOL_ROUNDS, None).await?;
        root.pipeline
            .request
            .validate_function_tool_choice(McpDiscoveryState::Discovered)?;
        let output = root
            .registry
            .mcp_list_tool_items()
            .cloned()
            .map(OutputItem::McpListTools)
            .collect();
        Ok(Self {
            root,
            response_budget,
            output,
            usage: None,
            rounds: exec_ctx.metrics.rounds(Api::Responses),
        })
    }

    async fn run(mut self) -> ExecutorResult<(ResponsePayload, Option<ToolSearchMetadata>)> {
        let approved = self
            .root
            .run_approved_calls(self.output.len(), &self.response_budget)
            .await?;
        self.output.extend(approved);
        loop {
            self.rounds.begin_round();
            let RoundResult { mut payload, decision } =
                self.root.run_round(self.output.len(), &self.response_budget).await?;
            accumulate_usage(&mut self.usage, payload.usage.take());
            match decision {
                RoundDecision::Continue => {
                    self.output.append(&mut payload.output);
                    continue;
                }
                RoundDecision::Incomplete(reason) => {
                    "incomplete".clone_into(&mut payload.status);
                    payload.incomplete_details = Some(IncompleteDetails { reason: Some(reason) });
                    self.output.append(&mut payload.output);
                }
                RoundDecision::Done if payload.status == "completed" => {
                    let final_output = std::mem::take(&mut payload.output);
                    let output_offset = self.output.len() + final_output.len();
                    let compaction = self.root.compact_after_turn(&final_output, output_offset).await?;
                    self.output.extend(final_output);
                    if let Some((item, usage)) = compaction {
                        self.output.push(item);
                        accumulate_usage(&mut self.usage, Some(usage));
                    }
                }
                RoundDecision::Done | RoundDecision::RequiresClientAction | RoundDecision::UpstreamTerminal => {
                    self.output.append(&mut payload.output);
                }
            }
            finalize_loop(&mut payload, self.output, self.usage, &self.root.pipeline.request);
            return Ok((payload, self.root.pipeline.take_tool_search_metadata()));
        }
    }
}

/// Codex CLI remote-compaction V2: the client appends a `compaction_trigger`
/// item to the input and expects the server to run its own summarization turn
/// and stream back exactly one `compaction` output item plus `response.completed`.
/// The trigger never reaches the upstream model; the summary inference is a
/// normal blocking call against the same backend as standalone compaction.
async fn run_compaction_trigger(
    agent: &mut AgentPipeline,
    exec_ctx: &ExecutionContext,
) -> ExecutorResult<ResponsePayload> {
    let model = agent.request.enriched_request.model.clone();
    let instructions = agent.request.enriched_request.instructions.clone();
    let (compaction, inference) = if agent.request.enriched_request.multi_agent_enabled() {
        MultiAgentRun::compact_root(agent, exec_ctx).await?
    } else {
        let auth = agent.upstream_headers().cloned();
        let ctx = &mut agent.request;
        // As with automatic compaction, the compaction item carries its window, and the turn keeps the items it was sent.
        let input = std::mem::take(&mut ctx.enriched_request.input);
        let window = summarize_items(
            &ctx.enriched_request,
            input,
            exec_ctx,
            auth,
            CompactionTrigger::InputItem,
        )
        .await?;
        window.into_carrying_item()?
    };
    let ctx = &mut agent.request;
    let mut payload = ctx.response_shell(model, "completed");
    payload.output = vec![OutputItem::Compaction(compaction)];
    payload.usage = Some(inference.usage);
    payload.instructions = instructions;
    payload.service_tier = inference.service_tier;
    ctx.inject_ids(&mut payload);
    // The summary ran without this request's sampling values, so they do not stand in for unreported ones.
    payload.standard_fields.sampling = inference.sampling;
    Ok(payload)
}

/// Move accumulated output/usage onto the terminating round's payload and
/// inject the response/conversation IDs. The payload's `model`/`created_at`/
/// `status` from the latest inference turn are preserved.
fn finalize_loop(
    payload: &mut ResponsePayload,
    combined_output: Vec<crate::types::io::OutputItem>,
    combined_usage: Option<ResponseUsage>,
    ctx: &RequestContext,
) {
    payload.output = combined_output;
    payload.usage = combined_usage;
    ctx.inject_ids(payload);
}

/// Shared inference, ingestion, and tool loop. Keep the pipeline until its owner persists the turn,
/// including tool failures collected during execution.
pub(super) async fn execute_prepared(
    ctx: RequestContext,
    tool_search_state: Option<ToolSearchState>,
    exec_ctx: &ExecutionContext,
    auth: Option<Arc<UpstreamHeaders>>,
    relay: StreamRelay,
    cancellation: Option<CancellationToken>,
) -> ExecutorResult<(AgentPipeline, ResponsePayload, Option<ToolSearchMetadata>)> {
    let mut pipeline = AgentPipeline::new(ctx, tool_search_state, relay, auth);
    if let Some(cancellation) = cancellation {
        pipeline.set_cancellation_token(cancellation);
    }
    let (payload, metadata) = Box::pin(run_until_gateway_tools_complete(&mut pipeline, exec_ctx)).await?;
    Ok((pipeline, payload, metadata))
}

/// What a turn run to its terminal payload is stored as.
pub(super) enum TurnTarget<'a> {
    Response,
    /// A background turn keeps its admission identity and completes the row its job owns instead of inserting one.
    Background(&'a BackgroundRun),
    AgentSession(&'a SessionTurnIdentity, CancellationToken),
}

/// Run a turn to its terminal payload, delivering its events to `relay`, and persist it as `target`.
async fn run_blocking(
    ctx: RequestContext,
    tool_search_state: Option<ToolSearchState>,
    exec_ctx: &ExecutionContext,
    auth: Option<Arc<UpstreamHeaders>>,
    relay: StreamRelay,
    target: TurnTarget<'_>,
) -> ExecutorResult<ResponsePayload> {
    let cancellation = match &target {
        TurnTarget::AgentSession(_, cancellation) => Some(cancellation.clone()),
        _ => None,
    };
    let (mut pipeline, mut payload, tool_search_metadata) =
        execute_prepared(ctx, tool_search_state, exec_ctx, auth, relay, cancellation).await?;
    let failures = mem::take(&mut pipeline.tool_failures);
    let (ctx, _) = pipeline.into_parts();

    let output = match target {
        TurnTarget::Background(run) => {
            run.apply(&mut payload);
            TurnOutput::Background(&payload, run)
        }
        TurnTarget::Response => TurnOutput::Response(&payload),
        TurnTarget::AgentSession(identity, _) => TurnOutput::AgentSession(&payload, identity, &failures),
    };
    Box::pin(persist(ctx, output, tool_search_metadata, exec_ctx)).await?;

    Ok(payload)
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::executor::modes::ResponseHandler;
    use crate::storage::{ResponseStore, create_pool_with_schema};
    use crate::test_support::TestContext;
    use crate::tool::{GatewayExecutorRegistration, McpDiscoveredHandler, McpHandler};
    use crate::types::io::{InOutItem, InputItem};
    use crate::types::tools::{McpDiscoveredToolParam, ResponsesTool};
    use futures::StreamExt;
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[test]
    fn usage_accumulation_preserves_missing_and_explicit_zero_usage() {
        let mut total = None;
        accumulate_usage(&mut total, None);
        assert!(total.is_none());

        accumulate_usage(&mut total, Some(ResponseUsage::default()));
        assert_eq!(total.as_ref().map(|usage| usage.total_tokens), Some(0));

        let first = ResponseUsage {
            input_tokens: 10,
            output_tokens: 4,
            total_tokens: 14,
            ..Default::default()
        };
        accumulate_usage(&mut total, Some(first));
        accumulate_usage(&mut total, None);
        assert_eq!(
            serde_json::to_value(total).unwrap(),
            serde_json::to_value(first).unwrap()
        );

        let second = ResponseUsage {
            input_tokens: 6,
            output_tokens: 3,
            total_tokens: 9,
            ..Default::default()
        };
        accumulate_usage(&mut total, Some(second));
        let total = total.unwrap();
        assert_eq!(total.input_tokens, 16);
        assert_eq!(total.output_tokens, 7);
        assert_eq!(total.total_tokens, 23);
    }

    fn summary_upstream_response() -> serde_json::Value {
        serde_json::json!({
            "id": "resp_upstream",
            "object": "response",
            "created_at": 0,
            "model": "test-model",
            "service_tier": "default",
            "temperature": 0.6,
            "status": "completed",
            "output": [{
                "id": "msg_upstream",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": "durable summary",
                    "annotations": []
                }]
            }],
            "usage": {
                "input_tokens": 12,
                "output_tokens": 3,
                "total_tokens": 15
            },
            "incomplete_details": null,
            "error": null,
            "previous_response_id": null,
            "conversation_id": null,
            "instructions": null
        })
    }

    async fn trigger_execution_context(
        captured: Arc<Mutex<Option<serde_json::Value>>>,
    ) -> (ExecutionContext, tokio::task::JoinHandle<()>) {
        let captured_for_route = Arc::clone(&captured);
        let app = axum::Router::new().route(
            "/v1/responses",
            axum::routing::post(move |body: axum::body::Bytes| async move {
                let value =
                    serde_json::from_slice::<serde_json::Value>(&body).expect("captured upstream body must be JSON");
                *captured_for_route.lock().await = Some(value);
                axum::Json(summary_upstream_response())
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock inference server");
        let address = listener.local_addr().expect("mock server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let exec_ctx = TestContext::new(format!("http://{address}")).build().await;
        (exec_ctx, server)
    }

    async fn streaming_execution_context() -> (ExecutionContext, tokio::task::JoinHandle<()>) {
        const UPSTREAM_SSE: &str = concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_upstream\",\"status\":\"in_progress\"}}\n\n",
            "data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_upstream\",\"status\":\"in_progress\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_upstream\",\"status\":\"completed\",\"usage\":null}}\n\n",
            "data: [DONE]\n\n",
        );
        let app = axum::Router::new()
            .route(
                "/v1/responses",
                axum::routing::post(|_body: axum::body::Bytes| async {
                    ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], UPSTREAM_SSE)
                }),
            )
            // Read the oversized test request before replying, allowing JSON framing
            // above the response budget without relying on an early HTTP response.
            .layer(axum::extract::DefaultBodyLimit::max(
                DEFAULT_MAX_RETAINED_RESPONSE_BYTES + 64 * 1024,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind streaming mock inference server");
        let address = listener.local_addr().expect("mock server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let exec_ctx = TestContext::new(format!("http://{address}")).build().await;
        (exec_ctx, server)
    }

    #[tokio::test]
    async fn mcp_discovery_uses_the_request_wide_response_budget() {
        let payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "store": false,
            "input": "test input",
            "tools": [{"type": "mcp", "server_label": "large-server"}]
        }))
        .expect("valid request");
        let request = RequestContext {
            multi_agent_tree: None,
            original_request: payload.clone(),
            enriched_request: payload,
            new_input_items: Vec::new(),
            response_id: "resp_test".to_owned(),
            tenant_id: "default_tenant".to_owned(),
            conversation_id: None,
            checkpoint: None,
            continuation: None,
            approved_mcp_calls: None,
        };
        let mut exec_ctx = TestContext::new("http://127.0.0.1:1").build().await;
        exec_ctx.gateway_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "large-server".to_owned(),
            handlers: vec![McpDiscoveredHandler {
                param: McpDiscoveredToolParam {
                    server_label: "large-server".to_owned(),
                    tool_name: "large-tool".to_owned(),
                    internal_name: "mcp__large_server__large_tool".to_owned(),
                    tool: serde_json::from_value(serde_json::json!({
                        "name": "large-tool",
                        "description": "x".repeat(1_024),
                        "inputSchema": {"type": "object"}
                    }))
                    .expect("valid MCP tool"),
                },
                handler: Arc::new(McpHandler::discovered_tool_spec_only()),
            }],
        });
        let response_budget = test_budget();
        response_budget
            .consume(DEFAULT_MAX_RETAINED_RESPONSE_BYTES - 512)
            .expect("reserve most of the response budget");

        let mut request = AgentPipeline::new(request, None, StreamRelay::detached(), None);
        let error = build_tool_registry(&mut request, &exec_ctx, &response_budget, None)
            .await
            .expect_err("MCP discovery must share the request-wide response budget");

        assert!(matches!(
            error,
            crate::executor::error::ExecutorError::ResourceLimitExceeded {
                limit: crate::executor::error::ResourceLimit::ResponseBudget,
                ..
            } | crate::executor::error::ExecutorError::StreamError(_)
        ));
    }

    #[tokio::test]
    async fn each_mcp_discovery_acquires_and_releases_one_shared_materialization_permit() {
        let mcp_payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "store": false,
            "input": "test input",
            "tools": [
                {"type": "mcp", "server_label": "counter"},
                {"type": "mcp", "server_label": "search"}
            ]
        }))
        .expect("valid MCP request");
        let mcp_request = RequestContext {
            multi_agent_tree: None,
            original_request: mcp_payload.clone(),
            enriched_request: mcp_payload,
            new_input_items: Vec::new(),
            response_id: "resp_mcp".to_owned(),
            tenant_id: "default_tenant".to_owned(),
            conversation_id: None,
            checkpoint: None,
            continuation: None,
            approved_mcp_calls: None,
        };
        let plain_payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "store": false,
            "input": "test input"
        }))
        .expect("valid request without tools");
        let plain_request = RequestContext {
            multi_agent_tree: None,
            original_request: plain_payload.clone(),
            enriched_request: plain_payload,
            new_input_items: Vec::new(),
            response_id: "resp_plain".to_owned(),
            tenant_id: "default_tenant".to_owned(),
            conversation_id: None,
            checkpoint: None,
            continuation: None,
            approved_mcp_calls: None,
        };
        let mut exec_ctx = TestContext::new("http://127.0.0.1:1").build().await;
        exec_ctx.gateway_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "counter".to_owned(),
            handlers: vec![McpDiscoveredHandler {
                param: McpDiscoveredToolParam {
                    server_label: "counter".to_owned(),
                    tool_name: "read".to_owned(),
                    internal_name: "mcp__counter__read".to_owned(),
                    tool: serde_json::from_value(serde_json::json!({
                        "name": "read",
                        "inputSchema": {"type": "object"}
                    }))
                    .expect("valid MCP tool"),
                },
                handler: Arc::new(McpHandler::discovered_tool_spec_only()),
            }],
        });
        exec_ctx.gateway_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "search".to_owned(),
            handlers: vec![McpDiscoveredHandler {
                param: McpDiscoveredToolParam {
                    server_label: "search".to_owned(),
                    tool_name: "query".to_owned(),
                    internal_name: "mcp__search__query".to_owned(),
                    tool: serde_json::from_value(serde_json::json!({
                        "name": "query",
                        "inputSchema": {"type": "object"}
                    }))
                    .expect("valid MCP tool"),
                },
                handler: Arc::new(McpHandler::discovered_tool_spec_only()),
            }],
        });
        let mut held_permits = Vec::new();
        for _ in 0..crate::executor::gateway::MAX_CONCURRENT_MATERIALIZATIONS {
            held_permits.push(exec_ctx.gateway_scheduler_policy.acquire_materialization_permit().await);
        }

        let plain_budget = test_budget();
        let mut plain_request = AgentPipeline::new(plain_request, None, StreamRelay::detached(), None);
        let mut plain_build = Box::pin(build_tool_registry(&mut plain_request, &exec_ctx, &plain_budget, None));
        assert!(matches!(
            futures::poll!(plain_build.as_mut()),
            std::task::Poll::Ready(Ok(_))
        ));
        drop(plain_build);

        let mcp_budget = test_budget();
        let mut mcp_request = AgentPipeline::new(mcp_request, None, StreamRelay::detached(), None);
        let mut mcp_build = Box::pin(build_tool_registry(&mut mcp_request, &exec_ctx, &mcp_budget, None));
        assert!(futures::poll!(mcp_build.as_mut()).is_pending());

        drop(held_permits.pop());
        mcp_build
            .await
            .expect("sequential MCP discoveries should reuse the released shared permit");
    }

    /// The registry is built from the converted declarations; what discovery
    /// found must still reach the request's own `mcp` declaration, where the
    /// upstream request and storage read it.
    #[tokio::test]
    async fn the_registry_build_records_discovered_mcp_tools_into_the_request() {
        let payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "store": false,
            "input": "test input",
            "tools": [
                {"type": "function", "name": "echo"},
                {"type": "mcp", "server_label": "counter"}
            ]
        }))
        .expect("valid MCP request");
        let request = RequestContext {
            multi_agent_tree: None,
            original_request: payload.clone(),
            enriched_request: payload,
            new_input_items: Vec::new(),
            response_id: "resp_discovery".to_owned(),
            tenant_id: "default_tenant".to_owned(),
            conversation_id: None,
            checkpoint: None,
            continuation: None,
            approved_mcp_calls: None,
        };
        let mut exec_ctx = TestContext::new("http://127.0.0.1:1").build().await;
        exec_ctx.gateway_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "counter".to_owned(),
            handlers: vec![McpDiscoveredHandler {
                param: McpDiscoveredToolParam {
                    server_label: "counter".to_owned(),
                    tool_name: "read".to_owned(),
                    internal_name: "mcp__counter__read".to_owned(),
                    tool: serde_json::from_value(serde_json::json!({
                        "name": "read",
                        "inputSchema": {"type": "object"}
                    }))
                    .expect("valid MCP tool"),
                },
                handler: Arc::new(McpHandler::discovered_tool_spec_only()),
            }],
        });

        let mut agent = AgentPipeline::new(request, None, StreamRelay::detached(), None);
        let registry = build_tool_registry(&mut agent, &exec_ctx, &test_budget(), None)
            .await
            .expect("registry with a discovered MCP tool");
        assert!(registry.lookup("mcp__counter__read").is_some());

        let tools = agent.request.enriched_request.tools.as_deref().expect("declared tools");
        let ResponsesTool::Mcp(declared) = &tools[1] else {
            panic!("expected the mcp wire declaration, got {tools:?}");
        };
        assert_eq!(declared.discovered_tools.len(), 1);
        assert_eq!(declared.discovered_tools[0].internal_name, "mcp__counter__read");
        assert!(matches!(
            &tools[0],
            ResponsesTool::Function(function) if function.name.as_str() == "echo"
        ));
    }

    #[tokio::test]
    async fn compaction_trigger_returns_single_compaction_item_without_upstream_trigger() {
        let captured = Arc::new(Mutex::new(None));
        let (exec_ctx, server) = trigger_execution_context(Arc::clone(&captured)).await;

        let payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "service_tier": "priority",
            "temperature": 0.3,
            "top_p": 0.5,
            "prompt_cache_retention": "24h",
            "stream": false,
            "store": false,
            "input": [
                {"role": "user", "content": "remember banana"},
                {"type": "compaction_trigger"}
            ]
        }))
        .expect("valid trigger request");
        let Either::Left(response) = ExecuteRequest::new(payload, Arc::new(exec_ctx))
            .run()
            .await
            .expect("trigger request succeeds")
        else {
            panic!("non-streaming trigger request must return a payload");
        };

        assert_eq!(response.service_tier.as_deref(), Some("default"));
        let sampling = response.standard_fields.sampling;
        assert_eq!((sampling.temperature, sampling.top_p), (Some(0.6), None));
        assert_eq!(response.status, "completed");
        assert_eq!(response.output.len(), 1);
        let OutputItem::Compaction(item) = &response.output[0] else {
            panic!("expected exactly one compaction output item");
        };
        // As with automatic compaction, the item carries its window: the kept user message and the summary.
        let window = item.carried_window().expect("the compaction carries its window");
        assert!(matches!(window.first(), Some(InputItem::Message(message)) if message.role == "user"));
        assert!(
            matches!(window.last(), Some(InputItem::Compaction(summary)) if summary.encrypted_content == "durable summary")
        );
        assert!(item.id.as_deref().is_some_and(|id| id.starts_with("cmp_")));
        assert_eq!(response.usage.as_ref().map(|usage| usage.total_tokens), Some(15));

        let upstream = captured.lock().await.take().expect("summary inference ran");
        assert_eq!(upstream["service_tier"], "priority");
        assert_eq!(upstream["prompt_cache_retention"], "24h");
        assert!(upstream.get("temperature").is_none() && upstream.get("top_p").is_none());
        assert!(
            !upstream.to_string().contains("compaction_trigger"),
            "trigger must never reach the upstream model"
        );
        assert!(upstream.to_string().contains("CONTEXT CHECKPOINT COMPACTION"));
        server.abort();
    }

    #[tokio::test]
    async fn prompt_cache_options_survive_compaction_trigger_json_and_sse() {
        for stream in [false, true] {
            let captured = Arc::new(Mutex::new(None));
            let (mut exec, server) = trigger_execution_context(Arc::clone(&captured)).await;
            exec.responses_config.prompt_cache_options_supported = true;
            let options = serde_json::json!({"mode":"explicit","ttl":"30m"});
            let request = serde_json::from_value(serde_json::json!({
                "model":"test-model", "store":false, "stream":stream, "prompt_cache_options":options, "cache_salt":"tenant-a",
                "input":[{"role":"user","content":"remember context"},{"type":"compaction_trigger"}]
            }))
            .unwrap();
            match ExecuteRequest::new(request, Arc::new(exec)).run().await.unwrap() {
                Either::Left(response) => assert_eq!(response.status, "completed"),
                Either::Right(events) => {
                    let events: Vec<_> = events.collect().await;
                    assert!(events.iter().any(|event| event.contains("response.completed")));
                }
            }
            let captured = captured.lock().await;
            let upstream = captured.as_ref().unwrap();
            assert_eq!(upstream["prompt_cache_options"], options);
            assert_eq!(upstream["cache_salt"], "tenant-a");
            server.abort();
        }
    }

    #[tokio::test]
    async fn compaction_trigger_persists_checkpoint_only_as_output() {
        let captured = Arc::new(Mutex::new(None));
        let (mut exec_ctx, server) = trigger_execution_context(Arc::clone(&captured)).await;
        let pool = create_pool_with_schema(Some("sqlite::memory:"))
            .await
            .expect("create response store");
        let response_store = ResponseStore::new(pool);
        exec_ctx.resp_handler = ResponseHandler::new(response_store.clone());

        let payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "store": true,
            "input": [
                {"role": "user", "content": "remember banana"},
                {"type": "compaction_trigger"}
            ]
        }))
        .expect("valid trigger request");
        let Either::Left(response) = ExecuteRequest::new(payload, Arc::new(exec_ctx))
            .run()
            .await
            .expect("trigger request succeeds")
        else {
            panic!("non-streaming trigger request must return a payload");
        };

        let (_, history) = response_store
            .rehydrate("default_tenant", &response.id)
            .await
            .expect("compaction trigger response rehydrates");
        assert_eq!(history.len(), 2);
        assert!(matches!(history[0], InOutItem::Input(InputItem::Message(_))));
        assert!(matches!(history[1], InOutItem::Output(OutputItem::Compaction(_))));

        let model_input = ResponsesInput::from(InOutItem::into_input_items(history));
        let serialized = serde_json::to_value(model_input.model_input()).expect("model input serializes");
        assert_eq!(serialized.as_array().map(Vec::len), Some(2));
        assert_eq!(serialized[0]["content"][0]["text"], "remember banana");
        assert_eq!(serialized[1]["role"], "assistant");
        assert_eq!(serialized[1]["content"][0]["text"], "durable summary");
        server.abort();
    }

    async fn streaming_response(
        payload: RequestPayload,
        exec_ctx: Arc<ExecutionContext>,
    ) -> (ResponsePayload, Vec<serde_json::Value>) {
        match ExecuteRequest::new(payload, exec_ctx)
            .run()
            .await
            .expect("request succeeds")
        {
            Either::Left(_) => panic!("streaming request must return a stream"),
            Either::Right(stream) => {
                let events = stream
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .flat_map(|chunk| {
                        chunk
                            .lines()
                            .filter_map(|line| line.strip_prefix("data: "))
                            .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>();
                let response = events
                    .iter()
                    .find_map(|event| {
                        (event["type"] == "response.completed")
                            .then(|| serde_json::from_value(event["response"].clone()).ok())
                            .flatten()
                    })
                    .expect("stream contains a completed response");
                (response, events)
            }
        }
    }

    #[tokio::test]
    async fn oversized_terminal_response_is_not_persisted() {
        let (mut exec_ctx, server) = streaming_execution_context().await;
        exec_ctx.responses_config.max_retained_bytes = 512 * 1024;
        exec_ctx.responses_config.max_stream_event_bytes = 512 * 1024;
        let pool = create_pool_with_schema(Some("sqlite::memory:"))
            .await
            .expect("create response store");
        let response_store = ResponseStore::new(pool);
        exec_ctx.resp_handler = ResponseHandler::new(response_store.clone());

        let payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "stream": true,
            "store": true,
            "input": "short input",
            "instructions": "x".repeat(DEFAULT_MAX_RETAINED_RESPONSE_BYTES),
        }))
        .expect("valid oversized request");
        let Either::Right(stream) = ExecuteRequest::new(payload, Arc::new(exec_ctx))
            .run()
            .await
            .expect("request setup succeeds")
        else {
            panic!("streaming request must return a stream");
        };

        let events = stream
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|chunk| {
                chunk
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let response_id = events
            .iter()
            .find(|event| event["type"] == "response.created")
            .and_then(|event| event["response"]["id"].as_str())
            .expect("created event has response ID");

        assert!(events.iter().all(|event| event["type"] != "response.completed"));
        assert!(events.iter().any(|event| {
            event["type"] == "error"
                && event["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("stream event exceeded"))
        }));
        assert!(
            response_store
                .get("default_tenant", response_id)
                .await
                .expect_err("oversized terminal response must not be persisted")
                .is_not_found()
        );
        server.abort();
    }

    fn mcp_list_tools_lifecycle_event_count(events: &[serde_json::Value]) -> usize {
        events
            .iter()
            .filter(|event| {
                event["type"]
                    .as_str()
                    .is_some_and(|event_type| event_type.starts_with("response.mcp_list_tools."))
                    || event["item"]["type"] == "mcp_list_tools"
            })
            .count()
    }

    #[tokio::test]
    async fn streaming_previous_response_continuation_emits_mcp_list_tools_only_once() {
        let (mut exec_ctx, server) = streaming_execution_context().await;
        let pool = create_pool_with_schema(Some("sqlite::memory:"))
            .await
            .expect("create response store");
        exec_ctx.resp_handler = ResponseHandler::new(ResponseStore::new(pool));
        exec_ctx.gateway_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "counter".to_owned(),
            handlers: vec![McpDiscoveredHandler {
                param: McpDiscoveredToolParam {
                    server_label: "counter".to_owned(),
                    tool_name: "read".to_owned(),
                    internal_name: "mcp__counter__read".to_owned(),
                    tool: serde_json::from_value(serde_json::json!({
                        "name": "read",
                        "description": "Read the counter",
                        "inputSchema": {"type": "object"}
                    }))
                    .expect("valid MCP tool"),
                },
                handler: Arc::new(McpHandler::discovered_tool_spec_only()),
            }],
        });
        let exec_ctx = Arc::new(exec_ctx);

        let first_request: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "stream": true,
            "store": true,
            "input": "first turn",
            "tools": [{
                "type": "mcp",
                "server_label": "counter",
                "allowed_tools": ["read"],
                "require_approval": "never"
            }]
        }))
        .expect("valid first request");
        let (first_response, first_events) = streaming_response(first_request, Arc::clone(&exec_ctx)).await;
        assert_eq!(
            first_response
                .output
                .iter()
                .filter(|item| matches!(item, OutputItem::McpListTools(_)))
                .count(),
            1
        );
        assert_eq!(mcp_list_tools_lifecycle_event_count(&first_events), 4);

        let second_request: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "stream": true,
            "store": true,
            "input": "second turn",
            "previous_response_id": first_response.id,
            "tools": [{
                "type": "mcp",
                "server_label": "counter",
                "allowed_tools": ["read"],
                "require_approval": "never"
            }]
        }))
        .expect("valid continuation request");
        let (second_response, second_events) = streaming_response(second_request, exec_ctx).await;
        assert!(
            second_response
                .output
                .iter()
                .all(|item| !matches!(item, OutputItem::McpListTools(_)))
        );
        assert_eq!(mcp_list_tools_lifecycle_event_count(&second_events), 0);

        server.abort();
    }

    #[tokio::test]
    async fn compaction_trigger_streams_one_compaction_item_then_completed() {
        let captured = Arc::new(Mutex::new(None));
        let (exec_ctx, server) = trigger_execution_context(Arc::clone(&captured)).await;

        let payload: RequestPayload = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "service_tier": "priority",
            "temperature": 0.3,
            "top_p": 0.5,
            "prompt_cache_retention": "24h",
            "stream": true,
            "store": false,
            "input": [
                {"role": "user", "content": "remember banana"},
                {"type": "compaction_trigger"}
            ]
        }))
        .expect("valid trigger request");
        let Either::Right(stream) = ExecuteRequest::new(payload, Arc::new(exec_ctx))
            .run()
            .await
            .expect("trigger request succeeds")
        else {
            panic!("streaming trigger request must return a stream");
        };

        let chunks: Vec<String> = stream.collect().await;
        let mut event_types = Vec::new();
        let mut compaction_done_count = 0;
        for chunk in chunks {
            let body = chunk.strip_suffix("\n\n").expect("SSE frame terminator");
            let data = body
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .expect("SSE data line");
            let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
                continue; // terminal [DONE] marker
            };
            let event_type = event["type"].as_str().expect("event type");
            event_types.push(event_type.to_owned());
            if matches!(event_type, "response.created" | "response.in_progress") {
                assert_eq!(event["response"]["output"], serde_json::json!([]));
                assert!(event["response"]["usage"].is_null());
            }
            if event_type == "response.completed" {
                assert_eq!(event["response"]["service_tier"], "default");
            }
            if event.get("response").is_some() {
                assert_eq!(event["response"]["temperature"], 0.6, "{event_type}");
                assert_eq!(event["response"]["top_p"], 1.0, "{event_type}");
            }
            if event_type == "response.output_item.done" && event["item"]["type"] == "compaction" {
                compaction_done_count += 1;
                let carried: serde_json::Value =
                    serde_json::from_str(event["item"]["encrypted_content"].as_str().unwrap()).unwrap();
                assert_eq!(carried["summary"], "durable summary");
            }
        }

        assert_eq!(
            event_types,
            [
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.output_item.done",
                "response.completed",
            ]
        );
        assert_eq!(compaction_done_count, 1);
        assert_eq!(captured.lock().await.as_ref().unwrap()["prompt_cache_retention"], "24h");
        assert_eq!(
            captured.lock().await.as_ref().expect("summary inference ran")["service_tier"],
            "priority"
        );
        assert!(
            !captured
                .lock()
                .await
                .take()
                .expect("summary inference ran")
                .to_string()
                .contains("compaction_trigger")
        );
        server.abort();
    }
}
