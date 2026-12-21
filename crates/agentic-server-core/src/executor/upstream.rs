use futures::StreamExt;

use crate::executor::accumulator::Validation;
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::inference::direct::{self, DirectInferenceBackend};
use crate::executor::inference::http::{encode_request, with_dynamo_session};
use crate::executor::inference::{fetch_response_json, response_lines, send_request};
use crate::executor::multi_agent::collaboration;
use crate::executor::pipeline::AgentPipeline;
use crate::executor::relay::StreamRelay;
use crate::executor::request::{ExecutionContext, RequestContext};
use crate::executor::response_budget::ExecutorResponseBudget;
use crate::executor::translate::TranslationContext;
use crate::tool::{McpDiscoveryState, ToolRegistry, ToolSearchState};
use crate::types::io::{AllowedTool, InputItem, InputMessage, MultiAgentAction, ToolChoice};
use crate::types::request_response::{ResponsePayload, ServingHintsBackend, UpstreamRequest, UpstreamTool};
use crate::types::serving_policy::{ServingHintPolicy, ServingLifecycleState};
use crate::utils::common::serialized_size_up_to;
use std::sync::Arc;

/// Snapshot tool facts at the orchestration boundary, excluding all execution bindings.
fn translation_context(registry: &ToolRegistry, agent: &AgentPipeline) -> TranslationContext {
    let state = agent.tool_search_state();
    TranslationContext::new(
        registry
            .tool_classifications()
            .map(|(name, kind)| (name.to_owned(), kind))
            .collect(),
        // Deferred functions, namespace members and MCP tools no search has loaded yet.
        registry.withheld_names(),
        state.is_some_and(ToolSearchState::is_active),
    )
    .with_self_namespaced_functions(registry.hosted_deferred_functions())
    .with_collaboration(agent.request.enriched_request.multi_agent_enabled())
    .with_gateway_owned_names(
        registry
            .tool_classifications()
            .filter(|(name, _)| registry.is_gateway_owned_name(name))
            .map(|(name, _)| name.to_owned())
            .collect(),
    )
    .with_file_search_context(&agent.request.enriched_request.input)
    .with_async_tool_names(registry.async_tool_names().map(str::to_owned).collect())
    .with_response_metadata(
        registry.namespace_map().cloned(),
        registry.custom_tool_map().cloned(),
        state
            .filter(|state| state.is_active())
            .map(ToolSearchState::public_response_tools)
            .or_else(|| {
                // Use the resolved declarations, including inherited tools when the client
                // omitted `tools`. Lowering creates separate UpstreamRequest schemas;
                // response metadata sanitization removes private MCP discovery/auth fields.
                agent.request.enriched_request.tools.clone()
            }),
        agent.request.public_tool_choice().cloned(),
    )
    .with_request_fields(&agent.request.original_request)
}

/// Builds the JSON body sent upstream: history inlined, continuation fields removed,
/// and `store: false` preserved when the caller disables storage. The `file_id` references
/// in the input being lowered are resolved here, so the lookup cannot get out of step with
/// the body. `guidance` is appended as the last input item, and `withheld` names the registry
/// whose gateway-executed tools are left out after a `max_tool_calls` refusal; neither
/// changes the persisted request.
///
/// The serialized body must fit the request body limit when it carries resolved file content;
/// the inbound limit alone does not bound it.
///
/// # Errors
/// A missing or unreadable referenced file, unsupported message content, a tool-configuration
/// error, a resolved body over the size limit, or a serialization failure.
pub async fn upstream_request(
    exec_ctx: &ExecutionContext,
    ctx: &RequestContext,
    stream: bool,
    guidance: Option<&InputMessage>,
    withheld: Option<&ToolRegistry>,
) -> ExecutorResult<String> {
    // The split (llm-d) flow lowers here without the executor's preparation or MCP discovery.
    ctx.validate_function_tool_choice(McpDiscoveryState::Discovered)?;
    encode_request(&model_request(exec_ctx, ctx, stream, guidance, withheld, &ctx.response_id).await?)
}

fn apply_serving_policy<'a>(
    exec_ctx: &ExecutionContext,
    ctx: &'a RequestContext,
    request: &mut UpstreamRequest<'a>,
    retention_owner: &'a str,
) {
    if let Some(policy) = exec_ctx
        .model_capabilities
        .for_model(request.model)
        .and_then(|model| model.serving_hint_policy)
    {
        let empty = ServingLifecycleState::default();
        let state = ctx.serving_lifecycle.as_ref().unwrap_or(&empty);
        let offers_tools = request.tools.as_ref().is_some_and(|tools| !tools.is_empty())
            && request.tool_choice.as_ref() != Some(&ToolChoice::None);
        let backend = exec_ctx
            .model_capabilities
            .for_model(request.model)
            .and_then(|model| model.serving_hints_backend);
        // Dynamo needs the priority before generation, when only a forced function is known.
        let decision = if backend == Some(ServingHintsBackend::Dynamo)
            && policy == ServingHintPolicy::HistoryOnly
            && offers_tools
            && let Some(ToolChoice::Function { name, .. }) = &request.tool_choice
        {
            let history = state.tool_retention();
            let timing = history.timing(name.as_str());
            tracing::info!(target: "agentic_api::serving_hints", response_id = %ctx.response_id,
                history_samples = timing.samples, median_ms = timing.median_ms,
                "Dynamo function history");
            history.decision(timing)
        } else {
            state.decision(policy, offers_tools, state.parent_waiting)
        };
        let native_priority = if backend == Some(ServingHintsBackend::Dynamo) {
            request
                .nvext
                .as_ref()
                .and_then(|value| value.agent_hints.as_ref())
                .and_then(|hints| hints.priority)
        } else {
            None
        };
        let explicit = native_priority.or(request.priority);
        // Only gateway-generated, bounded scores are translated. Explicit values
        // already use the selected backend's native scheduling polarity.
        let priority = if matches!(
            backend,
            Some(ServingHintsBackend::Vllm | ServingHintsBackend::VllmKvHints)
        ) {
            -decision.priority
        } else {
            decision.priority
        };
        if explicit.is_none() {
            request.priority = Some(priority);
            if backend == Some(ServingHintsBackend::VllmKvHints) {
                let history =
                    (policy == ServingHintPolicy::HistoryOnly && offers_tools && exec_ctx.direct_inference.is_some())
                        .then(|| state.tool_retention());
                request.apply_vllm_retention_hints(decision, &ctx.response_id, retention_owner, history);
            }
        }
        tracing::info!(target: "agentic_api::serving_hints", response_id = %ctx.response_id,
            policy = ?policy, computed_priority = decision.priority, effective_priority = explicit.unwrap_or(priority),
            expected_wait_ms = decision.expected_tool_wait_ms,
            retention_intent_ms = (backend == Some(ServingHintsBackend::VllmKvHints)).then_some(decision.retention_duration_ms),
            resumed = decision.resumed,
            retention_update_sent = request.kv_hints.is_some() || request.extra.contains_key("kv_hints"),
            "serving decision");
    }
    // Wire projection preserves caller values and applies legacy defaults only when unset.
    request.apply_serving_hints(exec_ctx.model_capabilities.for_model(request.model));
}

async fn model_request<'a>(
    exec_ctx: &ExecutionContext,
    ctx: &'a RequestContext,
    stream: bool,
    guidance: Option<&InputMessage>,
    withheld: Option<&ToolRegistry>,
    retention_owner: &'a str,
) -> ExecutorResult<UpstreamRequest<'a>> {
    let files = exec_ctx.file_handler.resolve(&ctx.enriched_request.input).await?;
    let mut request = ctx.enriched_request.to_upstream_request(stream, &files)?;
    if let Some(registry) = withheld {
        if let Some(tools) = request.tools.as_mut() {
            // Hosted search does not count toward `max_tool_calls`, so it stays available.
            tools.retain(|UpstreamTool::Function(function)| {
                !registry.is_gateway_owned_name(&function.name) || registry.is_hosted_tool_search_name(&function.name)
            });
        }
        request.tools = request.tools.filter(|tools| !tools.is_empty());
    }
    if ctx.enriched_request.multi_agent_enabled() {
        let tools = request.tools.get_or_insert_with(Vec::new);
        for tool in tools.iter() {
            let UpstreamTool::Function(function) = tool;
            if MultiAgentAction::from_tool_name(&function.name).is_some() {
                return Err(ExecutorError::InvalidRequest(format!(
                    "tool name '{}' is reserved for multi-agent collaboration",
                    function.name
                )));
            }
        }
        tools.extend(collaboration::tools());
    }
    if withheld.is_some() {
        keep_offered_tool_choice(&mut request);
    }
    apply_serving_policy(exec_ctx, ctx, &mut request, retention_owner);
    if let Some(guidance) = guidance {
        request.input.to_mut().push(InputItem::Message(guidance.clone()));
    }
    if !files.is_empty() && serialized_size_up_to(&request, exec_ctx.max_request_body_size)?.is_none() {
        return Err(ExecutorError::PayloadTooLarge(format!(
            "resolved file_id references exceed the {}-byte request body limit",
            exec_ctx.max_request_body_size
        )));
    }
    Ok(request)
}

/// Narrows an `allowed_tools` selector to the functions the request still offers once withheld gateway tools are
/// removed: `none` when it allows none of them, and no selector when the request offers no tools.
fn keep_offered_tool_choice(request: &mut UpstreamRequest<'_>) {
    let Some(ToolChoice::AllowedTools { tools: allowed, .. }) = request.tool_choice.as_mut() else {
        return;
    };
    let Some(offered) = request.tools.as_deref() else {
        request.tool_choice = None;
        return;
    };
    allowed.retain(|entry| match entry {
        AllowedTool::Function { name } => offered
            .iter()
            .any(|UpstreamTool::Function(function)| function.name == name.as_str()),
        // Lowering already turned custom, built-in and MCP entries into function entries. An unknown entry type is
        // forwarded as sent, as on the first round; the gateway does not know which tool it names.
        AllowedTool::Custom { .. }
        | AllowedTool::BuiltIn(_)
        | AllowedTool::Mcp { .. }
        | AllowedTool::ImageGeneration
        | AllowedTool::Other(_) => true,
    });
    if allowed.is_empty() {
        request.tool_choice = Some(ToolChoice::None);
    }
}

/// The model request for the pipeline's next round, once its request is prepared. The future borrows the request
/// and guidance, never the pipeline, so it stays `Send`.
fn round_model_request<'a>(
    agent: &'a AgentPipeline,
    exec_ctx: &'a ExecutionContext,
    registry: &'a ToolRegistry,
    stream: bool,
) -> ExecutorResult<impl Future<Output = ExecutorResult<UpstreamRequest<'a>>> + 'a> {
    agent.ensure_request_prepared()?;
    let withheld = agent.builtin_tools_withheld().then_some(registry);
    Ok(model_request(
        exec_ctx,
        &agent.request,
        stream,
        agent.agent_guidance(),
        withheld,
        agent.retention_owner(),
    ))
}

pub(super) async fn fetch_blocking_payload(
    agent: &mut AgentPipeline,
    exec_ctx: &ExecutionContext,
    registry: &ToolRegistry,
    response_budget: Option<&ExecutorResponseBudget>,
) -> ExecutorResult<ResponsePayload> {
    if let Some(backend) = &exec_ctx.direct_inference {
        return fetch_direct_payload(agent, exec_ctx, backend, registry, 0, response_budget).await;
    }
    let request = round_model_request(agent, exec_ctx, registry, false)?.await?;
    let upstream_json = encode_request(&request)?;
    let auth = with_dynamo_session(agent.upstream_headers().cloned(), request.dynamo_session_id)?;
    let (body, _) = fetch_response_json(
        upstream_json,
        &exec_ctx.responses_url(),
        &exec_ctx.client,
        auth.as_deref(),
        exec_ctx.responses_config.max_upstream_json_bytes,
    )
    .await?;
    agent.run_with_json_body(
        &body,
        Validation::Lenient,
        translation_context(registry, agent),
        response_budget.cloned(),
    )
}

/// A complete upstream response, in whichever form the caller received it.
#[derive(Debug, Clone, Copy)]
pub enum UpstreamBody<'a> {
    Json(&'a str),
    /// Frames of a streamed response, already relayed by the caller.
    Sse(&'a str),
}

/// Decodes a complete public body and returns its request context for persistence.
///
/// # Errors
/// Invalid JSON, stream lifecycle, output identity, or tool-call data.
pub async fn decode_upstream(
    ctx: RequestContext,
    body: UpstreamBody<'_>,
) -> ExecutorResult<(ResponsePayload, RequestContext)> {
    let mut agent = AgentPipeline::new(ctx, None, StreamRelay::detached(), None);
    let payload = match body {
        UpstreamBody::Json(body) => {
            agent.run_with_json_body(body, Validation::Strict, TranslationContext::default(), None)?
        }
        UpstreamBody::Sse(body) => {
            let lines = futures::stream::iter(body.lines().map(|line| Ok(line.to_owned())));
            agent
                .run_with_stream_body(
                    lines,
                    Validation::Strict,
                    TranslationContext::default(),
                    &ToolRegistry::default(),
                    0,
                    None,
                )
                .await?
        }
    };
    let (ctx, _) = agent.into_parts();
    Ok((payload, ctx))
}

pub(super) async fn fetch_stream_payload(
    agent: &mut AgentPipeline,
    exec_ctx: &ExecutionContext,
    registry: &ToolRegistry,
    output_offset: usize,
    response_budget: &ExecutorResponseBudget,
) -> ExecutorResult<ResponsePayload> {
    if let Some(backend) = &exec_ctx.direct_inference {
        return fetch_direct_payload(agent, exec_ctx, backend, registry, output_offset, Some(response_budget)).await;
    }
    let request = round_model_request(agent, exec_ctx, registry, true)?.await?;
    let upstream_json = encode_request(&request)?;
    let auth = with_dynamo_session(agent.upstream_headers().cloned(), request.dynamo_session_id)?;
    // Keep sending lazy so the pipeline can cancel header waits at a steering boundary.
    let lines = async_stream::try_stream! {
        let resp = send_request(
            &exec_ctx.client,
            &exec_ctx.responses_url(),
            upstream_json,
            auth.as_deref(),
            exec_ctx.streaming_timeout,
        ).await?;
        let lines = response_lines(resp, exec_ctx.streaming_timeout, exec_ctx.responses_config.max_upstream_sse_line_bytes);
        futures::pin_mut!(lines);
        while let Some(line) = lines.next().await {
            yield line?;
        }
    };
    agent
        .run_with_stream_body(
            lines,
            Validation::Lenient,
            translation_context(registry, agent),
            registry,
            output_offset,
            Some(response_budget.clone()),
        )
        .await
}

async fn fetch_direct_payload(
    agent: &mut AgentPipeline,
    exec_ctx: &ExecutionContext,
    backend: &Arc<dyn DirectInferenceBackend>,
    registry: &ToolRegistry,
    output_offset: usize,
    response_budget: Option<&ExecutorResponseBudget>,
) -> ExecutorResult<ResponsePayload> {
    let request = round_model_request(agent, exec_ctx, registry, true)?.await?;
    let events = direct::call(
        backend,
        request,
        agent.request.response_id.clone(),
        exec_ctx.streaming_timeout,
        exec_ctx.responses_config.max_stream_event_bytes,
    )
    .await?;
    agent
        .run_with_event_body(
            events,
            translation_context(registry, agent),
            registry,
            output_offset,
            response_budget.cloned(),
        )
        .await
}

#[cfg(test)]
pub(super) mod tests {

    use super::*;
    use crate::config::DEFAULT_MAX_RETAINED_RESPONSE_BYTES;
    use crate::events::SseLine;
    use crate::executor::error::ResourceLimit;
    use crate::executor::modes::FileHandler;
    use crate::executor::pipeline::RoundIngestion;
    use crate::executor::relay::RelayLimits;
    use crate::executor::response_budget::test_support::test_budget;
    use crate::storage::create_pool_with_schema;
    use crate::test_support::TestContext;
    use crate::tool::file_search::FileSearchService;
    use crate::types::file_search::FileSearchConfig;
    use crate::types::io::ResponsesInput;
    use crate::types::request_response::RequestPayload;
    use serde_json::Value;

    #[tokio::test]
    async fn agent_guidance_is_last_and_never_mutates_canonical_history() {
        let exec_ctx = execution_context().await;
        let mut ctx = request_context();
        ctx.enriched_request.instructions = Some("caller instructions".into());
        ctx.enriched_request.input = serde_json::from_value(serde_json::json!([
            {"role":"developer","content":"caller developer message"},
            {"role":"user","content":"review"},
            {"role":"assistant","content":"parent delegation history"}
        ]))
        .unwrap();
        let guidance: InputMessage = serde_json::from_value(serde_json::json!({
            "role":"developer","content":"current child ownership"
        }))
        .unwrap();
        let baseline: Value =
            serde_json::from_str(&upstream_request(&exec_ctx, &ctx, false, None, None).await.unwrap()).unwrap();
        for stream in [false, true] {
            let body: Value = serde_json::from_str(
                &upstream_request(&exec_ctx, &ctx, stream, Some(&guidance), None)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(body["instructions"], "caller instructions");
            let items = body["input"].as_array().unwrap();
            assert_eq!(&items[..3], baseline["input"].as_array().unwrap());
            assert_eq!(items.len(), 4);
            assert_eq!(items[3]["role"], "developer");
            assert_eq!(items[3]["content"], "current child ownership");
        }
        let after: Value =
            serde_json::from_str(&upstream_request(&exec_ctx, &ctx, false, None, None).await.unwrap()).unwrap();
        assert_eq!(after, baseline);
        assert!(ctx.new_input_items.is_empty());
    }

    #[test]
    fn translation_snapshot_owns_prepared_availability_after_registry_is_dropped() {
        use crate::tool::{ToolSearchState, ToolType};
        let request: RequestPayload = serde_json::from_value(serde_json::json!({
            "model":"test", "input":"find a tool", "parallel_tool_calls":false,
            "tools":[
                {"type":"tool_search","execution":"client"},
                {"type":"function","name":"hidden","defer_loading":true},
                {"type":"custom","name":"raw_echo"}
            ]
        }))
        .expect("request");
        let mut registry = ToolRegistry::from_tool_types(std::collections::HashMap::from([
            ("tool_search".to_owned(), ToolType::ToolSearch),
            ("raw_echo".to_owned(), ToolType::Custom),
        ]));
        let mut state = ToolSearchState::build(&request).expect("prepared state");
        // The registry takes the prepared catalog, as `build_tool_registry` does.
        let catalog = state.take_catalog().expect("prepared catalog");
        registry.attach_tool_search(catalog, state.synthetic_tool_search().cloned(), false, &[]);
        let agent = AgentPipeline::new(request_context(), Some(state), StreamRelay::detached(), None);
        let context = translation_context(&registry, &agent);
        drop(registry);
        assert_eq!(context.tool_type("raw_echo"), ToolType::Custom);
        assert_eq!(context.tool_type("tool_search"), ToolType::ToolSearch);
        assert_eq!(context.tool_type("unknown"), ToolType::Function);
        let mut pipeline = RoundIngestion::new(Validation::Lenient, context, None);
        let line = format!(
            "data: {}",
            serde_json::json!({
                "type":"response.output_item.added", "output_index":0,
                "item":{"id":"fc_hidden","type":"function_call","call_id":"call_hidden","name":"hidden","arguments":"","status":"in_progress"}
            })
        );
        assert!(matches!(
            pipeline.push(SseLine::parse(&line)),
            Err(ExecutorError::Tool(_))
        ));
    }

    #[tokio::test]
    async fn public_metadata_and_namespace_output_translate_without_the_registry() {
        use crate::tool::{GatewayExecutors, ToolSearchHandler};
        let mut request = request_context();
        request.enriched_request.tools = Some(
            serde_json::from_value(serde_json::json!([
                {"type":"tool_search","execution":"client"},
                {"type":"custom","name":"raw_echo","description":"Original description"},
                {"type":"namespace","name":"travel","tools":[{"type":"function","name":"timezone"}]}
            ]))
            .unwrap(),
        );
        request.enriched_request.parallel_tool_calls = Some(false);
        let state = ToolSearchHandler::prepare_request(&mut request.enriched_request, &[], false).unwrap();
        let mut declarations = request.enriched_request.tool_declarations().unwrap();
        let registry = ToolRegistry::build_with_handlers(&mut declarations, &mut GatewayExecutors::default())
            .await
            .unwrap();
        let mut agent = AgentPipeline::new(request, state, StreamRelay::detached(), None);
        let stream_context = translation_context(&registry, &agent);
        let json_context = translation_context(&registry, &agent);
        drop(registry);

        let mut ingestion = RoundIngestion::new(Validation::Lenient, stream_context, None);
        let created = serde_json::json!({"type":"response.created","response":{
            "id":"upstream","status":"in_progress","tools":[],
            "tool_choice":{"type":"function","name":"raw_echo"}
        }});
        let translated = ingestion.push(SseLine::parse(&format!("data: {created}"))).unwrap();
        let response = &translated.frames[0].wire.rest["response"];
        let public_tools = response["tools"].clone();
        assert!(
            public_tools
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["type"] == "custom" && tool["description"] == "Original description")
        );
        assert!(
            public_tools
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["type"] == "namespace" && tool["name"] == "travel")
        );
        assert_eq!(response["tool_choice"]["type"], "custom");
        let item = serde_json::json!({"id":"fc_1","type":"function_call","call_id":"call_1","name":"agentic_ns__travel__timezone","arguments":"{}","status":"completed"});
        let done = serde_json::json!({"type":"response.output_item.done","output_index":0,"item":item});
        let translated = ingestion.push(SseLine::parse(&format!("data: {done}"))).unwrap();
        assert_eq!(translated.frames[0].wire.rest["item"]["namespace"], "travel");
        assert_eq!(translated.frames[0].wire.rest["item"]["name"], "timezone");
        let stream_payload = ingestion.finish("test", None).unwrap();
        let body = serde_json::json!({"id":"upstream","status":"completed","output":[item]}).to_string();
        let json_payload = agent
            .run_with_json_body(&body, Validation::Lenient, json_context, None)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&stream_payload.output).unwrap(),
            serde_json::to_value(&json_payload.output).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&json_payload.output).unwrap()[0]["namespace"],
            "travel"
        );
        assert_eq!(serde_json::to_value(&stream_payload.tools).unwrap(), public_tools);
        assert_eq!(serde_json::to_value(&json_payload.tools).unwrap(), public_tools);
        assert_eq!(
            serde_json::to_value(&stream_payload.tool_choice).unwrap(),
            serde_json::to_value(&json_payload.tool_choice).unwrap()
        );
    }

    #[tokio::test]
    async fn builtin_tool_declarations_stay_public_in_stream_and_json_metadata() {
        use crate::types::io::ToolChoice;
        let mut request = request_context();
        request.enriched_request.tools = Some(
            serde_json::from_value(serde_json::json!([
                {"type":"web_search_preview"},
                {
                    "type":"function","name":"get_weather","description":"Get the current weather for a city.",
                    "parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}
                }
            ]))
            .unwrap(),
        );
        request.enriched_request.tool_choice = Some(ToolChoice::Required);
        let public_tools = serde_json::to_value(&request.enriched_request.tools).unwrap();
        let registry = ToolRegistry::from_tool_types(std::collections::HashMap::new());
        let mut agent = AgentPipeline::new(request, None, StreamRelay::detached(), None);
        // Preserve an inherited selector before relaxing the inference request.
        assert!(agent.request.original_request.tool_choice.is_none());
        agent.request.relax_tool_choice();
        let stream_context = translation_context(&registry, &agent);
        let json_context = translation_context(&registry, &agent);
        drop(registry);

        // The model server echoes the lowered function schemas it received, and lifecycle
        // snapshots may omit the declaration fields entirely.
        let lowered = serde_json::json!([
            {"type":"function","name":"web_search","parameters":{"type":"object","properties":{"query":{"type":"string"}}}}
        ]);
        let mut ingestion = RoundIngestion::new(Validation::Lenient, stream_context, None);
        for frame in [
            serde_json::json!({"type":"response.created","response":{
                "id":"upstream","status":"in_progress","tools":lowered,"tool_choice":"auto"
            }}),
            serde_json::json!({"type":"response.completed","response":{
                "id":"upstream","status":"completed","output":[]
            }}),
        ] {
            let translated = ingestion.push(SseLine::parse(&format!("data: {frame}"))).unwrap();
            let response = &translated.frames[0].wire.rest["response"];
            assert_eq!(response["tools"], public_tools, "public declarations for {frame}");
            assert_eq!(
                response["tool_choice"],
                serde_json::json!("required"),
                "selector for {frame}"
            );
            assert!(
                !response["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["type"] == "function" && tool["name"] == "web_search"),
                "internal web_search function schema must not reach the client"
            );
        }

        let body = serde_json::json!({"id":"upstream","status":"completed","output":[]}).to_string();
        let json_payload = agent
            .run_with_json_body(&body, Validation::Lenient, json_context, None)
            .unwrap();
        assert_eq!(serde_json::to_value(&json_payload.tools).unwrap(), public_tools);
        assert_eq!(
            serde_json::to_value(&json_payload.tool_choice).unwrap(),
            serde_json::json!("required")
        );
    }

    /// A client declaration set for a gateway code interpreter and a request-scoped MCP
    /// server, with the credentials and the server's discovered tools attached the way
    /// request normalization attaches them before lowering.
    fn code_interpreter_and_mcp_request() -> (RequestContext, Value) {
        use crate::types::io::ToolChoice;
        use crate::types::tools::{McpDiscoveredToolParam, ResponsesTool};
        let mut request = request_context();
        let mut tools: Vec<ResponsesTool> = serde_json::from_value(serde_json::json!([
            {"type":"code_interpreter","container":{"type":"auto"}},
            {
                "type":"mcp","server_label":"weather","server_url":"https://mcp.example.test/mcp",
                "headers":{"Authorization":"Bearer header-secret"},
                "authorization":"field-secret",
                "allowed_tools":["forecast"],"require_approval":"never"
            }
        ]))
        .expect("valid declarations");
        let ResponsesTool::Mcp(mcp) = &mut tools[1] else {
            panic!("the second declaration is an MCP server");
        };
        mcp.discovered_tools.push(
            serde_json::from_value::<McpDiscoveredToolParam>(serde_json::json!({
                "server_label":"weather",
                "tool_name":"forecast",
                "internal_name":"mcp__weather__forecast",
                "tool":{
                    "name":"forecast",
                    "description":"Forecast a city.",
                    "inputSchema":{"type":"object","properties":{"city":{"type":"string"}}}
                }
            }))
            .expect("discovered MCP tool"),
        );
        request.enriched_request.tools = Some(tools);
        request.enriched_request.tool_choice = Some(ToolChoice::Required);
        let public = serde_json::json!([
            {"type":"code_interpreter","container":{"type":"auto"}},
            {
                "type":"mcp","server_label":"weather","server_url":"https://mcp.example.test/mcp",
                "allowed_tools":["forecast"],"require_approval":"never"
            }
        ]);
        (request, public)
    }

    #[tokio::test]
    async fn code_interpreter_and_mcp_declarations_stay_public_without_internal_fields() {
        let exec_ctx = execution_context().await;
        let (request, public_tools) = code_interpreter_and_mcp_request();

        // Inference keeps the lowered function schemas, and never carries request-scoped
        // credentials or the discovered `tools/list` result.
        let upstream: Value = serde_json::from_str(
            &upstream_request(&exec_ctx, &request, false, None, None)
                .await
                .expect("upstream body"),
        )
        .unwrap();
        let upstream_names: Vec<&str> = upstream["tools"]
            .as_array()
            .expect("lowered function schemas")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(upstream_names, ["code_interpreter", "mcp__weather__forecast"]);
        for internal in ["header-secret", "field-secret", "_agentic_discovered_tools"] {
            assert!(
                !upstream.to_string().contains(internal),
                "{internal} must stay out of the upstream request"
            );
        }

        let registry = ToolRegistry::from_tool_types(std::collections::HashMap::new());
        let mut agent = AgentPipeline::new(request, None, StreamRelay::detached(), None);
        let stream_context = translation_context(&registry, &agent);
        let json_context = translation_context(&registry, &agent);
        drop(registry);

        // The model server echoes the lowered schemas it received, and terminal lifecycle
        // snapshots omit the declaration fields entirely.
        let lowered = serde_json::json!([
            {"type":"function","name":"code_interpreter","parameters":{"type":"object"}},
            {"type":"function","name":"mcp__weather__forecast","parameters":{"type":"object"}}
        ]);
        let mut ingestion = RoundIngestion::new(Validation::Lenient, stream_context, None);
        for frame in [
            serde_json::json!({"type":"response.created","response":{
                "id":"upstream","status":"in_progress","tools":lowered,"tool_choice":"auto"
            }}),
            serde_json::json!({"type":"response.completed","response":{
                "id":"upstream","status":"completed","output":[]
            }}),
        ] {
            let translated = ingestion.push(SseLine::parse(&format!("data: {frame}"))).unwrap();
            let response = &translated.frames[0].wire.rest["response"];
            assert_eq!(response["tools"], public_tools, "public declarations for {frame}");
            assert_eq!(
                response["tool_choice"],
                serde_json::json!("required"),
                "selector for {frame}"
            );
            let client_tools = response["tools"].to_string();
            for internal in [
                "header-secret",
                "field-secret",
                "_agentic_discovered_tools",
                "mcp__weather__forecast",
            ] {
                assert!(
                    !client_tools.contains(internal),
                    "{internal} must never reach a client tools value: {frame}"
                );
            }
        }

        let body = serde_json::json!({"id":"upstream","status":"completed","output":[]}).to_string();
        let json_payload = agent
            .run_with_json_body(&body, Validation::Lenient, json_context, None)
            .unwrap();
        assert_eq!(serde_json::to_value(&json_payload.tools).unwrap(), public_tools);
        assert_eq!(
            serde_json::to_value(&json_payload.tool_choice).unwrap(),
            serde_json::json!("required")
        );
    }

    async fn execution_context() -> ExecutionContext {
        TestContext::new("http://localhost:8000").build().await
    }

    pub(in crate::executor) fn request_context() -> RequestContext {
        let request = RequestPayload {
            model: "test".into(),
            input: ResponsesInput::Text("hi".to_owned()),
            stream: true,
            store: false,
            ..Default::default()
        };
        RequestContext {
            serving_lifecycle: None,
            multi_agent_tree: None,
            original_request: request.clone(),
            enriched_request: request,
            new_input_items: Vec::new(),
            response_id: "resp_test".to_owned(),
            conversation_id: None,
            checkpoint: None,
            continuation: None,
        }
    }

    #[test]
    fn executor_response_budget_is_shared_across_rounds() {
        let budget = test_budget();
        budget
            .consume(DEFAULT_MAX_RETAINED_RESPONSE_BYTES / 2)
            .expect("first round should fit");
        budget
            .consume(DEFAULT_MAX_RETAINED_RESPONSE_BYTES / 2)
            .expect("second round should consume the budget");
        let error = budget.consume(1).expect_err("next round must exceed shared budget");
        assert!(matches!(
            error,
            ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::ResponseBudget,
                ..
            }
        ));
    }

    async fn streaming_test_upstream(events: &[Value]) -> (ExecutionContext, tokio::task::JoinHandle<()>) {
        use std::fmt::Write as _;

        let mut body = String::new();
        for event in events {
            write!(&mut body, "data: {event}\n\n").unwrap();
        }
        let app = axum::Router::new().route(
            "/v1/responses",
            axum::routing::post(move || {
                let body = body.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let context = TestContext::new(format!("http://{address}"))
            .client(Arc::new(reqwest::Client::builder().no_proxy().build().unwrap()))
            .build()
            .await;
        (context, server)
    }

    #[tokio::test]
    async fn live_and_collect_only_streams_finalize_the_same_payload() {
        let item = serde_json::json!({"id":"fc_1","type":"function_call","call_id":"call_1","name":"raw_echo","arguments":"{\"input\":\"hello\"}","status":"completed"});
        let events = [
            serde_json::json!({"type":"response.created","response":{"id":"resp_upstream","status":"in_progress"}}),
            serde_json::json!({"type":"response.in_progress","response":{"id":"resp_upstream","status":"in_progress"}}),
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":item}),
            serde_json::json!({"type":"response.completed","response":{"id":"resp_upstream","status":"completed","output":[item],"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}}),
        ];
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let registry = ToolRegistry::from_tool_types(std::collections::HashMap::from([(
            "raw_echo".to_owned(),
            crate::tool::ToolType::Custom,
        )]));
        let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
        let mut live_agent = AgentPipeline::new(
            request_context(),
            None,
            StreamRelay::client(sender, RelayLimits::default()),
            None,
        );
        let live = fetch_stream_payload(&mut live_agent, &exec_ctx, &registry, 0, &test_budget())
            .await
            .unwrap();
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let collected = fetch_stream_payload(&mut agent, &exec_ctx, &registry, 0, &test_budget())
            .await
            .unwrap();
        server.abort();
        let mut live_payload = serde_json::to_value(live).unwrap();
        let mut collected_payload = serde_json::to_value(collected).unwrap();
        live_payload.as_object_mut().unwrap().remove("created_at");
        collected_payload.as_object_mut().unwrap().remove("created_at");
        assert_eq!(live_payload, collected_payload);
        assert_eq!(live_payload["id"], agent.request.response_id);
        assert_eq!(live_payload["usage"]["total_tokens"], 5);
        assert!(!live_agent.relay_mut().has_deferred());
        let mut emitted = String::new();
        while let Ok(event) = receiver.try_recv() {
            let event = event.into_frame();
            emitted.push_str(&event.content);
        }
        assert!(emitted.contains("custom_tool_call"));
        assert!(!emitted.contains("function_call_arguments"));
    }

    #[tokio::test]
    async fn collect_only_streams_enforce_live_translation_errors_and_limits() {
        let added = serde_json::json!({"type":"response.output_item.added","output_index":0,
            "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"raw_echo","arguments":"","status":"in_progress"}});
        let contradiction = vec![
            added.clone(),
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"input\":\"first"}),
            serde_json::json!({"type":"response.output_item.done","output_index":0,
                "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"raw_echo","arguments":"{\"input\":\"different\"}","status":"completed"}}),
        ];
        let mut unnamed = added;
        unnamed["item"].as_object_mut().unwrap().remove("name");
        let oversized = vec![
            unnamed,
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"x".repeat(140 * 1024)}),
            serde_json::json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"x".repeat(140 * 1024)}),
        ];
        let registry = ToolRegistry::from_tool_types(std::collections::HashMap::from([(
            "raw_echo".to_owned(),
            crate::tool::ToolType::Custom,
        )]));
        for (events, expected_error) in [
            (contradiction, "contradicts streamed custom tool input"),
            (oversized, "unnamed function-call SSE exceeded"),
        ] {
            let (exec_ctx, server) = streaming_test_upstream(&events).await;
            let mut errors = Vec::new();
            for emit in [false, true] {
                let (sender, _receiver) = tokio::sync::mpsc::channel(16);
                let relay = if emit {
                    StreamRelay::client(sender, RelayLimits::default())
                } else {
                    StreamRelay::detached()
                };
                let mut agent = AgentPipeline::new(request_context(), None, relay, None);
                let error = fetch_stream_payload(&mut agent, &exec_ctx, &registry, 0, &test_budget())
                    .await
                    .expect_err("translation must reject the stream");
                assert!(error.to_string().contains(expected_error), "{error}");
                errors.push(error.to_string());
            }
            server.abort();
            assert_eq!(errors[0], errors[1]);
        }
    }

    #[tokio::test]
    async fn streamed_response_reader_enforces_the_cumulative_budget() {
        use std::fmt::Write as _;

        let item_id = "msg_1";
        let delta = "x".repeat(300 * 1024);
        let mut response = String::new();
        let events = [
            serde_json::json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": item_id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "status": "in_progress"
                }
            }),
            serde_json::json!({
                "type": "response.content_part.added",
                "output_index": 0,
                "item_id": item_id,
                "content_index": 0,
                "part": {"type": "output_text", "text": ""}
            }),
            serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "item_id": item_id,
                "content_index": 0,
                "delta": delta
            }),
            serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "item_id": item_id,
                "content_index": 0,
                "delta": delta
            }),
        ];
        for event in &events {
            write!(&mut response, "data: {event}\n\n").expect("writing to a String cannot fail");
        }
        let app = axum::Router::new().route(
            "/v1/responses",
            axum::routing::post(move || {
                let response = response.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], response) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind streaming response limit server");
        let address = listener.local_addr().expect("streaming response limit server address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let exec_ctx = TestContext::new(format!("http://{address}"))
            .client(Arc::new(reqwest::Client::builder().no_proxy().build().unwrap()))
            .build()
            .await;
        let budget = ExecutorResponseBudget::with_limit(500 * 1024);

        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let error = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget)
            .await
            .expect_err("cumulative streamed response must be bounded");
        assert!(matches!(
            error,
            ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::ResponseBudget,
                ..
            }
        ));
        server.abort();
    }

    fn synthetic_events(size: usize, chunk: usize) -> (Value, Vec<Value>) {
        let text = "x".repeat(size);
        let part = serde_json::json!({"type": "output_text", "text": text, "annotations": []});
        let item = serde_json::json!({
            "id": "msg_fixture",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [part]
        });
        let response = serde_json::json!({
            "id": "resp_fixture",
            "object": "response",
            "created_at": 1_789_151_000,
            "model": "fixture",
            "status": "completed",
            "output": [item],
            "error": null,
            "incomplete_details": null
        });
        let initial = serde_json::json!({
            "id": "resp_fixture",
            "object": "response",
            "created_at": 1_789_151_000,
            "model": "fixture",
            "status": "in_progress",
            "output": [],
            "error": null,
            "incomplete_details": null
        });
        let mut events = Vec::new();
        events.push(serde_json::json!({"type": "response.created", "response": initial}));
        events.push(serde_json::json!({"type": "response.in_progress", "response": initial}));
        events.push(serde_json::json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "msg_fixture",
                "type": "message",
                "role": "assistant",
                "status": "in_progress",
                "content": []
            }
        }));
        events.push(serde_json::json!({
            "type": "response.content_part.added",
            "output_index": 0,
            "item_id": "msg_fixture",
            "content_index": 0,
            "part": {"type": "output_text", "text": ""}
        }));
        let mut at = 0;
        while at < size {
            let end = (at + chunk).min(size);
            events.push(serde_json::json!({
                "type": "response.output_text.delta",
                "output_index": 0,
                "item_id": "msg_fixture",
                "content_index": 0,
                "delta": &text[at..end]
            }));
            at = end;
        }
        events.push(serde_json::json!({
            "type": "response.output_text.done",
            "output_index": 0,
            "item_id": "msg_fixture",
            "content_index": 0,
            "text": text
        }));
        events.push(serde_json::json!({
            "type": "response.content_part.done",
            "output_index": 0,
            "item_id": "msg_fixture",
            "content_index": 0,
            "part": {"type": "output_text", "text": text, "annotations": []}
        }));
        events.push(serde_json::json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": item
        }));
        events.push(serde_json::json!({
            "type": "response.completed",
            "response": response
        }));
        (response, events)
    }

    #[tokio::test]
    async fn small_and_large_sse_chunking_and_json_produce_identical_retained_bytes() {
        let (json_response, events_1byte) = synthetic_events(8000, 1);
        let (_, events_1024byte) = synthetic_events(8000, 1024);

        // 1. Stream with 1-byte chunks and 1 MiB budget
        // In the original bug (Issue #288), 8000 1-byte chunks failed after 7,655 bytes with a 1 MiB budget
        // because wire bytes charged 1,048,582 bytes. Now it succeeds!
        let budget_1byte = ExecutorResponseBudget::with_limit(1024 * 1024);
        let (exec_ctx, server) = streaming_test_upstream(&events_1byte).await;
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let result_1byte = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget_1byte)
            .await
            .expect("1-byte chunks must succeed under 1 MiB budget");
        server.abort();

        // 2. Stream with 1024-byte chunks
        let budget_1024byte = ExecutorResponseBudget::with_limit(1024 * 1024);
        let (exec_ctx, server) = streaming_test_upstream(&events_1024byte).await;
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let result_1024byte =
            fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget_1024byte)
                .await
                .expect("1024-byte chunks must succeed");
        server.abort();

        // 3. JSON body
        let budget_json = ExecutorResponseBudget::with_limit(1024 * 1024);
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let result_json = agent
            .run_with_json_body(
                &json_response.to_string(),
                Validation::Strict,
                TranslationContext::default(),
                Some(budget_json.clone()),
            )
            .expect("JSON body must succeed");

        // Retained bytes charged MUST be identical across 1-byte chunks, 1024-byte chunks, and JSON!
        assert_eq!(budget_1byte.used(), budget_1024byte.used());
        assert_eq!(budget_1byte.used(), budget_json.used());
        // Verify payload equivalence
        assert_eq!(
            serde_json::to_value(&result_1byte.output).unwrap(),
            serde_json::to_value(&result_1024byte.output).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&result_1byte.output).unwrap(),
            serde_json::to_value(&result_json.output).unwrap()
        );
    }

    #[tokio::test]
    async fn repeated_completion_snapshots_do_not_double_count_retained_bytes() {
        let (json_response, events) = synthetic_events(1000, 100);
        let budget = ExecutorResponseBudget::with_limit(1024 * 1024);
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let result = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget)
            .await
            .unwrap();
        server.abort();

        let budget_json = ExecutorResponseBudget::with_limit(1024 * 1024);
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let _ = agent
            .run_with_json_body(
                &json_response.to_string(),
                Validation::Strict,
                TranslationContext::default(),
                Some(budget_json.clone()),
            )
            .unwrap();

        assert_eq!(budget.used(), budget_json.used());
        assert_eq!(result.output.len(), 1);
    }

    #[tokio::test]
    async fn streaming_response_larger_than_old_stream_event_cap_succeeds_under_default_config() {
        let (_response, events) = synthetic_events(2 * 1024 * 1024, 64 * 1024);
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(128);
        let limits = RelayLimits::with_event_bytes(exec_ctx.responses_config.max_stream_event_bytes);
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::client(sender, limits), None);
        let result = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &test_budget())
            .await
            .expect("2 MiB stream should succeed under default config");
        server.abort();
        assert_eq!(result.output.len(), 1);
        let mut saw_output_item_done = false;
        while let Ok(event) = receiver.try_recv() {
            let event = event.into_frame();
            if event.content.contains("response.output_item.done") {
                saw_output_item_done = true;
            }
        }
        assert!(saw_output_item_done, "stream must emit response.output_item.done");
        let (_, mut accumulator) = agent.into_parts();
        let terminal_chunk = accumulator
            .terminal_response_chunk(&result)
            .expect("terminal response chunk of 2 MiB succeeds under default limit");
        assert!(terminal_chunk.contains("response.completed"));
    }

    #[tokio::test]
    async fn lenient_done_without_output_item_done_reconciles_budget() {
        let text = "x".repeat(5000);
        let events = vec![
            serde_json::json!({
                "type": "response.created",
                "response": {"id": "resp_lenient", "status": "in_progress"}
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "msg_lenient",
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": []
                }
            }),
            serde_json::json!({
                "type": "response.output_text.done",
                "output_index": 0,
                "item_id": "msg_lenient",
                "content_index": 0,
                "text": &text
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp_lenient", "status": "completed", "output": []}
            }),
        ];
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let budget = ExecutorResponseBudget::with_limit(1024 * 1024);
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let result = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget)
            .await
            .expect("lenient stream with done-only text should reconcile and succeed");
        server.abort();
        assert_eq!(result.output.len(), 1);
        assert!(budget.used() >= 5000);
    }

    #[tokio::test]
    async fn lenient_done_without_output_item_done_exceeding_budget_fails_promptly() {
        use crate::executor::error::ResourceLimit;

        let text = "x".repeat(5000);
        // Note: No terminal response.completed. The stream must fail promptly on output_text.done
        // rather than at terminal stream completion.
        let events = vec![
            serde_json::json!({
                "type": "response.created",
                "response": {"id": "resp_lenient", "status": "in_progress"}
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "msg_lenient",
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": []
                }
            }),
            serde_json::json!({
                "type": "response.output_text.done",
                "output_index": 0,
                "item_id": "msg_lenient",
                "content_index": 0,
                "text": &text
            }),
        ];
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let budget = ExecutorResponseBudget::with_limit(4000);
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let error = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget)
            .await
            .expect_err("stream exceeding budget on done payload must fail promptly");
        server.abort();
        assert!(matches!(
            error,
            ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::ResponseBudget,
                max_bytes: 4000,
            }
        ));
    }

    fn two_part_stream_events(deltas: bool) -> Vec<serde_json::Value> {
        let (t0, k0, v0) = if deltas {
            ("response.output_text.delta", "delta", "part 0 text ")
        } else {
            ("response.output_text.done", "text", "part 0 text ")
        };
        let (t1, k1, v1) = if deltas {
            ("response.output_text.delta", "delta", "part 1 text")
        } else {
            ("response.output_text.done", "text", "part 1 text")
        };
        vec![
            serde_json::json!({
                "type": "response.created",
                "response": {"id": "resp_2parts", "status": "in_progress"}
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "msg_2parts",
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": []
                }
            }),
            serde_json::json!({
                "type": t0,
                "output_index": 0,
                "item_id": "msg_2parts",
                "content_index": 0,
                k0: v0
            }),
            serde_json::json!({
                "type": t1,
                "output_index": 0,
                "item_id": "msg_2parts",
                "content_index": 1,
                k1: v1
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp_2parts", "status": "completed", "output": []}
            }),
        ]
    }

    #[tokio::test]
    async fn two_part_done_only_stream_preserves_both_parts() {
        use crate::types::io::OutputItem;

        let events = two_part_stream_events(false);
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let budget = ExecutorResponseBudget::with_limit(1024 * 1024);
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let result = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget)
            .await
            .expect("two-part done-only stream must succeed");
        server.abort();
        assert_eq!(result.output.len(), 1);
        if let OutputItem::Message(msg) = &result.output[0] {
            assert_eq!(msg.content.len(), 2);
            assert_eq!(msg.content[0].text(), "part 0 text ");
            assert_eq!(msg.content[1].text(), "part 1 text");
        } else {
            panic!("expected OutputItem::Message");
        }

        // Equivalent multi-part stream with deltas to assert budget invariance
        let delta_events = two_part_stream_events(true);
        let (exec_ctx_delta, server_delta) = streaming_test_upstream(&delta_events).await;
        let delta_budget = ExecutorResponseBudget::with_limit(1024 * 1024);
        let mut agent_delta = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let result_delta = fetch_stream_payload(
            &mut agent_delta,
            &exec_ctx_delta,
            &ToolRegistry::default(),
            0,
            &delta_budget,
        )
        .await
        .expect("two-part delta stream must succeed");
        server_delta.abort();

        assert_eq!(budget.used(), delta_budget.used());
        assert_eq!(
            serde_json::to_value(&result.output).unwrap(),
            serde_json::to_value(&result_delta.output).unwrap()
        );
    }

    #[tokio::test]
    async fn shared_budget_draws_down_across_stream_rounds() {
        let (_, events) = synthetic_events(400 * 1024, 64 * 1024);
        let budget = ExecutorResponseBudget::with_limit(500 * 1024);

        // Round 1 consumes ~400 KiB
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let _ = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget)
            .await
            .expect("round 1 must fit within budget");
        server.abort();

        // Round 2 tries to consume another ~400 KiB and must exceed the 500 KiB budget
        let (exec_ctx, server) = streaming_test_upstream(&events).await;
        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let error = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &budget)
            .await
            .expect_err("round 2 must exceed shared budget");
        assert!(matches!(
            error,
            ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::ResponseBudget,
                ..
            }
        ));
        server.abort();
    }

    #[tokio::test]
    async fn raw_sse_line_limit_is_enforced() {
        use std::fmt::Write as _;
        let mut response = String::new();
        let huge_line = "x".repeat(1000);
        write!(
            &mut response,
            "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{huge_line}\"}}\n\n"
        )
        .unwrap();

        let app = axum::Router::new().route(
            "/v1/responses",
            axum::routing::post(move || {
                let response = response.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], response) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut exec_ctx = TestContext::new(format!("http://{address}"))
            .client(Arc::new(reqwest::Client::builder().no_proxy().build().unwrap()))
            .build()
            .await;
        exec_ctx.responses_config.max_upstream_sse_line_bytes = 500;

        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let error = fetch_stream_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), 0, &test_budget())
            .await
            .expect_err("line exceeding max_upstream_sse_line_bytes must fail");
        assert!(matches!(
            error,
            ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::UpstreamSseLine,
                ..
            }
        ));
        server.abort();
    }

    #[tokio::test]
    async fn raw_json_body_limit_is_enforced() {
        let app = axum::Router::new().route(
            "/v1/responses",
            axum::routing::post(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    "x".repeat(2000),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let mut exec_ctx = TestContext::new(format!("http://{address}"))
            .client(Arc::new(reqwest::Client::builder().no_proxy().build().unwrap()))
            .build()
            .await;
        exec_ctx.responses_config.max_upstream_json_bytes = 1000;

        let mut agent = AgentPipeline::new(request_context(), None, StreamRelay::detached(), None);
        let error = fetch_blocking_payload(&mut agent, &exec_ctx, &ToolRegistry::default(), None)
            .await
            .expect_err("body exceeding max_upstream_json_bytes must fail");
        assert!(matches!(
            error,
            ExecutorError::ResourceLimitExceeded {
                limit: ResourceLimit::UpstreamJsonBody,
                ..
            }
        ));
        server.abort();
    }

    #[tokio::test]
    async fn resolved_file_content_counts_against_the_serialized_body_limit() {
        let pool = create_pool_with_schema(Some("sqlite::memory:")).await.unwrap();
        let files = tempfile::tempdir().unwrap();
        let config = FileSearchConfig {
            files_storage_dir: Some(files.path().to_owned()),
            ..FileSearchConfig::default()
        };
        let service =
            FileSearchService::new(pool, Arc::new(reqwest::Client::new()), config).expect("file search service");
        let uploaded = service
            .upload_file("notes.txt", "text/plain", "assistants", b"hello".to_vec())
            .await
            .unwrap();

        let mut exec_ctx = execution_context().await;
        exec_ctx.file_handler = FileHandler::new(service);
        let mut ctx = request_context();
        ctx.enriched_request.input = serde_json::from_value(serde_json::json!([
            {"role": "user", "content": [{"type": "input_file", "file_id": uploaded.id}]}
        ]))
        .unwrap();

        exec_ctx.max_request_body_size = usize::MAX;
        upstream_request(&exec_ctx, &ctx, false, None, None)
            .await
            .expect("a body within the limit builds despite resolved content");

        exec_ctx.max_request_body_size = 64;
        let error = upstream_request(&exec_ctx, &ctx, false, None, None)
            .await
            .expect_err("resolved content over the limit must fail");
        assert!(matches!(error, ExecutorError::PayloadTooLarge(_)), "{error:?}");
        assert!(error.to_string().contains("request body limit"), "{error}");
    }
}
