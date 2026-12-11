//! Binding and routing for tools declared through the Anthropic Messages API.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::tool::{ToolRegistry, ToolType};
use crate::types::event::MessageStatus;
use crate::types::io::output::FunctionToolCall;
use crate::types::messages::ToolParam;
use crate::types::messages::tools::{NATIVE_WEB_FETCH_VERSIONS, NATIVE_WEB_SEARCH_VERSIONS};
use crate::types::tools::names::{WEB_FETCH_TOOL_NAME, WEB_SEARCH_TOOL_NAME};

/// Only model-emitted `tool_use` blocks participate in the gateway tool loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoundBlockKind {
    Other,
    ClientTool,
    GatewayTool,
    McpTool,
}

impl RoundBlockKind {
    pub(crate) fn classify(block: &Value, registry: &ToolRegistry, map: &GatewayToolMap) -> Self {
        if block["type"] != "tool_use" {
            return Self::Other;
        }
        Self::for_tool_name(block["name"].as_str().unwrap_or_default(), registry, map)
    }

    pub(crate) fn for_tool_name(name: &str, registry: &ToolRegistry, map: &GatewayToolMap) -> Self {
        if registry.mcp_tool(name).is_some() {
            Self::McpTool
        } else if registry.is_gateway_owned_name(map.canonical_executor(name).unwrap_or(name)) {
            Self::GatewayTool
        } else {
            Self::ClientTool
        }
    }

    pub(crate) fn is_gateway(self) -> bool {
        matches!(self, Self::GatewayTool | Self::McpTool)
    }
}

/// Env var naming the native server-tool versions the upstream endpoint runs
/// itself, e.g. `MESSAGES_UPSTREAM_SERVER_TOOLS=web_search_20250305`. Empty by
/// default: every supported native declaration is rewritten into a function
/// tool and run by the gateway. See [`UpstreamServerTools`].
pub const UPSTREAM_SERVER_TOOLS_ENV: &str = "MESSAGES_UPSTREAM_SERVER_TOOLS";

/// The native server-tool versions the configured upstream executes itself,
/// rather than the gateway.
///
/// A listed declaration is forwarded to the upstream unchanged — its `type`,
/// settings, calls, and result blocks all pass through — and the gateway does
/// not bind an executor for it. A declaration the gateway still runs is
/// rewritten and executed exactly as without this policy. The decision is per
/// declared version, so one request can mix both owners.
///
/// Only versions the gateway itself supports can be listed: a typo fails at
/// configuration load instead of silently falling back to gateway execution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpstreamServerTools {
    /// Native tool `type` names the upstream runs itself.
    types: HashSet<String>,
}

impl UpstreamServerTools {
    /// Parse the `MESSAGES_UPSTREAM_SERVER_TOOLS` value: a comma-separated
    /// list of supported native tool types. Whitespace is trimmed and empty
    /// entries ignored.
    ///
    /// # Errors
    /// Returns a message naming the offending entry and the supported types
    /// when an entry is not a version the gateway recognises.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let supported: Vec<&str> = NATIVE_WEB_SEARCH_VERSIONS
            .iter()
            .chain(NATIVE_WEB_FETCH_VERSIONS.iter())
            .map(|version| version.type_name)
            .collect();
        let mut types = HashSet::new();
        for entry in crate::utils::split_comma_list(raw) {
            if !supported.contains(&entry) {
                return Err(format!(
                    "unknown native server tool '{entry}' in {UPSTREAM_SERVER_TOOLS_ENV}; \
                     supported types are {}",
                    supported.join(", ")
                ));
            }
            types.insert(entry.to_owned());
        }
        Ok(Self { types })
    }

    /// Whether the upstream runs a declaration of `tool_type` itself.
    #[must_use]
    pub fn contains(&self, tool_type: Option<&str>) -> bool {
        tool_type.is_some_and(|tool_type| self.types.contains(tool_type))
    }

    /// Whether no version is listed as upstream-run.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
    }
}

/// Whether a declared tool `type` names a native web-fetch server tool, of
/// any version. Version support is decided when the request is normalized.
#[must_use]
pub fn is_native_web_fetch_type(tool_type: Option<&str>) -> bool {
    tool_type.is_some_and(|tool_type| tool_type.starts_with("web_fetch_"))
}

/// Resolves Messages tool names to gateway executors. The built-in `web_search`
/// is recognized directly. Client names such as Claude Code's `WebSearch` need
/// an operator-configured alias. A native `web_fetch` is gateway-owned only if
/// the request's registry bound it to the gateway.
#[derive(Clone, Debug, Default)]
pub struct GatewayToolMap {
    /// client tool name (as the model calls it) → canonical executor key.
    aliases: HashMap<String, String>,
    /// Whether `web_fetch` is gateway-owned for this request. Never an
    /// operator setting: a plain function named `web_fetch` is the client's.
    web_fetch: bool,
}

impl GatewayToolMap {
    /// The operator aliases plus the native web-fetch binding resolved for this request.
    pub(crate) fn for_registry(&self, registry: &ToolRegistry) -> Self {
        let owned = registry
            .lookup(WEB_FETCH_TOOL_NAME)
            .is_some_and(|entry| entry.tool_type == ToolType::WebFetch && entry.ownership.is_gateway());
        self.clone().with_web_fetch_owned(owned)
    }

    /// Build from `name=executor` pairs (e.g. `WebSearch=web_search`). Pairs
    /// naming an unknown executor are skipped. Whitespace is trimmed.
    #[must_use]
    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let aliases = pairs
            .into_iter()
            .map(|(name, exec)| (name.trim(), exec.trim()))
            .filter(|(name, exec)| !name.is_empty() && *exec == WEB_SEARCH_TOOL_NAME)
            .map(|(name, exec)| (name.to_owned(), exec.to_owned()))
            .collect();
        Self {
            aliases,
            web_fetch: false,
        }
    }

    /// Parse the `MESSAGES_GATEWAY_TOOL_ALIASES` env format:
    /// `"WebSearch=web_search,OtherName=web_search"`.
    #[must_use]
    pub fn from_env_str(raw: &str) -> Self {
        let pairs: Vec<(&str, &str)> = raw.split(',').filter_map(|kv| kv.split_once('=')).collect();
        Self::from_pairs(pairs)
    }

    /// The map for one request, with `web_fetch` gateway-owned or not. The
    /// Messages loop derives `owned` from the request-scoped registry, so the
    /// decision lives with the resolved registry entries, not here.
    #[must_use]
    pub fn with_web_fetch_owned(mut self, owned: bool) -> Self {
        self.web_fetch = owned;
        self
    }

    /// The canonical executor key for a declared tool name, if it is
    /// gateway-owned: the built-in `web_search`, or a configured alias.
    #[must_use]
    pub fn canonical_executor(&self, name: &str) -> Option<&str> {
        if name == WEB_SEARCH_TOOL_NAME {
            Some(WEB_SEARCH_TOOL_NAME)
        } else if self.web_fetch && name == WEB_FETCH_TOOL_NAME {
            Some(WEB_FETCH_TOOL_NAME)
        } else {
            self.aliases.get(name).map(String::as_str)
        }
    }

    #[must_use]
    pub fn is_gateway_owned(&self, name: &str) -> bool {
        self.canonical_executor(name).is_some()
    }
}

/// True if the request declares at least one gateway-owned tool — the routing
/// gate that decides loop vs. transparent proxy. Gateway ownership is resolved
/// against the operator-configured [`GatewayToolMap`], plus the native server
/// tools the gateway runs; a native version listed in [`UpstreamServerTools`]
/// stays with the upstream and never routes here by itself.
#[must_use]
pub fn has_gateway_tool(tools: Option<&Vec<ToolParam>>, map: &GatewayToolMap, upstream: &UpstreamServerTools) -> bool {
    tools.is_some_and(|tools| {
        tools.iter().any(|tool| {
            if upstream.contains(tool.tool_type()) {
                return false;
            }
            matches!(tool, ToolParam::McpToolset(_))
                || tool.name().is_some_and(|name| map.is_gateway_owned(name))
                || is_native_web_fetch_type(tool.tool_type())
        })
    })
}

/// Project an Anthropic call into the gateway executor's schema. Preserve the
/// tool-use ID for result pairing and translate arguments for configured aliases.
#[must_use]
pub fn tool_use_to_call(id: &str, name: &str, input: &Value, map: &GatewayToolMap) -> FunctionToolCall {
    let canonical = map.canonical_executor(name).unwrap_or(name);
    let arguments = if canonical == WEB_SEARCH_TOOL_NAME && name != WEB_SEARCH_TOOL_NAME {
        adapt_web_search_input(input).to_string()
    } else {
        input.to_string()
    };
    FunctionToolCall {
        async_execution: false,
        agent: None,
        id: id.to_owned(),
        call_id: id.to_owned(),
        name: canonical.to_owned(),
        namespace: None,
        arguments,
        status: MessageStatus::Completed,
    }
}

/// Adapt a client web-search tool's arguments to the gateway `web_search`
/// executor's schema. Claude Code's `WebSearch` uses `allowed_domains` /
/// `blocked_domains`; the executor uses `include_domains` / `exclude_domains`.
/// `query` and any executor-native fields pass through; fields the executor does
/// not model are dropped (it ignores unknown keys).
///
/// Limitation: the executor rejects `include_domains` combined with
/// `exclude_domains` (see `tool::web_search`). Claude Code's schema allows both
/// `allowed_domains` and `blocked_domains` at once; a call that sets both yields
/// an error `tool_result` (fed back to the model — graceful, not a failure).
/// Not worked around here so the constraint stays in one place (the executor).
#[must_use]
fn adapt_web_search_input(input: &Value) -> Value {
    let Some(obj) = input.as_object() else {
        return input.clone();
    };
    let mut out = obj.clone();
    if let Some(v) = out.remove("allowed_domains") {
        out.entry("include_domains").or_insert(v);
    }
    if let Some(v) = out.remove("blocked_domains") {
        out.entry("exclude_domains").or_insert(v);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::messages::GatewayToolResult;
    use crate::types::messages::request::MessagesRequest;
    use serde_json::json;

    fn has_gateway_tool(tools: Option<&Vec<ToolParam>>, map: &GatewayToolMap) -> bool {
        super::has_gateway_tool(tools, map, &UpstreamServerTools::default())
    }

    fn tools_of(json_req: Value) -> Option<Vec<ToolParam>> {
        serde_json::from_value::<MessagesRequest>(json_req)
            .unwrap()
            .tools
            .into_option()
    }

    /// Default map: only the built-in `web_search` executor, no aliases.
    fn default_map() -> GatewayToolMap {
        GatewayToolMap::default()
    }

    /// Map with Claude Code's `WebSearch` aliased to the `web_search` executor.
    fn alias_map() -> GatewayToolMap {
        GatewayToolMap::from_pairs([("WebSearch", "web_search")])
    }

    #[test]
    fn web_search_is_gateway_owned() {
        let map = default_map();
        assert!(map.is_gateway_owned("web_search"));
        assert!(!map.is_gateway_owned("get_weather"));

        let tools = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"name": "web_search", "input_schema": {"type": "object"}}]
        }));
        assert!(has_gateway_tool(tools.as_ref(), &map));
    }

    #[test]
    fn custom_tool_stays_client_owned() {
        let map = default_map();
        let tools = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"name": "get_weather", "description": "local", "input_schema": {"type": "object"}}]
        }));
        assert!(!has_gateway_tool(tools.as_ref(), &map));
    }

    #[test]
    fn mixed_tools_take_the_loop() {
        let map = default_map();
        let tools = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [
                {"name": "web_search", "input_schema": {"type": "object"}},
                {"name": "get_weather", "input_schema": {"type": "object"}}
            ]
        }));
        assert!(has_gateway_tool(tools.as_ref(), &map));
    }

    #[test]
    fn no_tools_is_not_gateway() {
        assert!(!has_gateway_tool(None, &default_map()));
    }

    // Claude Code declares its web search as a client function `WebSearch`. With
    // no alias configured it stays client-owned; with the alias it becomes
    // gateway-owned and maps to the WebSearch gateway variant.
    #[test]
    fn claude_code_websearch_is_client_owned_by_default_gateway_when_aliased() {
        let tools = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"name": "WebSearch", "description": "Search the web.",
                       "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}}}]
        }));
        // Default: not gateway-owned (doctrine default — unless configured).
        assert!(!has_gateway_tool(tools.as_ref(), &default_map()));
        // Aliased: gateway-owned, dispatching to the web_search executor.
        let map = alias_map();
        assert!(map.is_gateway_owned("WebSearch"));
        assert_eq!(map.canonical_executor("WebSearch"), Some("web_search"));
        assert!(has_gateway_tool(tools.as_ref(), &map));
    }

    #[test]
    fn gateway_tool_map_from_env_str_and_rejects_unknown_executor() {
        let map = GatewayToolMap::from_env_str("WebSearch=web_search, Foo=web_search");
        assert!(map.is_gateway_owned("WebSearch"));
        assert!(map.is_gateway_owned("Foo"));
        // An alias pointing at an unknown executor is dropped.
        let bad = GatewayToolMap::from_env_str("X=not_a_real_executor");
        assert!(!bad.is_gateway_owned("X"));
    }

    // A configured alias canonicalises the dispatch name AND adapts args
    // (allowed_domains -> include_domains) so Claude Code's WebSearch schema
    // reaches the web_search executor correctly.
    #[test]
    fn aliased_tool_use_canonicalises_name_and_adapts_args() {
        let call = tool_use_to_call(
            "toolu_cc",
            "WebSearch",
            &json!({"query": "rust", "allowed_domains": ["rust-lang.org"], "blocked_domains": ["spam.com"]}),
            &alias_map(),
        );
        assert_eq!(call.name, "web_search", "alias canonicalised to executor key");
        let args: Value = serde_json::from_str(&call.arguments).unwrap();
        assert_eq!(args["query"], "rust");
        assert_eq!(
            args["include_domains"],
            json!(["rust-lang.org"]),
            "allowed_domains adapted"
        );
        assert_eq!(args["exclude_domains"], json!(["spam.com"]), "blocked_domains adapted");
        assert!(args.get("allowed_domains").is_none(), "CC field renamed away");
    }

    #[test]
    fn search_argument_aliases_apply_only_to_alias_calls_and_prefer_canonical_fields() {
        let input = json!({"query": "x", "allowed_domains": ["other.com"], "include_domains": ["a.com"]});
        let map = alias_map();
        let alias = tool_use_to_call("c", "WebSearch", &input, &map);
        assert_eq!(
            serde_json::from_str::<Value>(&alias.arguments).unwrap(),
            json!({"query": "x", "include_domains": ["a.com"]})
        );
        let native = tool_use_to_call("c", "web_search", &input, &map);
        assert_eq!(serde_json::from_str::<Value>(&native.arguments).unwrap(), input);
    }

    #[test]
    fn upstream_server_tools_policy_lists_versions_the_gateway_skips() {
        assert!(UpstreamServerTools::parse("").unwrap().is_empty());
        assert!(UpstreamServerTools::parse(" , ").unwrap().is_empty());
        let upstream = UpstreamServerTools::parse(" web_search_20250305 , web_fetch_20250910 ").unwrap();
        assert!(upstream.contains(Some("web_search_20250305")));
        assert!(upstream.contains(Some("web_fetch_20250910")));
        assert!(!upstream.contains(Some("web_search_20260209")));
        assert!(!upstream.contains(None));
        let error = UpstreamServerTools::parse("web_search_20250305,not_a_tool").unwrap_err();
        assert!(error.contains("not_a_tool"), "{error}");
        assert!(error.contains("web_search_20250305"), "lists supported types: {error}");
        assert!(error.contains(UPSTREAM_SERVER_TOOLS_ENV), "{error}");

        // A version the upstream runs itself does not route to the gateway.
        let tools = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"type": "web_search_20250305", "name": "web_search"}]
        }));
        assert!(has_gateway_tool(tools.as_ref(), &default_map()));
        assert!(!super::has_gateway_tool(tools.as_ref(), &default_map(), &upstream));

        let fetches = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"type": "web_fetch_20250910", "name": "web_fetch"}]
        }));
        assert!(has_gateway_tool(fetches.as_ref(), &default_map()));
        assert!(!super::has_gateway_tool(fetches.as_ref(), &default_map(), &upstream));

        // A mixed request still routes: only the gateway-run declaration counts.
        let mixed = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"type": "web_fetch_20260318", "name": "web_fetch",
                 "allowed_callers": ["direct"]}
            ]
        }));
        assert!(super::has_gateway_tool(mixed.as_ref(), &default_map(), &upstream));

        // An operator alias stays gateway-owned next to an upstream tool.
        let aliased = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"name": "WebSearch", "input_schema": {"type": "object"}}
            ]
        }));
        assert!(super::has_gateway_tool(aliased.as_ref(), &alias_map(), &upstream));

        let connector = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [
                {"type": "web_search_20250305", "name": "web_search"},
                {"type": "mcp_toolset", "mcp_server_name": "counter"}
            ]
        }));
        assert!(super::has_gateway_tool(connector.as_ref(), &default_map(), &upstream));
    }

    // M1 + M3: tool_use object args -> stringified; id seeds id + call_id.
    #[test]
    fn tool_use_maps_to_function_call() {
        // M1 + M3: tool_use object args -> stringified; id seeds id + call_id.
        let call = tool_use_to_call("toolu_1", "web_search", &json!({"query": "rust"}), &default_map());
        assert_eq!(call.id, "toolu_1");
        assert_eq!(call.call_id, "toolu_1");
        assert_eq!(call.name, "web_search");
        let args: Value = serde_json::from_str(&call.arguments).unwrap();
        assert_eq!(args["query"], "rust");
    }

    #[test]
    fn tool_result_block_pairs_by_id() {
        let block = serde_json::to_value(GatewayToolResult::new("toolu_1", "the answer".to_owned(), false)).unwrap();
        assert_eq!(block["type"], "tool_result");
        assert_eq!(block["tool_use_id"], "toolu_1");
        assert_eq!(block["content"], "the answer");
        assert_eq!(block["is_error"], false);
        // Error results carry is_error: true (F4).
        let error = serde_json::to_value(GatewayToolResult::new("t", "bad args".to_owned(), true)).unwrap();
        assert_eq!(error["is_error"], true);
    }

    #[test]
    fn a_native_web_fetch_declaration_routes_to_the_loop() {
        let tools = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"type": "web_fetch_20250910", "name": "web_fetch", "max_uses": 2,
                       "allowed_domains": ["example.com"], "max_content_tokens": 5000}]
        }));
        let map = default_map();
        assert!(
            !map.is_gateway_owned("web_fetch"),
            "the operator map alone never owns web_fetch"
        );
        assert!(
            has_gateway_tool(tools.as_ref(), &map),
            "a native declaration takes the loop"
        );

        // Ownership for the loop comes from the registry, through the adapter.
        let owned = map.clone().with_web_fetch_owned(true);
        assert_eq!(owned.canonical_executor("web_fetch"), Some("web_fetch"));
        assert!(owned.is_gateway_owned("web_search"), "web_search stays recognised");
        assert!(!map.clone().with_web_fetch_owned(false).is_gateway_owned("web_fetch"));

        // Any web_fetch_* version routes to the loop; the version itself is
        // judged when the request is normalized.
        let later = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"type": "web_fetch_20260318", "name": "web_fetch"}]
        }));
        assert!(has_gateway_tool(later.as_ref(), &map));
        // Operator aliases cannot point at web_fetch.
        assert!(!GatewayToolMap::from_env_str("WebFetch=web_fetch").is_gateway_owned("WebFetch"));
    }

    #[test]
    fn a_plain_function_named_web_fetch_stays_client_owned() {
        let tools = tools_of(json!({
            "model": "m", "max_tokens": 10, "messages": [],
            "tools": [{"name": "web_fetch", "input_schema": {"type": "object"}}]
        }));
        assert!(!has_gateway_tool(tools.as_ref(), &default_map()));
        let map = default_map();
        assert!(!map.is_gateway_owned("web_fetch"));
    }

    #[test]
    fn web_fetch_calls_dispatch_under_their_own_name_without_adaptation() {
        let map = default_map().with_web_fetch_owned(true);
        let call = tool_use_to_call("toolu_f", "web_fetch", &json!({"url": "https://example.com/a"}), &map);
        assert_eq!(call.name, "web_fetch");
        assert_eq!(call.call_id, "toolu_f");
        let args: Value = serde_json::from_str(&call.arguments).unwrap();
        assert_eq!(args["url"], "https://example.com/a");
    }
}
