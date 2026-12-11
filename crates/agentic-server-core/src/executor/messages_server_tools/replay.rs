//! Restore gateway-generated native server tool blocks to the rounds sent to the model.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::sealing::MessagesResultKey;
use super::{ReplayFailure, replayed_tool_result, upstream_tool_use_id};
use crate::executor::{ExecutorError, ExecutorResult};
use crate::types::messages::content::{KnownContentBlock, ServerResultFields};
use crate::types::messages::parameters::RequestField;
use crate::types::messages::{
    ContentBlock, GatewayToolResult, MessageContent, MessageParam, ServerToolResultBlock, ServerToolUseBlock,
};
use crate::types::tools::names::{WEB_FETCH_TOOL_NAME, WEB_SEARCH_TOOL_NAME};

/// Raw routing probe for requests whose validation belongs to the upstream.
pub(in crate::executor) fn has_gateway_server_tool_blocks(request: &Value) -> bool {
    request["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(raw_gateway_turn))
}

fn raw_gateway_kind(block: &Value) -> Option<&str> {
    let kind = block.get("type")?.as_str()?;
    let field = match kind {
        "server_tool_use" => "id",
        "web_search_tool_result" | "web_fetch_tool_result" => "tool_use_id",
        _ => return None,
    };
    upstream_tool_use_id(block.get(field)?.as_str()?).map(|_| kind)
}

fn raw_gateway_turn(message: &Value) -> bool {
    message["role"] == "assistant"
        && message["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|block| raw_gateway_kind(block).is_some()))
}

/// Restore the model-facing rounds of a returned native-tool message.
///
/// # Errors
/// Returns an invalid request for unpaired, malformed or tampered gateway blocks.
pub fn replay_server_tool_blocks(request: &mut Value, key: &MessagesResultKey) -> ExecutorResult<bool> {
    let Some(history) = request.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(false);
    };
    if !history.iter().any(raw_gateway_turn) {
        return Ok(false);
    }
    // A transparent provider request may contain messages outside our schema.
    // Only interpret the assistant turns containing our own tool blocks.
    let mut replay = Replay::new(key);
    let mut restored = Vec::<Value>::with_capacity(history.len());
    for mut message in std::mem::take(history) {
        if raw_gateway_turn(&message) {
            if let Some(content) = message["content"].as_array_mut() {
                let blocks = std::mem::take(content).into_iter().map(NativeBlock::from_proxy);
                for (content, results) in replay.rounds(blocks, |call| Ok(serde_json::to_value(call)?))? {
                    let mut assistant = message.clone();
                    assistant["content"] = Value::Array(content);
                    restored.push(assistant);
                    if !results.is_empty() {
                        restored.push(serde_json::json!({"role": "user", "content": results}));
                    }
                }
            }
        } else if replay.ends_with_results
            && message["role"] == "user"
            && let Some(results) = restored.last_mut().and_then(|last| last["content"].as_array_mut())
        {
            match message["content"].take() {
                Value::Array(blocks) => results.extend(blocks),
                Value::String(text) => results.push(serde_json::json!({"type":"text","text":text})),
                _ => {}
            }
            replay.ends_with_results = false;
        } else {
            restored.push(message);
            replay.ends_with_results = false;
        }
    }
    *history = restored;
    Ok(true)
}

fn gateway_id(block: &ContentBlock) -> Option<&str> {
    let id = match block {
        ContentBlock::Known(KnownContentBlock::ServerToolUse { id, .. }) => id,
        ContentBlock::Known(
            KnownContentBlock::WebSearchToolResult(fields) | KnownContentBlock::WebFetchToolResult(fields),
        ) => &fields.tool_use_id,
        // An unrecognized provider shape remains transparent unless it claims our ID.
        ContentBlock::Provider(b) => match b.kind.as_str() {
            "server_tool_use" => b.fields.get("id")?.as_str()?,
            "web_search_tool_result" | "web_fetch_tool_result" => b.fields.get("tool_use_id")?.as_str()?,
            _ => return None,
        },
        ContentBlock::Known(_) | ContentBlock::Upstream(_) => return None,
    };
    upstream_tool_use_id(id)
}

fn gateway_turn(message: &MessageParam) -> bool {
    message.role == "assistant"
        && matches!(&message.content, MessageContent::Blocks(blocks) if blocks.iter().any(|b| gateway_id(b).is_some()))
}

pub(in crate::executor) fn replay_native_history(
    messages: &mut Vec<MessageParam>,
    key: &MessagesResultKey,
) -> ExecutorResult<bool> {
    if !messages.iter().any(gateway_turn) {
        return Ok(false);
    }
    let mut replay = Replay::new(key);
    for message in std::mem::take(messages) {
        if gateway_turn(&message) {
            replay.assistant_turn(message)?;
        } else {
            replay.push(message);
        }
    }
    *messages = replay.messages;
    Ok(true)
}

struct Replay<'a> {
    key: &'a MessagesResultKey,
    messages: Vec<MessageParam>,
    ends_with_results: bool,
    seen: HashSet<String>,
}

impl<'a> Replay<'a> {
    fn new(key: &'a MessagesResultKey) -> Self {
        Self {
            key,
            messages: Vec::new(),
            ends_with_results: false,
            seen: HashSet::new(),
        }
    }

    fn push(&mut self, message: MessageParam) {
        if self.ends_with_results
            && message.role == "user"
            && let Some(MessageParam {
                content: MessageContent::Blocks(results),
                ..
            }) = self.messages.last_mut()
        {
            match message.content {
                MessageContent::Blocks(blocks) => results.extend(blocks),
                MessageContent::Text(text) => results.push(ContentBlock::Known(KnownContentBlock::Text {
                    text: text.into(),
                    citations: RequestField::Missing,
                    cache_control: RequestField::Missing,
                    extra: HashMap::new(),
                })),
            }
        } else {
            self.messages.push(message);
        }
        self.ends_with_results = false;
    }

    fn assistant_turn(&mut self, message: MessageParam) -> ExecutorResult<()> {
        let MessageContent::Blocks(blocks) = message.content else {
            return Ok(());
        };
        let mut rounds = self
            .rounds(blocks.into_iter().map(NativeBlock::from_history), |call| {
                Ok(ContentBlock::Known(call))
            })?
            .into_iter();
        let mut extra = message.extra;
        while let Some((content, results)) = rounds.next() {
            let assistant = MessageParam {
                role: "assistant".to_owned(),
                content: MessageContent::Blocks(content),
                extra: if rounds.len() == 0 {
                    std::mem::take(&mut extra)
                } else {
                    extra.clone()
                },
            };
            if results.is_empty() {
                self.messages.push(assistant);
            } else {
                self.messages.extend(MessageParam::tool_round(assistant, results));
            }
        }
        Ok(())
    }

    /// Local history and transparent proxy history share pairing and verification. Unrelated
    /// blocks keep their input representation, including fields only understood by the provider.
    fn rounds<B>(
        &mut self,
        blocks: impl Iterator<Item = ExecutorResult<NativeBlock<B>>>,
        project_call: impl Fn(KnownContentBlock) -> ExecutorResult<B>,
    ) -> ExecutorResult<Vec<(Vec<B>, Vec<GatewayToolResult>)>> {
        let mut rounds = Vec::new();
        let mut content = Vec::new();
        let mut results = Vec::new();
        let mut open = HashMap::new();
        for block in blocks {
            let block = match block? {
                NativeBlock::Result(result) => {
                    let id = result.tool_use_id();
                    let kind = result.block_type();
                    let (name, input) = open.remove(id).ok_or_else(|| {
                        invalid(format!(
                            "{kind} block for `{id}` does not follow its server_tool_use block in the same message"
                        ))
                    })?;
                    if name != result.tool_name() {
                        return Err(invalid(format!("{kind} block for `{id}` answers a `{name}` call")));
                    }
                    results.push(
                        replayed_tool_result(upstream_tool_use_id(id).unwrap_or_default(), &input, &result, self.key)
                            .map_err(|failure| match failure {
                            ReplayFailure::Tampered => invalid(format!(
                                "{kind} block for `{id}` was modified or was not issued by this gateway"
                            )),
                            ReplayFailure::InvalidInput => {
                                invalid(format!("server_tool_use `{id}` no longer carries the search it ran"))
                            }
                        })?,
                    );
                    continue;
                }
                NativeBlock::Call(call) => {
                    let ServerToolUseBlock { id, name, input, .. } = call;
                    if !matches!(name.as_str(), WEB_SEARCH_TOOL_NAME | WEB_FETCH_TOOL_NAME) {
                        return Err(invalid(format!(
                            "server_tool_use `{id}` names `{name}`, which the gateway does not run"
                        )));
                    }
                    if !self.seen.insert(id.clone()) {
                        return Err(invalid(format!("server_tool_use id `{id}` appears more than once")));
                    }
                    let block = project_call(KnownContentBlock::ToolUse {
                        id: upstream_tool_use_id(&id).unwrap_or_default().to_owned(),
                        name: name.clone(),
                        input: RequestField::Value(input.clone()),
                        cache_control: RequestField::Missing,
                        extra: HashMap::new(),
                    })?;
                    open.insert(id, (name, input));
                    block
                }
                NativeBlock::Content(block) => block,
            };
            if !results.is_empty() {
                rounds.push((std::mem::take(&mut content), std::mem::take(&mut results)));
            }
            content.push(block);
        }
        if let Some((id, (name, _))) = open.into_iter().next() {
            return Err(invalid(format!(
                "`{name}` tool use with id `{id}` was found without a corresponding `{name}_tool_result` block"
            )));
        }
        self.ends_with_results = !results.is_empty();
        if !content.is_empty() || self.ends_with_results {
            rounds.push((content, results));
        }
        Ok(rounds)
    }
}

enum NativeBlock<B> {
    Call(ServerToolUseBlock),
    Result(ServerToolResultBlock),
    Content(B),
}

impl NativeBlock<Value> {
    fn from_proxy(block: Value) -> ExecutorResult<Self> {
        match raw_gateway_kind(&block) {
            Some("server_tool_use") => serde_json::from_value(block)
                .map(Self::Call)
                .map_err(|error| invalid(format!("invalid gateway server_tool_use block: {error}"))),
            Some(kind) => {
                let kind = kind.to_owned();
                serde_json::from_value(block)
                    .map(Self::Result)
                    .map_err(|error| invalid(format!("invalid gateway {kind} block: {error}")))
            }
            None => Ok(Self::Content(block)),
        }
    }
}

impl NativeBlock<ContentBlock> {
    fn from_history(block: ContentBlock) -> ExecutorResult<Self> {
        if gateway_id(&block).is_none() {
            return Ok(Self::Content(block));
        }
        match block {
            ContentBlock::Known(KnownContentBlock::ServerToolUse { id, name, input, .. }) => Ok(Self::Call(
                ServerToolUseBlock::new(id, name, input.into_option().unwrap_or(Value::Null)),
            )),
            ContentBlock::Known(KnownContentBlock::WebSearchToolResult(fields)) => Ok(Self::Result(parse_result(
                fields,
                "web_search_tool_result",
                |tool_use_id, content| ServerToolResultBlock::WebSearchToolResult { tool_use_id, content },
            )?)),
            ContentBlock::Known(KnownContentBlock::WebFetchToolResult(fields)) => Ok(Self::Result(parse_result(
                fields,
                "web_fetch_tool_result",
                |tool_use_id, content| ServerToolResultBlock::WebFetchToolResult { tool_use_id, content },
            )?)),
            ContentBlock::Provider(block) => {
                let value = serde_json::to_value(&block)?;
                if block.kind == "server_tool_use" {
                    serde_json::from_value(value).map(Self::Call)
                } else {
                    serde_json::from_value(value).map(Self::Result)
                }
                .map_err(|error| invalid(format!("invalid gateway {} block: {error}", block.kind)))
            }
            other @ (ContentBlock::Known(_) | ContentBlock::Upstream(_)) => Ok(Self::Content(other)),
        }
    }
}

fn parse_result<T: serde::de::DeserializeOwned>(
    fields: ServerResultFields,
    kind: &str,
    build: impl FnOnce(String, T) -> ServerToolResultBlock,
) -> ExecutorResult<ServerToolResultBlock> {
    let content = match fields.content {
        RequestField::Missing => Err(serde::de::Error::missing_field("content")),
        RequestField::Null => serde_json::from_value(Value::Null),
        RequestField::Value(content) => serde_json::from_value(content),
    }
    .map_err(|error| invalid(format!("invalid gateway {kind} block: {error}")))?;
    Ok(build(fields.tool_use_id, content))
}

fn invalid(message: String) -> ExecutorError {
    ExecutorError::InvalidRequest(message)
}
