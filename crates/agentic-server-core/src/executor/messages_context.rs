//! Per-request context for the Anthropic Messages gateway tool loops.
//!
//! The shared decoder validates one typed request from a single JSON tree. The
//! raw projection retains exact extension shapes for pass-through and tool-loop
//! normalization; the typed view owns admission, fingerprints, and durable history.
//! After admission, only immutable routing fields remain in the typed loop view.

mod continuation;
mod registry;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::messages_connector::{ConnectorMode, normalize_replayed_mcp};
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::messages_request::{ServerToolBudgets, normalize_native_server_tools};
use crate::executor::messages_server_tools::NativeServerTools;
use crate::executor::messages_server_tools::replay::replay_server_tool_blocks;
use crate::executor::messages_server_tools::sealing::MessagesResultKey;
use crate::executor::messages_threads::{MessagesThreadTurn, ThreadRetention};
use crate::tool::ToolRegistry;
use crate::types::messages::parameters::McpServer;
use crate::types::messages::request::MessagesToolDeclarations;
use crate::types::messages::tool_call::MessagesToolCall;
use crate::types::messages::{
    GatewayToolMap, GatewayToolResult, MessagesRequest, MessagesToolChoice, ToolParam, UpstreamServerTools,
    has_gateway_tool,
};
use crate::utils::common::serialize_to_string;

/// A typed Messages request paired with its lossless raw projection.
///
/// Private fields make independently pairing typed data and raw data
/// impossible through the public API. The handler uses the typed view for
/// routing, then consumes this value to build a [`MessagesRequestContext`] only
/// when the request needs the gateway tool loop.
pub struct ParsedMessagesRequest {
    pub(super) typed: MessagesRequest,
    pub(super) raw: Value,
}

impl std::fmt::Debug for ParsedMessagesRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedMessagesRequest")
            .field("model", &self.typed.model)
            .field("stream", &self.typed.stream)
            .finish_non_exhaustive()
    }
}

impl ParsedMessagesRequest {
    /// Decode the body once, deriving the typed view from the retained tree.
    ///
    /// # Errors
    /// Returns [`ExecutorError::JsonError`] if `body` is not a well-formed
    /// Messages request.
    pub fn parse(body: &[u8]) -> ExecutorResult<Self> {
        let raw = serde_json::from_slice(body).map_err(ExecutorError::JsonError)?;
        let typed = MessagesRequest::deserialize(&raw).map_err(ExecutorError::JsonError)?;
        Ok(Self { typed, raw })
    }

    /// Parse requests handled by the gateway; preserve the transparent proxy
    /// contract for requests without threads or gateway-executed tools.
    ///
    /// # Errors
    /// Returns the parse error if a thread or gateway-tool request fails validation.
    pub fn parse_for_gateway(
        body: &[u8],
        gateway_map: &GatewayToolMap,
        upstream: &UpstreamServerTools,
    ) -> ExecutorResult<Option<Self>> {
        let Ok(raw) = serde_json::from_slice::<Value>(body) else {
            return Ok(None);
        };
        match MessagesRequest::deserialize(&raw) {
            Ok(typed) => {
                let parsed = Self { typed, raw };
                Ok((parsed.is_thread()
                    || has_gateway_tool(parsed.tools(), gateway_map, upstream)
                    || ConnectorMode::from_declarations(
                        parsed.tools(),
                        parsed.typed.mcp_servers.as_deref(),
                        &parsed.raw,
                    ) != ConnectorMode::Passthrough)
                    .then_some(parsed))
            }
            Err(error) => {
                let declares_connector = ConnectorMode::from_raw(&raw) != ConnectorMode::Passthrough;
                let declares_gateway_tool = MessagesToolDeclarations::deserialize(&raw).is_ok_and(|request| {
                    request.thread.is_some() || has_gateway_tool(request.tools.as_ref(), gateway_map, upstream)
                });
                if declares_connector || declares_gateway_tool {
                    Err(ExecutorError::JsonError(error))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Whether this request uses the locally implemented thread protocol.
    #[must_use]
    pub fn is_thread(&self) -> bool {
        self.typed.thread.is_some()
    }

    /// Refresh only the fields changed by typed thread admission. Other provider
    /// parameters keep their original raw representation for upstream forwarding.
    pub(super) fn project_thread_history(&mut self) -> ExecutorResult<()> {
        let object = self
            .raw
            .as_object_mut()
            .ok_or_else(|| ExecutorError::InvalidRequest("expected Messages object".to_owned()))?;
        object.remove("thread");
        object.insert("messages".to_owned(), serde_json::to_value(&self.typed.messages)?);
        if let Some(system) = self.typed.system.as_ref() {
            object.insert("system".to_owned(), serde_json::to_value(system)?);
        } else {
            object.remove("system");
        }
        if let Some(tools) = self.typed.tools.as_ref() {
            object.insert("tools".to_owned(), serde_json::to_value(tools)?);
        } else {
            object.remove("tools");
        }
        Ok(())
    }

    /// The tools declared by the client, before upstream normalization.
    #[must_use]
    pub fn tools(&self) -> Option<&Vec<ToolParam>> {
        self.typed.tools.as_ref()
    }

    /// Whether the client requested a streaming response.
    #[must_use]
    pub fn stream(&self) -> bool {
        self.typed.stream
    }
}

#[derive(Debug)]
struct MessagesTypedState {
    model: String,
    tools: Option<Vec<ToolParam>>,
    stream: bool,
    mcp_servers: Option<Vec<McpServer>>,
}

impl From<MessagesRequest> for MessagesTypedState {
    fn from(request: MessagesRequest) -> Self {
        let MessagesRequest {
            model,
            tools,
            stream,
            mcp_servers,
            ..
        } = request;
        Self {
            model,
            tools: tools.into_option(),
            stream,
            mcp_servers,
        }
    }
}

/// One `/v1/messages` request, in both the typed and raw views the gateway tool
/// loops need. See the module docs for why both exist.
pub struct MessagesRequestContext {
    pub(super) thread: Option<MessagesThreadTurn>,
    /// The only typed request fields needed after routing.
    typed: MessagesTypedState,
    /// Current upstream selection policy; updated together with `raw`.
    tool_choice: Option<MessagesToolChoice>,
    /// The upstream body. Mutated by the loops; the source of truth for
    /// `messages` and `system`.
    raw: Value,
    /// Request-wide native server-tool budgets, derived while normalizing `raw`.
    budgets: ServerToolBudgets,
    /// The native server tools the client declared, whose calls it is shown.
    native: NativeServerTools,
    pending_mcp: Vec<MessagesToolCall>,
}

/// Whether `text` mentions `url` as a whole URL rather than as the prefix of a
/// longer one: the match must end where a URL ends — at the end of the text,
/// before whitespace, a quote, or a bracket, or before sentence punctuation
/// that is itself followed by one of those. A trailing slash is optional on
/// either side, so a bare host matches its normalized form.
fn mentions_url(text: &str, url: &str) -> bool {
    let base = url.trim_end_matches('/');
    if base.is_empty() {
        return false;
    }
    text.match_indices(base)
        .any(|(index, _)| url_ends_before(text[index + base.len()..].trim_start_matches('/')))
}

/// Whether a URL that stops right before `rest` is complete there.
fn url_ends_before(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        None => true,
        Some(ch) if is_url_boundary(ch) => true,
        Some('.' | ',' | ';' | ':' | '!' | '?') => chars.next().is_none_or(is_url_boundary),
        Some(_) => false,
    }
}

/// Characters that cannot continue a URL in prose or JSON.
fn is_url_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '`' | '|' | '\\'
        )
}

impl MessagesRequestContext {
    /// Build the context from a validated typed/raw request pair.
    ///
    /// Consuming [`ParsedMessagesRequest`] guarantees both views derive from the
    /// same decoded input. Only the fields required after routing are retained
    /// from the typed view; the owned message history and system prompt are
    /// dropped before this function returns.
    ///
    /// Native web search and web fetch declarations are validated and
    /// normalized here, before a streaming handler commits its HTTP status — an
    /// invalid declaration must surface as an error response, not as a
    /// mid-stream event.
    ///
    /// # Errors
    /// Returns [`ExecutorError::JsonError`] if `body` is not valid JSON, or
    /// [`ExecutorError::InvalidRequest`] if it carries an unsupported or invalid
    /// native web search or web fetch declaration.
    pub fn new(parsed: ParsedMessagesRequest, upstream: &UpstreamServerTools) -> ExecutorResult<Self> {
        Self::from_parts(parsed.typed, parsed.raw, upstream)
    }

    /// Build the context from a raw JSON body alone, deriving the typed view
    /// from it.
    ///
    /// Prefer [`new`](Self::new) when the caller has already parsed the request
    /// for routing; this exists for callers that only hold a [`Value`].
    ///
    /// # Errors
    /// Returns [`ExecutorError::JsonError`] if `raw` is not a well-formed
    /// Messages request, or [`ExecutorError::InvalidRequest`] if it carries an
    /// unsupported or invalid native web search or web fetch declaration.
    pub fn from_value(raw: Value) -> ExecutorResult<Self> {
        // Deserializing from the parsed tree avoids re-lexing the body text.
        let typed = MessagesRequest::deserialize(&raw).map_err(ExecutorError::JsonError)?;
        Self::from_parts(typed, raw, &UpstreamServerTools::default())
    }

    fn from_parts(mut typed: MessagesRequest, mut raw: Value, upstream: &UpstreamServerTools) -> ExecutorResult<Self> {
        let budgets = normalize_native_server_tools(&mut raw, upstream)?;
        Ok(Self {
            thread: None,
            tool_choice: typed.tool_choice.take(),
            native: NativeServerTools::from_declarations(typed.tools.as_ref(), upstream),
            typed: typed.into(),
            raw,
            budgets,
            pending_mcp: Vec::new(),
        })
    }

    /// The tools the client declared, for routing and registry construction.
    ///
    /// These are the client's declarations as received — before the upstream
    /// normalization applied to `raw` — which is what the tool seam
    /// needs to recognise a native server-tool declaration.
    #[must_use]
    pub fn tools(&self) -> Option<&Vec<ToolParam>> {
        self.typed.tools.as_ref()
    }

    /// Whether the client asked for a streaming response.
    #[must_use]
    pub fn stream(&self) -> bool {
        self.typed.stream
    }

    /// The model the client requested.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.typed.model
    }

    /// The native server tools the client declared.
    pub(super) fn native_server_tools(&self) -> NativeServerTools {
        self.native
    }

    /// Turn the gateway-made server tool blocks of earlier turns back into the
    /// rounds the upstream saw, before the first round is sent.
    ///
    /// # Errors
    /// Returns [`ExecutorError::InvalidRequest`] when such a block is
    /// malformed, unpaired, or was modified.
    pub(super) fn replay_server_tool_blocks(
        &mut self,
        key: &MessagesResultKey,
        registry: &ToolRegistry,
    ) -> ExecutorResult<()> {
        replay_server_tool_blocks(&mut self.raw, key)?;
        if ConnectorMode::from_declarations(self.tools(), self.typed.mcp_servers.as_deref(), &self.raw)
            != ConnectorMode::Passthrough
        {
            normalize_replayed_mcp(&mut self.raw, registry)?;
        }
        Ok(())
    }

    pub(super) fn thread_message_id(&self) -> Option<&str> {
        self.thread.as_ref().map(|turn| turn.message_id.as_str())
    }

    pub(super) async fn complete_thread(&mut self, content: &Value, retention: ThreadRetention) -> ExecutorResult<()> {
        if let Some(turn) = self.thread.take() {
            turn.complete(&self.raw["messages"], content, retention).await?;
        }
        Ok(())
    }

    /// The body to POST upstream for the next round.
    ///
    /// # Errors
    /// Returns [`ExecutorError::JsonError`] if the body cannot be serialized.
    pub(super) fn upstream_body(&self) -> ExecutorResult<String> {
        serialize_to_string(&self.raw).map_err(ExecutorError::JsonError)
    }

    /// Force the upstream streaming mode, regardless of what the client asked.
    ///
    /// Each loop drives its own rounds and so pins `stream` to what it can
    /// consume; the client-facing mode is [`stream`](Self::stream), decided by
    /// the handler before the loop starts.
    pub(super) fn force_stream(&mut self, streaming: bool) {
        self.raw["stream"] = Value::Bool(streaming);
    }

    /// Admit one gateway call that would perform `searches` native web
    /// searches. `max_uses` limits searches, so a batched call is charged for
    /// every query and is refused whole when the budget cannot cover it.
    pub(super) fn admit_searches(&mut self, searches: usize) -> bool {
        self.budgets.searches.admit(searches)
    }

    /// Admit one gateway call that would perform `fetches` native web fetches
    /// against the request-wide `web_fetch` `max_uses` budget.
    pub(super) fn admit_fetches(&mut self, fetches: usize) -> bool {
        self.budgets.fetches.admit(fetches)
    }

    /// Whether `url` appeared earlier in the conversation where a web fetch
    /// may take it from: a user message, or a `tool_result` the client or the
    /// gateway supplied (including hidden `web_search` and `web_fetch`
    /// rounds). Assistant text and the system prompt are excluded, as
    /// Anthropic documents, so the model cannot fetch a URL it produced
    /// itself; the URL must appear whole ([`mentions_url`]).
    pub(super) fn url_in_prior_context(&self, url: &str) -> bool {
        let mentions = |text: &str| mentions_url(text, url);
        let block_mentions = |block: &Value| match block.get("type").and_then(Value::as_str) {
            Some("text") => block.get("text").and_then(Value::as_str).is_some_and(mentions),
            Some("tool_result") => match block.get("content") {
                Some(Value::String(text)) => mentions(text),
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .filter(|inner| inner.get("type").and_then(Value::as_str) == Some("text"))
                    .any(|inner| inner.get("text").and_then(Value::as_str).is_some_and(mentions)),
                _ => false,
            },
            _ => false,
        };
        self.raw
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            .any(|message| match message.get("content") {
                Some(Value::String(text)) => mentions(text),
                Some(Value::Array(blocks)) => blocks.iter().any(block_mentions),
                _ => false,
            })
    }

    /// Whether a finished round permits executing its gateway calls.
    /// vLLM maps named Chat Completions calls to Messages `end_turn`; accept
    /// that terminal only when the explicitly selected tool actually appears.
    /// Other stops (including truncation) retain their normal terminal behavior.
    pub(super) fn is_tool_call_stop<'a>(
        &self,
        stop_reason: Option<&str>,
        mut gateway_names: impl Iterator<Item = &'a str>,
    ) -> bool {
        if stop_reason == Some("tool_use") {
            return true;
        }
        stop_reason == Some("end_turn")
            && match self.tool_choice.as_ref() {
                Some(MessagesToolChoice::Tool { name, .. }) => gateway_names.any(|called| called == name.as_str()),
                Some(MessagesToolChoice::Auto(_) | MessagesToolChoice::Any(_) | MessagesToolChoice::None { .. })
                | None => false,
            }
    }

    /// Append the model's assistant turn (preserving its `thinking`/`text`/
    /// `tool_use` blocks in order — F3) and a following user turn of
    /// `tool_result`s, so the next upstream round sees the full conversation
    /// state. MCP calls and results have separate public Messages projections;
    /// web-search calls stay internal.
    /// A fulfilled forced `tool_choice` becomes `auto` for subsequent rounds;
    /// parallel-use settings and extension fields remain unchanged.
    ///
    /// # Errors
    /// Returns [`ExecutorError::InvalidRequest`] if the body has no `messages`
    /// array to append to. Unreachable for a context built through either
    /// constructor, since `MessagesRequest::messages` is a required array —
    /// erroring keeps it from silently no-opping into a loop that re-POSTs an
    /// unchanged body until the round cap.
    pub(super) fn append_round(
        &mut self,
        assistant_content: &[Value],
        tool_results: Vec<GatewayToolResult>,
    ) -> ExecutorResult<()> {
        // A forced choice applies to this public turn. Once its gateway call
        // has a result, let the next inference round use that result to answer
        // instead of forcing another call until the round limit is reached.
        let fulfilled_choice = match self.tool_choice.as_ref() {
            Some(MessagesToolChoice::Any(_)) => !tool_results.is_empty(),
            Some(MessagesToolChoice::Tool { name, .. }) => assistant_content.iter().any(|block| {
                block["type"] == "tool_use"
                    && block["name"] == name.as_str()
                    && block
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| tool_results.iter().any(|result| result.tool_use_id == id))
            }),
            Some(MessagesToolChoice::Auto(_) | MessagesToolChoice::None { .. }) | None => false,
        };
        let messages = self
            .raw
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| ExecutorError::InvalidRequest("request has no messages array".to_owned()))?;
        messages.push(json!({ "role": "assistant", "content": assistant_content }));
        // Built by hand rather than with `json!` so the tool outputs move in
        // instead of being deep-copied — a web-search result runs to kilobytes.
        let mut user = Map::new();
        user.insert("role".to_owned(), Value::String("user".to_owned()));
        user.insert(
            "content".to_owned(),
            serde_json::to_value(tool_results).map_err(ExecutorError::JsonError)?,
        );
        messages.push(Value::Object(user));
        self.relax_fulfilled_choice(fulfilled_choice)?;
        Ok(())
    }
}

impl std::fmt::Debug for MessagesRequestContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessagesRequestContext")
            .field("model", &self.typed.model)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Value {
        json!({
            "model": "qwen3", "max_tokens": 1024, "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "web_search", "type": "web_search_20250305", "max_uses": 2}]
        })
    }

    #[test]
    fn end_turn_requires_the_explicitly_selected_gateway_call() {
        for (choice, accepts_end_turn) in [
            (Value::Null, false),
            (json!({"type":"auto", "name":"web_search"}), false),
            (json!({"type":"any", "name":"web_search"}), false),
            (json!({"type":"none"}), false),
            (json!({"type":"tool", "name":"client_echo"}), false),
            (json!({"type":"tool", "name":"web_search"}), true),
        ] {
            let mut body = request();
            body["tool_choice"] = choice.clone();
            let ctx = MessagesRequestContext::from_value(body).unwrap();
            assert!(ctx.is_tool_call_stop(Some("tool_use"), ["web_search"].into_iter()));
            assert_eq!(
                ctx.is_tool_call_stop(Some("end_turn"), ["web_search"].into_iter()),
                accepts_end_turn,
            );
            assert!(!ctx.is_tool_call_stop(Some("end_turn"), std::iter::empty()));
            for reason in [
                None,
                Some("max_tokens"),
                Some("stop_sequence"),
                Some("pause_turn"),
                Some("future"),
            ] {
                assert!(!ctx.is_tool_call_stop(reason, ["web_search"].into_iter()));
            }
        }
    }

    #[test]
    fn typed_view_reads_client_fields_and_raw_carries_upstream_normalization() {
        let ctx = MessagesRequestContext::from_value(request()).unwrap();

        assert_eq!(ctx.model(), "qwen3");
        assert!(ctx.stream());
        // The typed view keeps the client's native declaration, which is what
        // the tool seam classifies on...
        let tools = ctx.tools().expect("tools");
        assert_eq!(tools[0].name(), Some("web_search"));
        assert_eq!(tools[0].tool_type(), Some("web_search_20250305"));
        // ...while the raw body carries the function-tool shape vLLM accepts.
        assert_eq!(ctx.raw["tools"][0]["name"], "web_search");
        assert!(ctx.raw["tools"][0].get("type").is_none());
        assert!(ctx.raw["tools"][0].get("input_schema").is_some());
    }

    #[test]
    fn force_stream_overrides_the_client_mode_without_touching_the_typed_view() {
        let mut ctx = MessagesRequestContext::from_value(request()).unwrap();
        ctx.force_stream(false);

        assert_eq!(ctx.raw["stream"], json!(false));
        assert!(ctx.stream(), "the client's requested mode is still readable");
    }

    #[test]
    fn append_round_extends_the_raw_history_only() {
        let mut ctx = MessagesRequestContext::from_value(request()).unwrap();
        let assistant = vec![json!({"type": "tool_use", "id": "t1", "name": "web_search", "input": {}})];
        ctx.append_round(
            &assistant,
            vec![GatewayToolResult::new("t1", "answer".to_owned(), false)],
        )
        .unwrap();

        let messages = ctx.raw["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], json!(assistant));
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "t1");
        assert_eq!(messages[2]["content"][0]["content"], "answer");
        assert_eq!(messages[2]["content"][0]["is_error"], false);
    }

    #[test]
    fn budget_is_shared_across_rounds() {
        let mut ctx = MessagesRequestContext::from_value(request()).unwrap();
        assert!(ctx.admit_searches(1));
        assert!(
            !ctx.admit_searches(3),
            "a batch the budget cannot cover is refused whole"
        );
        assert!(
            ctx.admit_searches(1),
            "a refused call leaves the budget for one that fits"
        );
        assert!(!ctx.admit_searches(1), "max_uses caps the request-wide total");
        assert!(ctx.admit_searches(0), "a call that performs no search is never charged");
    }

    #[test]
    fn requests_without_max_uses_are_not_limited() {
        let mut body = request();
        body["tools"][0].as_object_mut().unwrap().remove("max_uses");
        let mut ctx = MessagesRequestContext::from_value(body).unwrap();
        for searches in [5, 5, 5] {
            assert!(ctx.admit_searches(searches));
        }
    }

    #[test]
    fn fetch_budget_is_separate_and_charged_per_fetch() {
        let mut body = request();
        body["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "web_fetch_20250910", "name": "web_fetch", "max_uses": 1}));
        let mut ctx = MessagesRequestContext::from_value(body).unwrap();
        assert!(ctx.admit_fetches(1));
        assert!(!ctx.admit_fetches(1), "max_uses caps fetches");
        assert!(ctx.admit_fetches(0), "arguments without a url are never charged");
        assert!(ctx.admit_searches(2), "the search budget is untouched");
    }

    #[test]
    fn url_in_prior_context_reads_user_messages_and_tool_results_only() {
        let body = json!({
            "model": "m", "max_tokens": 8,
            "system": "see https://system.example/only",
            "messages": [
                {"role": "user", "content": "read https://user.example/page please"},
                {"role": "assistant", "content": [{"type": "text", "text": "I found https://assistant.example/made-up"}]},
                {"role": "user", "content": [
                    {"type": "text", "text": "and https://block.example/"},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "result mentions https://result.example/a"},
                    {"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": "https://nested.example/b"}]}
                ]}
            ]
        });
        let mut ctx = MessagesRequestContext::from_value(body).unwrap();
        for seen in [
            "https://user.example/page",
            "https://block.example/",
            "https://block.example",
            "https://result.example/a",
            "https://nested.example/b",
        ] {
            assert!(ctx.url_in_prior_context(seen), "{seen}");
        }
        for unseen in [
            "https://assistant.example/made-up",
            "https://system.example/only",
            "https://user.example/other",
        ] {
            assert!(!ctx.url_in_prior_context(unseen), "{unseen}");
        }

        // A hidden gateway round's results are user-role tool_results and count.
        ctx.append_round(
            &[json!({"type": "tool_use", "id": "s1", "name": "web_search", "input": {"query": "q"}})],
            vec![GatewayToolResult::new(
                "s1",
                r#"{"results":{"web":[{"url":"https://search.example/hit"}]}}"#.to_owned(),
                false,
            )],
        )
        .unwrap();
        assert!(ctx.url_in_prior_context("https://search.example/hit"));
        // The model's own tool_use input never counts.
        ctx.append_round(
            &[json!({"type": "tool_use", "id": "f1", "name": "web_fetch", "input": {"url": "https://model.example/own"}})],
            vec![GatewayToolResult::new("f1", "refused".to_owned(), true)],
        )
        .unwrap();
        assert!(!ctx.url_in_prior_context("https://model.example/own"));
    }

    #[test]
    fn url_in_prior_context_matches_whole_urls_only() {
        let body = json!({
            "model": "m", "max_tokens": 8,
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "Read https://a.example/docs/page. Then (https://b.example/x?q=1)."},
                {"type": "text", "text": "Also \"https://c.example\" and [https://e.example/y]"},
                {"type": "tool_result", "tool_use_id": "t1", "content": "{\"url\":\"https://d.example/hit\"}"}
            ]}]
        });
        let ctx = MessagesRequestContext::from_value(body).unwrap();
        for seen in [
            "https://a.example/docs/page",
            "https://a.example/docs/page/",
            "https://b.example/x?q=1",
            "https://c.example",
            "https://c.example/",
            "https://d.example/hit",
            "https://e.example/y",
        ] {
            assert!(ctx.url_in_prior_context(seen), "{seen}");
        }
        for unseen in [
            "https://a.example/docs",
            "https://a.example/docs/pag",
            "https://a.example/docs/page/sub",
            "https://b.example/x",
            "https://c.exam",
            "https://d.example/hit/more",
        ] {
            assert!(!ctx.url_in_prior_context(unseen), "{unseen}");
        }
    }

    #[test]
    fn invalid_native_web_search_declaration_is_rejected_at_construction() {
        let mut body = request();
        body["tools"][0]["max_uses"] = json!(0);
        let error = MessagesRequestContext::from_value(body).unwrap_err();
        assert!(matches!(error, ExecutorError::InvalidRequest(_)), "{error:?}");
    }

    #[test]
    fn unmodeled_blocks_and_cache_control_survive_in_the_raw_body() {
        // The raw projection preserves the client body before loop normalization.
        let body = json!({
            "model": "m", "max_tokens": 8,
            "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}},
                {"type": "redacted_thinking", "data": "enc"}
            ]}]
        });
        let ctx = MessagesRequestContext::from_value(body.clone()).unwrap();
        assert_eq!(ctx.raw, body);
    }

    #[test]
    fn parsed_request_builds_both_context_views_from_the_same_input() {
        let body = serde_json::to_vec(&request()).unwrap();
        let parsed = ParsedMessagesRequest::parse(&body).unwrap();
        let ctx = MessagesRequestContext::new(parsed, &UpstreamServerTools::default()).unwrap();

        assert_eq!(ctx.model(), "qwen3");
        assert_eq!(ctx.raw["messages"][0]["content"], "hi");
    }

    #[test]
    fn parsed_request_rejects_non_messages_json() {
        let error = ParsedMessagesRequest::parse(br"[]").unwrap_err();
        assert!(matches!(error, ExecutorError::JsonError(_)), "{error:?}");
    }

    #[test]
    fn malformed_gateway_selectors_fail_routing_including_configured_aliases() {
        let map = GatewayToolMap::from_pairs([("WebSearch", "web_search")]);
        for name in ["web_search", "WebSearch", "client_echo"] {
            let body = serde_json::to_vec(&json!({
                "model":"test", "max_tokens":64, "messages":[],
                "tools":[{"name":name, "input_schema":{"type":"object"}}],
                "tool_choice":{"type":"tool"}
            }))
            .unwrap();
            let parsed = ParsedMessagesRequest::parse_for_gateway(&body, &map, &UpstreamServerTools::default());
            if name == "client_echo" {
                assert!(parsed.unwrap().is_none(), "proxy requests retain upstream validation");
            } else {
                assert!(parsed.is_err(), "gateway requests must not fall back to the proxy");
            }
        }
    }

    fn completed_search() -> (Vec<Value>, Vec<GatewayToolResult>) {
        (
            vec![json!({"type":"tool_use", "id":"search_1", "name":"web_search", "input":{}})],
            vec![GatewayToolResult::new("search_1", "answer".to_owned(), false)],
        )
    }

    #[test]
    fn fulfilled_forced_choice_allows_an_answer_and_preserves_other_settings() {
        for kind in ["any", "tool"] {
            for is_error in [false, true] {
                let mut body = request();
                let choice = json!({"type":kind, "name":"web_search", "disable_parallel_tool_use":true, "extension":{"value":1}});
                body["tool_choice"] = choice.clone();
                let mut ctx = MessagesRequestContext::from_value(body).unwrap();
                let initial = ctx.raw.clone();
                assert_eq!(initial["tool_choice"], choice);
                let (content, mut results) = completed_search();
                results[0].is_error = is_error;
                ctx.append_round(&content, results).unwrap();
                let mut expected = initial;
                expected["tool_choice"]["type"] = json!("auto");
                if kind == "tool" {
                    expected["tool_choice"].as_object_mut().unwrap().remove("name");
                }
                expected["messages"].as_array_mut().unwrap().extend([
                    json!({"role":"assistant", "content":content}),
                    json!({"role":"user", "content":[{"type":"tool_result", "tool_use_id":"search_1", "content":"answer", "is_error":is_error}]}),
                ]);
                assert_eq!(ctx.raw, expected);
                let (content, results) = completed_search();
                ctx.append_round(&content, results).unwrap();
                assert_eq!(ctx.raw["tool_choice"], expected["tool_choice"]);
                assert!(matches!(ctx.tool_choice, Some(MessagesToolChoice::Auto(_))));
                assert!(!ctx.is_tool_call_stop(Some("end_turn"), ["web_search"].into_iter()));
            }
        }
    }

    #[test]
    fn unforced_or_unfulfilled_choices_are_preserved() {
        for choice in [
            None,
            Some(Value::Null),
            Some(json!({"type":"auto", "disable_parallel_tool_use":false})),
            Some(json!({"type":"none"})),
            Some(json!({"type":"tool", "name":"client_tool"})),
        ] {
            let mut body = request();
            if let Some(choice) = &choice {
                body["tool_choice"] = choice.clone();
            }
            let mut ctx = MessagesRequestContext::from_value(body).unwrap();
            let (content, results) = completed_search();
            ctx.append_round(&content, results).unwrap();
            assert_eq!(ctx.raw.get("tool_choice"), choice.as_ref());
        }
    }

    #[test]
    fn forced_choice_is_not_fulfilled_without_its_call_result() {
        for kind in ["any", "tool"] {
            let mut body = request();
            body["tool_choice"] = json!({"type":kind});
            if kind == "tool" {
                body["tool_choice"]["name"] = json!("web_search");
            }
            let mut ctx = MessagesRequestContext::from_value(body.clone()).unwrap();
            let (content, _) = completed_search();
            ctx.append_round(&content, vec![]).unwrap();
            assert_eq!(ctx.raw["tool_choice"], body["tool_choice"]);
        }
        for content in [
            vec![],
            vec![json!({"type":"tool_use", "id":"unresolved", "name":"web_search"})],
            vec![json!({"type":"text", "id":"search_1", "name":"web_search"})],
        ] {
            let mut body = request();
            body["tool_choice"] = json!({"type":"tool", "name":"web_search"});
            let mut ctx = MessagesRequestContext::from_value(body.clone()).unwrap();
            let (_, results) = completed_search();
            ctx.append_round(&content, results).unwrap();
            assert_eq!(ctx.raw["tool_choice"], body["tool_choice"]);
        }
    }
}

#[cfg(test)]
mod connector_tests;

#[cfg(test)]
mod thread_routing_regressions {
    use super::*;

    #[test]
    fn null_thread_preserves_the_proxy_routing_contract_on_a_typed_parse_failure() {
        let mut request =
            json!({"model":"m","max_tokens":1,"messages":[],"thread":null,"thinking":{"type":"future-provider-mode"}});
        assert!(
            ParsedMessagesRequest::parse_for_gateway(
                &serde_json::to_vec(&request).unwrap(),
                &GatewayToolMap::default(),
                &UpstreamServerTools::default()
            )
            .unwrap()
            .is_none()
        );
        request["thread"] = json!({"type":"invalid"});
        assert!(
            ParsedMessagesRequest::parse_for_gateway(
                &serde_json::to_vec(&request).unwrap(),
                &GatewayToolMap::default(),
                &UpstreamServerTools::default()
            )
            .is_err()
        );
    }

    #[test]
    fn opaque_legacy_servers_do_not_hide_malformed_gateway_requests_from_routing() {
        let mut request = json!({"model":"m", "max_tokens":"invalid", "messages":[],
            "mcp_servers":[{"type":"future-provider-connector"}],
            "tools":[{"type":"web_search_20250305", "name":"web_search"}]});
        let route = |request: &Value| {
            ParsedMessagesRequest::parse_for_gateway(
                &serde_json::to_vec(request).unwrap(),
                &GatewayToolMap::default(),
                &UpstreamServerTools::default(),
            )
        };
        assert!(route(&request).is_err());
        request.as_object_mut().unwrap().remove("tools");
        request["thread"] = json!({"type":"invalid"});
        assert!(route(&request).is_err());
        request.as_object_mut().unwrap().remove("thread");
        assert!(
            route(&request).unwrap().is_none(),
            "provider-only legacy requests remain transparent"
        );
        request["tools"] = json!([{"type":"mcp_toolset"}]);
        assert!(
            route(&request).is_err(),
            "malformed local toolsets cannot escape to the proxy"
        );
    }

    #[test]
    fn ordinary_gateway_requests_preserve_supported_thinking_edit_forms() {
        for edit in [
            json!({"type":"clear_thinking_20251015"}),
            json!({"type":"clear_thinking_20251015","keep":{"type":"thinking_turns","value":2}}),
        ] {
            let request = json!({"model":"m","max_tokens":1,"messages":[],"tools":[{"name":"web_search"}],"context_management":{"edits":[edit]}});
            let parsed = ParsedMessagesRequest::parse_for_gateway(
                &serde_json::to_vec(&request).unwrap(),
                &GatewayToolMap::default(),
                &UpstreamServerTools::default(),
            )
            .unwrap()
            .unwrap();
            let ctx = MessagesRequestContext::new(parsed, &UpstreamServerTools::default()).unwrap();
            assert_eq!(ctx.raw["context_management"], request["context_management"]);
        }
    }
}
