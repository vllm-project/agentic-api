//! Bounded stage attributes and outbound W3C context propagation.

use opentelemetry::propagation::Injector;
use tracing::{Span, field, info_span};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::tool::ToolType;
use crate::types::inference::InferenceAttempt;
use crate::types::request_response::RequestPayload;

#[derive(Clone, Copy)]
pub(crate) enum CompactionTrigger {
    ContextManagement,
    InputItem,
    Explicit,
}

impl CompactionTrigger {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ContextManagement => "context_management",
            Self::InputItem => "input_item",
            Self::Explicit => "explicit",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum StateSource {
    None,
    PreviousResponse,
    Conversation,
}

impl StateSource {
    pub(crate) fn from_request(request: &RequestPayload) -> Self {
        if request.conversation.is_some() {
            Self::Conversation
        } else if request.previous_response_id.is_some() {
            Self::PreviousResponse
        } else {
            Self::None
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PreviousResponse => "previous_response",
            Self::Conversation => "conversation",
        }
    }
}

/// The `agentic.tool.type` value for a tool the gateway executes. The client runs every other search, so a search
/// executed here is the hosted one.
pub(crate) const fn tool_type(kind: ToolType) -> &'static str {
    match kind {
        ToolType::Function => "function",
        ToolType::ToolSearch => "hosted_tool_search",
        ToolType::Custom => "custom",
        ToolType::Shell => "shell",
        ToolType::Computer => "computer",
        ToolType::CodexNamespace => "codex_namespace",
        ToolType::Mcp => "mcp",
        ToolType::WebSearch => "web_search",
        ToolType::WebFetch => "web_fetch",
        ToolType::FileSearch => "file_search",
        ToolType::CodeInterpreter => "code_interpreter",
    }
}

pub(crate) fn inference_round(round: usize) -> Span {
    info_span!(
        "agentic.inference_round",
        agentic.inference.round = i64::try_from(round).unwrap_or(i64::MAX)
    )
}

/// Local event under the calling round or compaction. Keep unique IDs out of
/// OpenTelemetry attributes and metric dimensions.
pub(crate) fn inference_dispatch(attempt: InferenceAttempt) {
    tracing::debug!(
        name: "agentic.inference.dispatch",
        operation_id = %attempt.operation_id,
        attempt_id = %attempt.attempt_id,
        "Dispatching Responses inference"
    );
}

pub(crate) fn http_client(url: &str) -> Span {
    let span = info_span!(
        "http.client.request",
        otel.kind = "client",
        http.request.method = "POST",
        server.address = field::Empty,
        server.port = field::Empty,
        http.response.status_code = field::Empty,
        error.r#type = field::Empty,
        otel.status_code = field::Empty,
    );
    if let Ok(url) = url::Url::parse(url) {
        if let Some(host) = url.host_str() {
            span.record("server.address", host);
        }
        if let Some(port) = url.port_or_known_default() {
            span.record("server.port", i64::from(port));
        }
    }
    span
}

struct HeaderInjector<'a>(&'a mut http::HeaderMap);

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(key), Ok(value)) = (http::HeaderName::try_from(key), http::HeaderValue::try_from(value)) {
            self.0.insert(key, value);
        }
    }
}

/// Replace caller context with the active gateway span, including when export is disabled.
pub(crate) fn inject_context(headers: &mut http::HeaderMap) {
    headers.remove("traceparent");
    headers.remove("tracestate");
    let context = Span::current().context();
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&context, &mut HeaderInjector(headers));
    });
}

#[cfg(test)]
mod tests {
    use super::tool_type;
    use crate::tool::ToolType;

    /// The gateway executes only hosted searches, under the documented `hosted_tool_search` value.
    #[test]
    fn an_executed_search_is_labelled_hosted() {
        assert_eq!(tool_type(ToolType::ToolSearch), "hosted_tool_search");
    }
}
