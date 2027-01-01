//! Per-request context for the Anthropic Messages gateway tool loops.
//!
//! Local execution owns one typed conversation. The upstream envelope keeps untouched
//! provider parameters alongside the typed fields changed by a tool round.

mod continuation;
mod parsed;
mod registry;
pub use registry::MessagesTurn;

#[cfg(test)]
use crate::test_support::messages_context;
pub use parsed::{DecodedMessagesBody, ParsedMessagesRequest};

use std::sync::Arc;

use crate::config::Config;
use crate::error::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use super::messages_connector::{ConnectorMode, normalize_replayed_mcp};
use crate::executor::error::{ExecutorError, ExecutorResult};
use crate::executor::messages_request::{ServerToolBudgets, rewrite_native_server_tools};
use crate::executor::messages_round::ThreadRetention;
use crate::executor::messages_server_tools::NativeServerTools;
use crate::executor::messages_server_tools::replay::replay_native_history;
use crate::executor::messages_server_tools::sealing::{MessagesResultKey, process_result_key};
use crate::executor::messages_threads::{MessagesThreadStore, MessagesThreadTurn};
use crate::tool::ToolRegistry;
use crate::tool::messages::{GatewayToolMap, UPSTREAM_SERVER_TOOLS_ENV, UpstreamServerTools};
use crate::types::messages::content::{ContentBlock, KnownContentBlock};
use crate::types::messages::parameters::McpServer;
#[cfg(test)]
use crate::types::messages::request::MessagesToolDeclarations;
use crate::types::messages::request::{MessageContent, MessageParam, MessagesCountTokensRequest, ToolResultContent};
use crate::types::messages::tool_call::MessagesToolCall;
use crate::types::messages::{GatewayToolResult, MessagesRequest, MessagesToolChoice, ToolParam};
use crate::utils::common::serialize_to_string;

/// Env var configuring client-tool → gateway-executor aliases for `/v1/messages`
/// (e.g. `WebSearch=web_search`). Empty/unset means no aliases — client
/// functions stay client-owned (the ownership doctrine's default).
const GATEWAY_TOOL_ALIASES_ENV: &str = "MESSAGES_GATEWAY_TOOL_ALIASES";

/// Tool routing, replay keys and thread storage owned by the Messages endpoint.
#[derive(Clone, Debug, Default)]
pub struct MessagesState {
    pub gateway_tools: GatewayToolMap,
    pub upstream_server_tools: UpstreamServerTools,
    pub threads: MessagesThreadStore,
    pub(crate) result_key: Option<Arc<MessagesResultKey>>,
}

impl MessagesState {
    pub(crate) fn from_env(cfg: &Config) -> Result<Self, Error> {
        let upstream_server_tools = std::env::var(UPSTREAM_SERVER_TOOLS_ENV).ok();
        Ok(Self {
            gateway_tools: std::env::var(GATEWAY_TOOL_ALIASES_ENV)
                .ok()
                .as_deref()
                .or(cfg.tools.messages_gateway_tool_aliases.as_deref())
                .map(GatewayToolMap::from_env_str)
                .unwrap_or_default(),
            upstream_server_tools: match upstream_server_tools
                .as_deref()
                .or(cfg.tools.messages_upstream_server_tools.as_deref())
            {
                Some(raw) => UpstreamServerTools::parse(raw).map_err(Error::Config)?,
                None => UpstreamServerTools::default(),
            },
            result_key: MessagesResultKey::from_env()
                .map_err(|error| Error::Config(error.to_string()))?
                .map(Arc::new),
            threads: MessagesThreadStore::default(),
        })
    }

    /// The key that seals and opens search results returned to Messages clients.
    ///
    /// # Errors
    /// Returns an error when no key is configured and the system random number
    /// generator cannot provide one.
    pub fn result_key(&self) -> ExecutorResult<&MessagesResultKey> {
        match &self.result_key {
            Some(key) => Ok(key),
            None => process_result_key().map_err(|error| ExecutorError::StreamError(error.to_string())),
        }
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

impl From<MessagesCountTokensRequest> for MessagesTypedState {
    fn from(request: MessagesCountTokensRequest) -> Self {
        drop(request.system);
        Self {
            model: request.model,
            tools: request.tools.into_option(),
            stream: false,
            mcp_servers: request.mcp_servers,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessagesRequestPurpose {
    Generate,
    CountTokens,
}

/// Request-scoped Messages execution state.
pub struct MessagesRequestContext {
    pub(super) thread: Option<MessagesThreadTurn>,
    typed: MessagesTypedState,
    purpose: MessagesRequestPurpose,
    connector_mode: ConnectorMode,
    /// Whether preparation changed the retained upstream projection.
    upstream_changed: bool,
    input: MessagesRoundInput,
    /// Request-wide native server-tool budgets.
    budgets: ServerToolBudgets,
    /// The native server tools the client declared, whose calls it is shown.
    native: NativeServerTools,
    pending_mcp: Vec<MessagesToolCall>,
    shown_gateway_call: bool,
}

/// Only wire fields that change during inference are owned here; all other upstream
/// parameters preserve the exact shapes supplied by the client.
#[derive(Serialize)]
struct MessagesRoundInput {
    #[serde(flatten)]
    options: Value,
    messages: Vec<MessageParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<MessagesToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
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

/// Characters that cannot continue a URL in prose or JSON. Chinese and Japanese
/// prose follows a URL with full-width punctuation and no space, so each mark
/// ends the URL whatever comes next. Letters do not: an unescaped path may
/// contain them.
fn is_url_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '`' | '|' | '\\'
        )
        || matches!(
            ch,
            '，' | '。' | '、' | '；' | '：' | '！' | '？' | '（' | '）' | '〈'..='】' | '“' | '”' | '‘' | '’'
        )
}

impl MessagesRequestContext {
    /// Build the context from an admitted Messages request.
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
        let ParsedMessagesRequest {
            mut typed,
            raw,
            connector_mode,
        } = parsed;
        let tool_choice = typed.tool_choice.take();
        let messages = std::mem::take(&mut typed.messages);
        Self::from_parts(
            typed.into(),
            raw,
            messages,
            tool_choice,
            MessagesRequestPurpose::Generate,
            connector_mode,
            upstream,
        )
    }

    pub(super) fn for_count_tokens(
        mut parsed: ParsedMessagesRequest<MessagesCountTokensRequest>,
        upstream: &UpstreamServerTools,
    ) -> ExecutorResult<Self> {
        let messages = std::mem::take(&mut parsed.typed.messages);
        Self::from_parts(
            parsed.typed.into(),
            parsed.raw,
            messages,
            None,
            MessagesRequestPurpose::CountTokens,
            parsed.connector_mode,
            upstream,
        )
    }

    fn from_parts(
        typed: MessagesTypedState,
        mut raw: Value,
        messages: Vec<MessageParam>,
        tool_choice: Option<MessagesToolChoice>,
        purpose: MessagesRequestPurpose,
        connector_mode: ConnectorMode,
        upstream: &UpstreamServerTools,
    ) -> ExecutorResult<Self> {
        let (budgets, upstream_changed) =
            rewrite_native_server_tools(&mut raw, typed.tools.as_deref().unwrap_or_default(), upstream)?;
        let fields = raw
            .as_object_mut()
            .ok_or_else(|| ExecutorError::InvalidRequest("expected Messages object".to_owned()))?;
        if tool_choice.is_some() {
            fields.remove("tool_choice");
        }
        let stream =
            (purpose == MessagesRequestPurpose::Generate && fields.remove("stream").is_some()).then_some(typed.stream);
        Ok(Self {
            thread: None,
            input: MessagesRoundInput {
                options: raw,
                messages,
                tool_choice,
                stream,
            },
            native: NativeServerTools::from_declarations(typed.tools.as_ref(), upstream),
            typed,
            purpose,
            connector_mode,
            upstream_changed,
            budgets,
            pending_mcp: Vec::new(),
            shown_gateway_call: false,
        })
    }

    /// Return rewritten input only when preparation changed it, preserving exact bytes on the proxy path.
    pub(super) fn prepared_count_tokens_body(self) -> ExecutorResult<Option<Vec<u8>>> {
        if self.upstream_changed {
            serde_json::to_vec(&self.input)
                .map(Some)
                .map_err(ExecutorError::JsonError)
        } else {
            Ok(None)
        }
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
        self.upstream_changed |= replay_native_history(&mut self.input.messages, key)?;
        if self.connector_mode != ConnectorMode::Passthrough {
            normalize_replayed_mcp(
                &mut self.input.messages,
                self.input.options["tools"].as_array(),
                registry,
            )?;
            self.upstream_changed = true;
        }
        Ok(())
    }

    pub(super) fn thread_message_id(&self) -> Option<&str> {
        self.thread.as_ref().map(|turn| turn.message_id.as_str())
    }

    pub(super) async fn complete_thread(&mut self, content: &Value, retention: ThreadRetention) -> ExecutorResult<()> {
        if let Some(turn) = self.thread.take() {
            turn.complete(std::mem::take(&mut self.input.messages), content, retention)
                .await?;
        }
        Ok(())
    }

    /// The body to POST upstream for the next round.
    ///
    /// # Errors
    /// Returns [`ExecutorError::JsonError`] if the body cannot be serialized.
    pub(super) fn upstream_body(&self) -> ExecutorResult<String> {
        serialize_to_string(&self.input).map_err(ExecutorError::JsonError)
    }

    /// Force the upstream streaming mode, regardless of what the client asked.
    ///
    /// Each loop drives its own rounds and so pins `stream` to what it can
    /// consume; the client-facing mode is [`stream`](Self::stream), decided by
    /// the handler before the loop starts.
    pub(super) fn force_stream(&mut self, streaming: bool) {
        self.input.stream = Some(streaming);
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

    pub(super) fn record_shown_gateway_call(&mut self) {
        self.shown_gateway_call = true;
    }

    /// Whether a turn out of rounds can pause: the client was shown a call it
    /// can send back, or a thread keeps the rounds, which a fallback model
    /// prevents. Otherwise continuing would repeat the same hidden calls.
    pub(super) fn is_resumable(&self, fallback: bool) -> bool {
        self.shown_gateway_call || (self.thread.is_some() && !fallback)
    }

    /// Whether `url` appeared earlier in the conversation where a web fetch
    /// may take it from: a user message, or a `tool_result` the client or the
    /// gateway supplied (including hidden `web_search` and `web_fetch`
    /// rounds). Assistant text and the system prompt are excluded, as
    /// Anthropic documents, so the model cannot fetch a URL it produced
    /// itself; the URL must appear whole ([`mentions_url`]).
    pub(super) fn url_in_prior_context(&self, url: &str) -> bool {
        let mentions = |text: &str| mentions_url(text, url);
        self.input
            .messages
            .iter()
            .filter(|message| message.role == "user")
            .any(|message| match &message.content {
                MessageContent::Text(text) => mentions(text),
                MessageContent::Blocks(blocks) => blocks.iter().any(|block| match block {
                    ContentBlock::Known(KnownContentBlock::Text { text, .. }) => text.as_deref().is_some_and(mentions),
                    ContentBlock::Known(KnownContentBlock::ToolResult { content, .. }) => match content.as_ref() {
                        Some(ToolResultContent::Text(text)) => mentions(text),
                        Some(ToolResultContent::Blocks(blocks)) => blocks.iter().any(|block| {
                            block.kind.as_ref().is_some_and(|kind| kind == "text")
                                && block.text.as_ref().is_some_and(|text| mentions(text))
                        }),
                        None => false,
                    },
                    _ => false,
                }),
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
            && match self.input.tool_choice.as_ref() {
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
    pub(super) fn append_round(&mut self, assistant_content: &[Value], tool_results: Vec<GatewayToolResult>) {
        let blocks: Vec<_> = assistant_content
            .iter()
            .map(|block| {
                ContentBlock::deserialize(block).unwrap_or_else(|error| {
                    if let Some(turn) = &mut self.thread {
                        turn.history_error.get_or_insert(error);
                    }
                    ContentBlock::Upstream(block.clone())
                })
            })
            .collect();
        let fulfilled = self
            .input
            .tool_choice
            .as_ref()
            .is_some_and(|choice| choice.fulfilled_by(&blocks, &tool_results));
        let assistant = MessageParam::new("assistant", MessageContent::Blocks(blocks));
        self.input
            .messages
            .extend(MessageParam::tool_round(assistant, tool_results));
        if fulfilled && let Some(choice) = &mut self.input.tool_choice {
            choice.relax();
        }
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
fn upstream_json(ctx: &MessagesRequestContext) -> Value {
    serde_json::from_str(&ctx.upstream_body().unwrap()).unwrap()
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
            let ctx = messages_context(body).unwrap();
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
        let ctx = messages_context(request()).unwrap();

        assert_eq!(ctx.typed.model, "qwen3");
        assert!(ctx.stream());
        // The typed view keeps the client's native declaration, which is what
        // the tool seam classifies on...
        let tools = ctx.tools().expect("tools");
        assert_eq!(tools[0].name(), Some("web_search"));
        assert_eq!(tools[0].tool_type(), Some("web_search_20250305"));
        // ...while the raw body carries the function-tool shape vLLM accepts.
        assert_eq!(ctx.input.options["tools"][0]["name"], "web_search");
        assert!(ctx.input.options["tools"][0].get("type").is_none());
        assert!(ctx.input.options["tools"][0].get("input_schema").is_some());
    }

    #[test]
    fn force_stream_overrides_the_client_mode_without_touching_the_typed_view() {
        let mut ctx = messages_context(request()).unwrap();
        ctx.force_stream(false);

        assert_eq!(upstream_json(&ctx)["stream"], json!(false));
        assert!(ctx.stream(), "the client's requested mode is still readable");
    }

    #[test]
    fn next_inference_sees_the_assistant_call_then_its_user_result() {
        let mut request = request();
        request["tool_choice"] = json!({"type":"tool","name":"web_search"});
        let mut ctx = messages_context(request.clone()).unwrap();
        let assistant = vec![
            json!({"type":"text", "text":"preface", "citations":[{}]}),
            json!({"type":"tool_use", "id":"t1", "name":"web_search", "input":{}, "cache_control":{"vendor":1}}),
        ];
        request["messages"][0]["content"] = json!(assistant);
        assert!(messages_context(request).is_err());
        ctx.append_round(
            &assistant,
            vec![GatewayToolResult::new("t1", "answer".to_owned(), false)],
        );

        let body = upstream_json(&ctx);
        assert_eq!(body["tool_choice"], json!({"type":"auto"}));
        let messages = body["messages"].as_array().expect("messages");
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
        let mut ctx = messages_context(request()).unwrap();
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
        let mut ctx = messages_context(body).unwrap();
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
        let mut ctx = messages_context(body).unwrap();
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
        let mut ctx = messages_context(body).unwrap();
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
        );
        assert!(ctx.url_in_prior_context("https://search.example/hit"));
        // The model's own tool_use input never counts.
        ctx.append_round(
            &[json!({"type": "tool_use", "id": "f1", "name": "web_fetch", "input": {"url": "https://model.example/own"}})],
            vec![GatewayToolResult::new("f1", "refused".to_owned(), true)],
        );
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
        let ctx = messages_context(body).unwrap();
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
    fn url_in_prior_context_ends_a_url_at_full_width_punctuation() {
        for mark in "，。、；：！？（）「」『』【】《》〈〉“”‘’".chars() {
            let ctx = messages_context(json!({
                "model": "m", "max_tokens": 8,
                "messages": [{"role": "user", "content": format!("请阅读https://a.example/docs/page{mark}然后总结")}]
            }))
            .unwrap();
            assert!(ctx.url_in_prior_context("https://a.example/docs/page"), "{mark}");
            assert!(!ctx.url_in_prior_context("https://a.example/docs"), "{mark}");
            assert!(!ctx.url_in_prior_context("https://a.example/docs/pag"), "{mark}");
        }

        // A letter may belong to an unescaped path, so it never ends the URL.
        let ctx = messages_context(json!({
            "model": "m", "max_tokens": 8,
            "messages": [{"role": "user", "content": "https://a.example/wiki/東京を読んで"}]
        }))
        .unwrap();
        assert!(!ctx.url_in_prior_context("https://a.example/wiki/"));
    }

    #[test]
    fn invalid_native_web_search_declaration_is_rejected_at_construction() {
        let mut body = request();
        body["tools"][0]["max_uses"] = json!(0);
        let error = messages_context(body).unwrap_err();
        assert!(matches!(error, ExecutorError::InvalidRequest(_)), "{error:?}");
    }

    #[test]
    fn unmodeled_blocks_and_cache_control_survive_in_the_raw_body() {
        // Unknown fields and missing vs. explicit values must survive the local round.
        let body = json!({
            "model": "m", "max_tokens": 8,
            "system": [{"type": "text", "text": "s", "cache_control": {"type": "ephemeral", "ttl": "1h"}}],
            "messages": [{"role": "user", "extension": {"future": null}, "content": [
                {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral", "ttl":null}},
                {"type": "text"}, {"type":"thinking"}, {"type":"text","text":""},
                {"type": "provider_specific", "data": [1,null]}, {"type": "redacted_thinking", "data": "enc"}
            ]}]
        });
        let ctx = messages_context(body.clone()).unwrap();
        assert_eq!(upstream_json(&ctx), body);
    }

    #[test]
    fn admitted_request_keeps_client_history_and_model() {
        let body = serde_json::to_vec(&request()).unwrap();
        let parsed = ParsedMessagesRequest::parse(&body).unwrap();
        let ctx = MessagesRequestContext::new(parsed, &UpstreamServerTools::default()).unwrap();

        assert_eq!(ctx.typed.model, "qwen3");
        assert_eq!(upstream_json(&ctx)["messages"][0]["content"], "hi");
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
            let parsed = DecodedMessagesBody::new(&body).parse_for_gateway(&map, &UpstreamServerTools::default());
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
                let mut ctx = messages_context(body).unwrap();
                let initial = upstream_json(&ctx);
                assert_eq!(initial["tool_choice"], choice);
                let (content, mut results) = completed_search();
                results[0].is_error = is_error;
                ctx.append_round(&content, results);
                let mut expected = initial;
                expected["tool_choice"]["type"] = json!("auto");
                if kind == "tool" {
                    expected["tool_choice"].as_object_mut().unwrap().remove("name");
                }
                expected["messages"].as_array_mut().unwrap().extend([
                    json!({"role":"assistant", "content":content}),
                    json!({"role":"user", "content":[{"type":"tool_result", "tool_use_id":"search_1", "content":"answer", "is_error":is_error}]}),
                ]);
                assert_eq!(upstream_json(&ctx), expected);
                let (content, results) = completed_search();
                ctx.append_round(&content, results);
                assert_eq!(upstream_json(&ctx)["tool_choice"], expected["tool_choice"]);
                assert!(matches!(ctx.input.tool_choice, Some(MessagesToolChoice::Auto(_))));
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
            let mut ctx = messages_context(body).unwrap();
            let (content, results) = completed_search();
            ctx.append_round(&content, results);
            assert_eq!(upstream_json(&ctx).get("tool_choice"), choice.as_ref());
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
            let mut ctx = messages_context(body.clone()).unwrap();
            let (content, _) = completed_search();
            ctx.append_round(&content, vec![]);
            assert_eq!(upstream_json(&ctx)["tool_choice"], body["tool_choice"]);
        }
        for content in [
            vec![],
            vec![json!({"type":"tool_use", "id":"unresolved", "name":"web_search"})],
            vec![json!({"type":"text", "id":"search_1", "name":"web_search"})],
        ] {
            let mut body = request();
            body["tool_choice"] = json!({"type":"tool", "name":"web_search"});
            let mut ctx = messages_context(body.clone()).unwrap();
            let (_, results) = completed_search();
            ctx.append_round(&content, results);
            assert_eq!(upstream_json(&ctx)["tool_choice"], body["tool_choice"]);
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
            DecodedMessagesBody::new(&serde_json::to_vec(&request).unwrap())
                .parse_for_gateway(&GatewayToolMap::default(), &UpstreamServerTools::default())
                .unwrap()
                .is_none()
        );
        request["thread"] = json!({"type":"invalid"});
        assert!(
            DecodedMessagesBody::new(&serde_json::to_vec(&request).unwrap())
                .parse_for_gateway(&GatewayToolMap::default(), &UpstreamServerTools::default())
                .is_err()
        );
    }

    #[test]
    fn opaque_legacy_servers_do_not_hide_malformed_gateway_requests_from_routing() {
        let mut request = json!({"model":"m", "max_tokens":"invalid", "messages":[],
            "mcp_servers":[{"type":"future-provider-connector"}],
            "tools":[{"type":"web_search_20250305", "name":"web_search"}]});
        let route = |request: &Value| {
            DecodedMessagesBody::new(&serde_json::to_vec(request).unwrap())
                .parse_for_gateway(&GatewayToolMap::default(), &UpstreamServerTools::default())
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
            let parsed = DecodedMessagesBody::new(&serde_json::to_vec(&request).unwrap())
                .parse_for_gateway(&GatewayToolMap::default(), &UpstreamServerTools::default())
                .unwrap()
                .unwrap();
            let ctx = MessagesRequestContext::new(parsed, &UpstreamServerTools::default()).unwrap();
            assert_eq!(ctx.input.options["context_management"], request["context_management"]);
        }
    }
}
