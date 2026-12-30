mod client_action;
mod history;
mod hosted_search;
mod mcp_listing;

use std::collections::HashMap;
mod file_search;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::future::{Future, ready};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::catalog::ToolCatalog;
use super::code_interpreter::CodeInterpreterHandler;
use super::codex::insert_namespace_entries;
use super::computer::insert_computer_entry;
use super::custom::{CustomHandler, CustomToolMap, insert_custom_entry};
use super::declaration::ToolDeclaration;
use super::executors::GatewayExecutors;
use super::function::insert_function_entry;
use super::mcp::registry::{apply_tool_filter, insert_discovered_mcp_entry};
use super::normalize::code_interpreter_unavailable_error;
use super::ownership::{GatewayBinding, ToolOwnership};
use super::shell::insert_shell_entry;
use super::web_fetch::insert_web_fetch_entry;
use super::web_search::insert_web_search_entry;
use super::{CodexNamespaceHandler, McpHandler, NamespaceMap, ToolError, ToolOutput};
use history::{insert_history_entries, insert_memory_entries};
use hosted_search::insert_tool_search_entry;

use crate::types::io::ResponsesInput;
use crate::types::io::output::{FunctionToolCall, McpListTools};
use crate::types::tools::names::{CODE_INTERPRETER_FUNCTION_NAME, TOOL_SEARCH_NAME};
use crate::types::tools::{CodeInterpreterToolParam, WebFetchToolParam};

const MAX_MCP_SERVERS_PER_REQUEST: usize = 64;
const MAX_DISCOVERED_MCP_TOOLS_PER_REQUEST: usize = 128;
pub(crate) const MAX_MCP_DISCOVERY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolType {
    Function,
    /// Tool search, run by the client or by the gateway as its declaration's `execution` says; the registry
    /// entry's ownership records which.
    ToolSearch,
    Custom,
    Shell,
    Computer,
    CodexNamespace,
    Mcp,
    /// Internal routing discriminant. Serializes as `"web_search"`.
    /// Note: the corresponding `ResponsesTool` wire tag is `"web_search_preview"`.
    /// `ToolType` is not used in wire-facing types so the names differ intentionally.
    WebSearch,
    /// Gateway-executed page fetch, declared only through the Messages seam.
    WebFetch,
    FileSearch,
    CodeInterpreter,
    History,
    Memory,
}

impl ToolType {
    #[must_use]
    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Function => "function tool",
            Self::ToolSearch => "tool search",
            Self::Custom => "custom tool",
            Self::Shell => "shell tool",
            Self::Computer => "computer tool",
            Self::CodexNamespace => "Codex namespace tool",
            Self::Mcp => "MCP tool",
            Self::WebSearch => "web search tool",
            Self::WebFetch => "web fetch tool",
            Self::FileSearch => "file search tool",
            Self::CodeInterpreter => "code interpreter tool",
            Self::History => "history tool",
            Self::Memory => "memory tool",
        }
    }

    /// Whether this kind of tool is gateway-owned by design, independent of
    /// any specific registry entry. Used before a `ToolEntry` exists (e.g.
    /// classifying a raw declaration); once an entry exists, prefer
    /// `ToolOwnership::is_gateway` on it directly.
    #[must_use]
    pub const fn is_gateway_owned(self) -> bool {
        !matches!(
            self,
            Self::Function | Self::ToolSearch | Self::Custom | Self::Shell | Self::Computer | Self::CodexNamespace
        )
    }
}

/// Per-request routing entry keyed by the tool name the model will call.
#[derive(Clone)]
pub struct ToolEntry {
    pub tool_type: ToolType,
    /// For MCP tools: which server this tool belongs to.
    pub server_label: Option<String>,
    pub ownership: ToolOwnership,
    /// The declaration is async: the model continues without waiting for this tool's output.
    /// Only client-owned function, custom, and namespace member entries can be async.
    pub async_execution: bool,
}

impl std::fmt::Debug for ToolEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolEntry")
            .field("tool_type", &self.tool_type)
            .field("server_label", &self.server_label)
            .field("is_gateway", &self.ownership.is_gateway())
            .field("async_execution", &self.async_execution)
            .finish()
    }
}

impl ToolEntry {
    /// Builds a client-owned entry using the declaration-level ownership default.
    pub(crate) fn client(tool_type: ToolType, server_label: Option<String>) -> Self {
        debug_assert!(!tool_type.is_gateway_owned());
        Self {
            tool_type,
            server_label,
            ownership: ToolOwnership::Client,
            async_execution: false,
        }
    }

    /// Builds a gateway-owned entry. `binding` is `None` for tool types that
    /// are gateway-owned in principle but have no executor yet.
    pub(crate) fn gateway(tool_type: ToolType, server_label: Option<String>, binding: Option<GatewayBinding>) -> Self {
        debug_assert!(tool_type.is_gateway_owned());
        Self {
            tool_type,
            server_label,
            ownership: ToolOwnership::Gateway(binding),
            async_execution: false,
        }
    }

    /// Marks a client-owned entry async, as its declaration requests.
    #[must_use]
    pub(crate) fn with_async_execution(mut self, async_execution: bool) -> Self {
        debug_assert!(!async_execution || matches!(self.ownership, ToolOwnership::Client));
        self.async_execution = async_execution;
        self
    }
}

/// The declarations as the registry keys them, checked before anything is registered or discovered: the catalog's
/// name rule first, then namespace members renamed to the flat, model-visible names the model calls (as the upstream
/// request renames them), MCP server labels and count, and code interpreter declarations.
fn resolve_declarations(tools: &[ToolDeclaration]) -> Result<Vec<ToolDeclaration>, ToolError> {
    ToolCatalog::validate_declared_names(tools)?;
    let resolved_tools = CodexNamespaceHandler.resolve_namespace_members(tools)?;
    McpHandler::validate_server_labels(&resolved_tools)?;
    validate_mcp_server_count(&resolved_tools)?;
    CodeInterpreterHandler::validate_declarations(&resolved_tools)?;
    Ok(resolved_tools)
}

fn insert_unique_tool_entries(
    entries: &mut HashMap<String, ToolEntry>,
    insert: impl FnOnce(&mut HashMap<String, ToolEntry>),
) -> Result<(), ToolError> {
    let mut resolved = HashMap::new();
    insert(&mut resolved);
    for (name, entry) in resolved {
        match entries.entry(name) {
            Entry::Occupied(existing) => {
                return Err(ToolError::Config(format!(
                    "{} registry name '{}' conflicts with existing {}",
                    entry.tool_type.description(),
                    existing.key(),
                    existing.get().tool_type.description()
                )));
            }
            Entry::Vacant(vacant) => {
                vacant.insert(entry);
            }
        }
    }
    Ok(())
}

pub struct GatewayDispatchResult {
    pub tool_type: ToolType,
    pub output: Result<ToolOutput, ToolError>,
}

fn insert_code_interpreter_entry(
    entries: &mut HashMap<String, ToolEntry>,
    executors: &GatewayExecutors,
    param: &CodeInterpreterToolParam,
) -> Result<(), ToolError> {
    let executor = executors
        .code_interpreter_executor()
        .ok_or_else(code_interpreter_unavailable_error)?;
    insert_unique_tool_entries(entries, |resolved| {
        resolved.insert(
            CODE_INTERPRETER_FUNCTION_NAME.to_owned(),
            ToolEntry::gateway(
                ToolType::CodeInterpreter,
                None,
                Some(GatewayBinding::new(executor, param.clone())),
            ),
        );
    })
}

/// Binds the operator-enabled `web_fetch` executor to a Messages declaration;
/// a disabled executor fails the request before an entry exists.
fn insert_web_fetch_binding(
    entries: &mut HashMap<String, ToolEntry>,
    executors: &GatewayExecutors,
    param: &WebFetchToolParam,
) -> Result<(), ToolError> {
    let executor = executors.require_web_fetch()?;
    insert_unique_tool_entries(entries, |resolved| insert_web_fetch_entry(resolved, param, executor))
}

/// Request-scoped registry built from `RequestPayload.tools`.
/// Maps the name the LLM sees → routing metadata.
#[derive(Debug, Default, Clone)]
pub struct ToolRegistry {
    entries: HashMap<String, ToolEntry>,

    /// Original namespace lookup facts, built once from the declared tools.
    namespace_map: Option<NamespaceMap>,

    /// Maps normalized custom function names back to their public declarations
    /// for response lifecycle metadata restoration.
    custom_tool_map: Option<CustomToolMap>,

    /// MCP tool-list items grouped by server label. Current discovery is stored
    /// first while building and rehydrated historical records are appended.
    /// Insertion order preserves the MCP declaration order for public output.
    mcp_list_tools_items: IndexMap<String, Vec<McpListTools>>,

    /// The request's tool catalog, which the registry owns for the response when tool search is active.
    tool_search: Option<hosted_search::RegistryToolSearch>,
}

impl ToolRegistry {
    /// Build a registry from declared tools and attach gateway handlers for dispatchable tool types.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Config`] when Codex namespace member flattening
    /// would collide with another declared tool name, when discovered MCP
    /// tools derive the same internal model-visible name, or when an MCP
    /// declaration is itself invalid (for example, a request tries to
    /// override a gateway-configured server's connection). Transient MCP
    /// discovery failures (the server could not be reached) are not
    /// returned as errors; they are recorded as failed [`McpListTools`]
    /// metadata. The Responses executor fails the request on such a record,
    /// as the Responses API does; other callers decide for themselves. Returns
    /// [`ToolError::Execution`] when discovered MCP metadata exceeds its byte
    /// or tool-count limit.
    pub async fn build_with_handlers(
        tools: &mut [ToolDeclaration],
        executors: &mut GatewayExecutors,
    ) -> Result<Self, ToolError> {
        let mut remaining = MAX_MCP_DISCOVERY_BYTES;
        Self::build_with_handlers_guarded(
            tools,
            executors,
            None,
            |bytes| {
                remaining = remaining.checked_sub(bytes).ok_or_else(|| {
                    ToolError::Execution(format!(
                        "MCP discovery metadata exceeded {MAX_MCP_DISCOVERY_BYTES} bytes"
                    ))
                })?;
                Ok(())
            },
            || ready(()),
        )
        .await
    }

    /// Builds a registry from current declarations and retained successful MCP listings.
    ///
    /// Charges metadata before registry insertion; generic callbacks keep executor error/policy types out of tools.
    pub(crate) async fn build_with_handlers_guarded<E, Acquire, AcquireFuture, Guard>(
        tools: &mut [ToolDeclaration],
        executors: &mut GatewayExecutors,
        history: Option<&ResponsesInput>,
        mut consume_materialized: impl FnMut(usize) -> Result<(), E>,
        mut acquire_materialization: Acquire,
    ) -> Result<Self, E>
    where
        E: From<ToolError>,
        Acquire: FnMut() -> AcquireFuture,
        AcquireFuture: Future<Output = Guard>,
    {
        let mut entries = HashMap::with_capacity(tools.len());
        let mut mcp_list_tools_items = IndexMap::<String, Vec<McpListTools>>::new();
        let mut discovered_mcp_tools = 0usize;
        let resolved_tools = resolve_declarations(tools)?;

        for (index, tool) in resolved_tools.iter().enumerate() {
            match tool {
                ToolDeclaration::Function(p) => {
                    insert_unique_tool_entries(&mut entries, |resolved| insert_function_entry(resolved, p))?;
                }
                ToolDeclaration::ToolSearch(param) => {
                    insert_unique_tool_entries(&mut entries, |resolved| {
                        insert_tool_search_entry(resolved, param);
                    })?;
                }
                ToolDeclaration::Mcp(p) => {
                    let _materialization_guard = acquire_materialization().await;
                    let listing = history.and_then(|input| McpHandler::reusable_listing(input, p));
                    let mut tool_set = match executors.mcp_server_tools(p, listing).await {
                        Ok(tool_set) => tool_set,
                        // Config errors mean the declaration is invalid; the client can fix it.
                        Err(error @ ToolError::Config(_)) => return Err(error.into()),
                        Err(error) => {
                            let list_tools_item = McpHandler::failed_list_tools_item(&p.server_label, &error);
                            consume_serialized(&list_tools_item, &mut consume_materialized)?;
                            mcp_list_tools_items
                                .entry(p.server_label.clone())
                                .or_default()
                                .push(list_tools_item);
                            continue;
                        }
                    };
                    apply_tool_filter(&mut tool_set, p);
                    let handlers = tool_set.discovered_handlers;
                    discovered_mcp_tools = discovered_mcp_tools.checked_add(handlers.len()).ok_or_else(|| {
                        E::from(ToolError::Execution(
                            "discovered MCP tool count overflowed the platform limit".to_owned(),
                        ))
                    })?;
                    if discovered_mcp_tools > MAX_DISCOVERED_MCP_TOOLS_PER_REQUEST {
                        return Err(ToolError::Execution(format!(
                            "request discovered {discovered_mcp_tools} MCP tools; at most {MAX_DISCOVERED_MCP_TOOLS_PER_REQUEST} discovered MCP tools are allowed"
                        ))
                        .into());
                    }
                    for handler in &handlers {
                        consume_serialized(&handler.param, &mut consume_materialized)?;
                    }
                    consume_serialized(&tool_set.list_tools_item, &mut consume_materialized)?;
                    mcp_list_tools_items
                        .entry(p.server_label.clone())
                        .or_default()
                        .push(tool_set.list_tools_item);
                    if let ToolDeclaration::Mcp(declared) = &mut tools[index] {
                        declared.discovered_tools = handlers.iter().map(|item| item.param.clone()).collect();
                    }
                    for discovered in handlers {
                        insert_unique_tool_entries(&mut entries, |resolved| {
                            insert_discovered_mcp_entry(resolved, discovered, p.require_approval.as_ref());
                        })?;
                    }
                }
                ToolDeclaration::WebSearch(p) => {
                    insert_unique_tool_entries(&mut entries, |resolved| {
                        insert_web_search_entry(resolved, p, executors.web_search_handler());
                    })?;
                }
                ToolDeclaration::WebFetch(p) => insert_web_fetch_binding(&mut entries, executors, p)?,
                ToolDeclaration::FileSearch(p) => file_search::insert_file_search_binding(&mut entries, executors, p)?,
                ToolDeclaration::History(_) => insert_unique_tool_entries(&mut entries, insert_history_entries)?,
                ToolDeclaration::Memory(_) => insert_unique_tool_entries(&mut entries, insert_memory_entries)?,
                ToolDeclaration::CodeInterpreter(param) => {
                    insert_code_interpreter_entry(&mut entries, executors, param)?;
                }
                ToolDeclaration::Shell(_) => {
                    insert_unique_tool_entries(&mut entries, |resolved| {
                        insert_shell_entry(resolved);
                    })?;
                }
                ToolDeclaration::Computer(_) => insert_unique_tool_entries(&mut entries, insert_computer_entry)?,
                ToolDeclaration::Namespace(p) => {
                    insert_unique_tool_entries(&mut entries, |resolved| insert_namespace_entries(resolved, p))?;
                }
                ToolDeclaration::Custom(p) => {
                    insert_unique_tool_entries(&mut entries, |resolved| insert_custom_entry(resolved, p))?;
                }
                ToolDeclaration::Unsupported => {
                    tracing::debug!("unsupported tool declared but skipped in registry");
                }
            }
        }

        let namespace_map = CodexNamespaceHandler.build_namespace_map((!tools.is_empty()).then_some(&*tools))?;
        let custom_tool_map = CustomHandler::build_tool_map(&*tools);

        Ok(Self {
            entries,
            namespace_map,
            custom_tool_map,
            mcp_list_tools_items,
            tool_search: None,
        })
    }

    pub(crate) fn namespace_map(&self) -> Option<&NamespaceMap> {
        self.namespace_map.as_ref()
    }

    pub(crate) fn custom_tool_map(&self) -> Option<&CustomToolMap> {
        self.custom_tool_map.as_ref()
    }

    #[must_use]
    pub fn lookup(&self, tool_name: &str) -> Option<&ToolEntry> {
        self.entries.get(tool_name)
    }

    pub(crate) fn tool_type(&self, name: &str) -> ToolType {
        self.entries
            .get(name)
            .map_or(ToolType::Function, |entry| entry.tool_type)
    }

    /// Effective classification facts, without execution bindings.
    pub(crate) fn tool_classifications(&self) -> impl Iterator<Item = (&str, ToolType)> {
        self.entries.keys().map(|name| (name.as_str(), self.tool_type(name)))
    }

    /// Model-visible names of the request's async client tools.
    pub(crate) fn async_tool_names(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.async_execution)
            .map(|(name, _)| name.as_str())
    }

    #[cfg(test)]
    pub(crate) fn from_tool_types(tool_types: HashMap<String, ToolType>) -> Self {
        let entries = tool_types
            .into_iter()
            .map(|(name, tool_type)| {
                let entry = if tool_type.is_gateway_owned() {
                    ToolEntry::gateway(tool_type, None, None)
                } else {
                    ToolEntry::client(tool_type, None)
                };
                (name, entry)
            })
            .collect();
        Self {
            entries,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Check catalog entries against borrowed availability constraints without retaining request state.
    pub(crate) fn validate_tool_availability(
        &self,
        withheld_function_names: &HashSet<String>,
        requires_tool_search: bool,
    ) -> Result<(), ToolError> {
        if self.entries.keys().any(|name| withheld_function_names.contains(name)) {
            return Err(ToolError::Config(
                "a loaded tool collides with a withheld function name".to_owned(),
            ));
        }
        if !requires_tool_search {
            return Ok(());
        }
        let entry = self.entries.get(TOOL_SEARCH_NAME).ok_or_else(|| {
            ToolError::Config("prepared tool-search declaration is missing from the private registry".to_owned())
        })?;
        let valid = entry.tool_type == ToolType::ToolSearch
            && matches!(entry.ownership, ToolOwnership::Client | ToolOwnership::Gateway(Some(_)));
        if !valid {
            return Err(ToolError::Config(
                "prepared tool-search declaration has invalid private registry ownership".to_owned(),
            ));
        }
        Ok(())
    }

    /// Returns the subset of `calls` whose names map to gateway-owned tools.
    #[must_use]
    pub fn gateway_owned<'a>(&self, calls: &'a [FunctionToolCall]) -> Vec<&'a FunctionToolCall> {
        calls
            .iter()
            .filter(|c| self.entries.get(&c.name).is_some_and(|e| e.ownership.is_gateway()))
            .collect()
    }

    #[must_use]
    pub fn is_gateway_owned_name(&self, name: &str) -> bool {
        self.entries.get(name).is_some_and(|entry| entry.ownership.is_gateway())
    }

    #[must_use]
    pub fn is_client_custom_name(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|entry| entry.tool_type == ToolType::Custom)
    }

    #[must_use]
    pub fn is_client_shell_name(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|entry| entry.tool_type == ToolType::Shell && !entry.ownership.is_gateway())
    }

    #[must_use]
    pub fn is_client_computer_name(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|entry| entry.tool_type == ToolType::Computer && !entry.ownership.is_gateway())
    }

    /// Returns the subset of `calls` whose names map to client-owned tools
    /// (`Function`, Codex namespace members, or unknown names).
    #[must_use]
    pub fn client_owned<'a>(&self, calls: &'a [FunctionToolCall]) -> Vec<&'a FunctionToolCall> {
        calls
            .iter()
            .filter(|c| self.entries.get(&c.name).is_none_or(|e| !e.ownership.is_gateway()))
            .collect()
    }

    pub async fn dispatch(&self, call: &FunctionToolCall) -> Option<GatewayDispatchResult> {
        let entry = self.entries.get(&call.name)?;
        let ToolOwnership::Gateway(Some(binding)) = &entry.ownership else {
            return None;
        };
        let tool_type = entry.tool_type;
        // A deferred tool no search has loaded is registered, but not callable.
        if self.is_deferred(&call.name) {
            return Some(GatewayDispatchResult {
                tool_type,
                output: Err(ToolError::UpstreamWithheldFunctionCall),
            });
        }
        Some(GatewayDispatchResult {
            tool_type,
            output: binding.execute(&call.call_id, &call.name, &call.arguments).await,
        })
    }
}

fn validate_mcp_server_count(tools: &[ToolDeclaration]) -> Result<(), ToolError> {
    let mcp_server_count = tools
        .iter()
        .filter(|tool| matches!(tool, ToolDeclaration::Mcp(_)))
        .count();
    if mcp_server_count > MAX_MCP_SERVERS_PER_REQUEST {
        return Err(ToolError::Config(format!(
            "request declared {mcp_server_count} MCP servers; at most {MAX_MCP_SERVERS_PER_REQUEST} MCP server declarations are allowed"
        )));
    }
    Ok(())
}

fn consume_serialized<T, E>(value: &T, consume_materialized: &mut impl FnMut(usize) -> Result<(), E>) -> Result<(), E>
where
    T: Serialize,
    E: From<ToolError>,
{
    let bytes = serde_json::to_vec(value)
        .map_err(|error| ToolError::Execution(format!("failed to account for MCP discovery metadata: {error}")))?;
    consume_materialized(bytes.len())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use super::*;
    use crate::tool::codex::model_visible_namespace_member_name;
    use crate::tool::declaration::ToolDeclaration;
    use crate::tool::executors::GatewayExecutorRegistration;
    use crate::tool::mcp::{McpDiscoveredHandler, McpHandler};
    use crate::tool::responses_declarations;
    use crate::tool::web_search;
    use crate::types::io::OutputItem;
    use crate::types::io::output::GatewayCallStatus;
    use crate::types::io::output::McpListTool;
    use crate::types::io::{InputItem, ResponsesInput};
    use crate::types::tools::{McpDiscoveredToolParam, ResponsesTool};

    #[test]
    fn code_interpreter_tool_type_is_inherently_gateway_owned() {
        assert!(ToolType::CodeInterpreter.is_gateway_owned());
    }

    /// Async declarations reach the registry under their model-visible names, including the
    /// flattened name of an async namespace member.
    #[tokio::test]
    async fn async_declarations_register_their_model_visible_names() {
        let wire: Vec<ResponsesTool> = serde_json::from_value(serde_json::json!([
            {"type": "function", "name": "get_weather", "async": true},
            {"type": "function", "name": "get_time"},
            {"type": "custom", "name": "echo", "async": true},
            {
                "type": "namespace",
                "name": "travel",
                "tools": [
                    {"type": "function", "name": "book", "async": true},
                    {"type": "function", "name": "cancel"}
                ]
            }
        ]))
        .unwrap();
        let mut tools = responses_declarations(&wire);

        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut GatewayExecutors::default())
            .await
            .expect("client tools register");

        let names: BTreeSet<&str> = registry.async_tool_names().collect();
        let member = model_visible_namespace_member_name("travel", "book");
        assert_eq!(names, BTreeSet::from(["get_weather", "echo", member.as_str()]));
    }

    #[cfg(feature = "embedded-code-interpreter")]
    #[tokio::test]
    async fn enabled_code_interpreter_registers_a_gateway_binding() {
        let config = crate::config::ToolRuntimeConfig {
            code_interpreter: crate::config::CodeInterpreterRuntimeConfig {
                enabled: true,
                ..crate::config::CodeInterpreterRuntimeConfig::default()
            },
            ..crate::config::ToolRuntimeConfig::default()
        };
        let mut executors = GatewayExecutors::from_config(Arc::new(reqwest::Client::new()), &config)
            .expect("enabled code interpreter executor");
        let mut tools: Vec<ToolDeclaration> = vec![
            serde_json::from_value::<ResponsesTool>(serde_json::json!({
                "type": "code_interpreter",
                "container": {"type": "auto"}
            }))
            .expect("code interpreter declaration")
            .into(),
        ];

        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("code interpreter registry");
        let entry = registry
            .lookup(CODE_INTERPRETER_FUNCTION_NAME)
            .expect("code interpreter registry entry");

        assert_eq!(entry.tool_type, ToolType::CodeInterpreter);
        assert!(matches!(entry.ownership, ToolOwnership::Gateway(Some(_))));
    }

    fn declaration(server_label: &str) -> ToolDeclaration {
        serde_json::from_value::<ResponsesTool>(serde_json::json!({
            "type": "mcp",
            "server_label": server_label,
            "server_url": "http://127.0.0.1:8000/mcp",
            "require_approval": "never"
        }))
        .expect("MCP declaration")
        .into()
    }

    /// A request-declared MCP tool for a server the gateway already has
    /// configured. Configured servers reject a request-supplied `server_url`,
    /// so declarations for them must omit it.
    fn configured_declaration(server_label: &str) -> ToolDeclaration {
        serde_json::from_value::<ResponsesTool>(serde_json::json!({
            "type": "mcp",
            "server_label": server_label
        }))
        .expect("MCP declaration")
        .into()
    }

    fn unreachable_declaration(server_label: &str) -> ToolDeclaration {
        serde_json::from_value::<ResponsesTool>(serde_json::json!({
            "type": "mcp",
            "server_label": server_label,
            "server_url": "http://127.0.0.1:1/mcp",
            "require_approval": "never"
        }))
        .expect("unreachable MCP declaration")
        .into()
    }

    fn discovered_handler(server_label: &str, tool_name: &str, internal_name: &str) -> McpDiscoveredHandler {
        discovered_handler_with_description(server_label, tool_name, internal_name, "Discovered test tool")
    }

    fn discovered_handler_with_description(
        server_label: &str,
        tool_name: &str,
        internal_name: &str,
        description: &str,
    ) -> McpDiscoveredHandler {
        let param = McpDiscoveredToolParam {
            server_label: server_label.to_owned(),
            tool_name: tool_name.to_owned(),
            internal_name: internal_name.to_owned(),
            tool: serde_json::from_value(serde_json::json!({
                "name": tool_name,
                "description": description,
                "inputSchema": {"type": "object"}
            }))
            .expect("discovered MCP tool"),
        };
        McpDiscoveredHandler {
            param,
            handler: Arc::new(McpHandler::discovered_tool_spec_only()),
        }
    }

    fn discovered_handlers(server_label: &str, start: usize, count: usize) -> Vec<McpDiscoveredHandler> {
        (start..start + count)
            .map(|index| {
                discovered_handler(
                    server_label,
                    &format!("tool-{index}"),
                    &format!("mcp__{server_label}__tool_{index}"),
                )
            })
            .collect()
    }

    fn mixed_tool_declarations() -> Vec<ToolDeclaration> {
        serde_json::from_value::<Vec<ResponsesTool>>(serde_json::json!([
            {
                "type": "function",
                "name": "echo",
                "parameters": {"type": "object"}
            },
            {
                "type": "mcp",
                "server_label": "counter"
            },
            {"type": "web_search_preview", "search_context_size": "low"},
            {"type": "file_search", "vector_store_ids": ["vs_test"]},
            {
                "type": "namespace",
                "name": "mcp__shell",
                "tools": [{"type": "function", "name": "run"}]
            },
            {"type": "custom", "name": "freeform"},
            {"type": "unknown", "opaque": true}
        ]))
        .expect("mixed tool declarations")
        .into_iter()
        .map(ToolDeclaration::from)
        .collect()
    }

    #[test]
    fn catalog_validation_uses_borrowed_availability_constraints() {
        let withheld = HashSet::from(["hidden".to_owned()]);
        let registry = ToolRegistry::from_tool_types(HashMap::from([
            (TOOL_SEARCH_NAME.to_owned(), ToolType::ToolSearch),
            ("weather".to_owned(), ToolType::Function),
        ]));
        registry.validate_tool_availability(&withheld, true).unwrap();
        assert!(registry.lookup("weather").is_some());
        assert!(registry.lookup("hidden").is_none());
        let collision = HashSet::from(["weather".to_owned()]);
        assert!(
            registry
                .validate_tool_availability(&collision, true)
                .unwrap_err()
                .to_string()
                .contains("collides with a withheld")
        );
        let empty = ToolRegistry::default();
        assert!(
            empty
                .validate_tool_availability(&withheld, true)
                .unwrap_err()
                .to_string()
                .contains("missing from the private registry")
        );
        empty.validate_tool_availability(&withheld, false).unwrap();
        let ordinary =
            ToolRegistry::from_tool_types(HashMap::from([(TOOL_SEARCH_NAME.to_owned(), ToolType::Function)]));
        assert!(
            ordinary
                .validate_tool_availability(&withheld, true)
                .unwrap_err()
                .to_string()
                .contains("invalid private registry ownership")
        );
        assert_eq!(ordinary.tool_type(TOOL_SEARCH_NAME), ToolType::Function);
    }

    fn assert_namespace_mapping(registry: &ToolRegistry) {
        assert_eq!(
            registry
                .namespace_map()
                .and_then(|map| map.public_member("agentic_ns__mcp__shell__run")),
            Some(("mcp__shell", "run"))
        );
    }

    fn assert_mcp_list_tools_metadata(registry: &ToolRegistry) {
        let [list_tools] = registry.mcp_list_tools_items["counter"].as_slice() else {
            panic!("expected one MCP list-tools item");
        };
        assert!(list_tools.id.starts_with("mcpl_"));
        assert_eq!(list_tools.server_label, "counter");
        assert_eq!(
            list_tools
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["increment", "get_value"]
        );
        assert_eq!(list_tools.tools[0].description.as_deref(), Some("Discovered test tool"));
        assert_eq!(list_tools.tools[0].input_schema, serde_json::json!({"type": "object"}));
        assert_eq!(
            list_tools.tools[0].annotations,
            Some(serde_json::json!({"read_only": false}))
        );
    }

    #[test]
    fn ignores_mcp_list_history_for_servers_absent_from_current_registry() {
        let mut registry = ToolRegistry::default();
        let input = ResponsesInput::from(vec![
            InputItem::McpListTools(McpListTools::new("mcpl_1", "counter", Vec::new())),
            InputItem::McpListTools(McpListTools::new("mcpl_2", "search", Vec::new())),
        ]);

        registry.cache_listed_mcp_tools(&input);

        assert_eq!(registry.mcp_list_tool_items().count(), 0);
        assert!(registry.mcp_list_tools_items.is_empty());
    }

    #[test]
    fn mcp_list_tools_map_suppresses_equivalent_successful_history_and_clears_after_emission() {
        let mut registry = ToolRegistry::default();
        registry.mcp_list_tools_items.insert(
            "counter".to_owned(),
            vec![
                McpListTools::new("mcpl_current", "counter", Vec::new()),
                McpListTools::new("mcpl_prior", "counter", Vec::new()),
            ],
        );
        registry.mcp_list_tools_items.insert(
            "search".to_owned(),
            vec![McpListTools::new("mcpl_search_current", "search", Vec::new())],
        );

        let current = registry.mcp_list_tool_items().collect::<Vec<_>>();

        assert_eq!(
            current.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["mcpl_search_current"]
        );
        assert_eq!(registry.mcp_list_tools_items["counter"].len(), 2);

        registry.clear_mcp_list_tool_items();

        assert_eq!(registry.mcp_list_tool_items().count(), 0);
        assert!(registry.mcp_list_tools_items.is_empty());
    }

    fn listed_tool(name: &str) -> McpListTool {
        McpListTool::new(
            name,
            Some(format!("{name} description")),
            serde_json::json!({"type": "object"}),
            Some(serde_json::json!({"read_only": true})),
        )
    }

    fn visible_discovery_ids(current: McpListTools, history: Vec<McpListTools>) -> Vec<String> {
        let mut items = vec![current];
        items.extend(history);
        let mut registry = ToolRegistry::default();
        registry.mcp_list_tools_items.insert("server".to_owned(), items);
        registry.mcp_list_tool_items().map(|item| item.id.clone()).collect()
    }

    #[test]
    fn mcp_list_tools_map_keeps_failed_or_changed_current_discovery_visible() {
        let current_success = McpListTools::new("mcpl_current", "server", vec![listed_tool("current")]);
        let mut previous_failure = McpListTools::new("mcpl_failed", "server", vec![listed_tool("current")]);
        previous_failure.error = Some("discovery failed".to_owned());
        assert_eq!(
            visible_discovery_ids(current_success, vec![previous_failure]),
            ["mcpl_current"]
        );

        let current_changed = McpListTools::new("mcpl_changed", "server", vec![listed_tool("new")]);
        let previous_success = McpListTools::new("mcpl_previous", "server", vec![listed_tool("old")]);
        assert_eq!(
            visible_discovery_ids(current_changed, vec![previous_success]),
            ["mcpl_changed"]
        );

        let mut current_failure = McpListTools::new("mcpl_current_failed", "server", Vec::new());
        current_failure.error = Some("current discovery failed".to_owned());
        let previous_empty_success = McpListTools::new("mcpl_previous_success", "server", Vec::new());
        assert_eq!(
            visible_discovery_ids(current_failure, vec![previous_empty_success]),
            ["mcpl_current_failed"]
        );
    }

    #[test]
    fn failed_mcp_list_tools_ignores_a_server_with_a_successful_listing_in_history() {
        let failed = |id: &str| {
            let mut item = McpListTools::new(id, "server", Vec::new());
            item.error = Some("discovery failed".to_owned());
            item
        };
        let mut registry = ToolRegistry::default();
        registry
            .mcp_list_tools_items
            .insert("server".to_owned(), vec![failed("mcpl_current")]);
        assert_eq!(
            registry.failed_mcp_list_tools().map(|item| item.id.as_str()),
            Some("mcpl_current")
        );

        registry.mcp_list_tools_items.insert(
            "server".to_owned(),
            vec![failed("mcpl_current"), failed("mcpl_previous")],
        );
        assert_eq!(
            registry.failed_mcp_list_tools().map(|item| item.id.as_str()),
            Some("mcpl_current")
        );

        let previous = McpListTools::new("mcpl_previous", "server", vec![listed_tool("read")]);
        registry
            .mcp_list_tools_items
            .insert("server".to_owned(), vec![failed("mcpl_current"), previous]);
        assert!(registry.failed_mcp_list_tools().is_none());
    }

    #[test]
    fn mcp_list_tool_items_preserve_server_declaration_order() {
        let mut registry = ToolRegistry::default();
        registry.mcp_list_tools_items.insert(
            "second-alphabetically".to_owned(),
            vec![McpListTools::new("mcpl_first", "second-alphabetically", Vec::new())],
        );
        registry.mcp_list_tools_items.insert(
            "first-alphabetically".to_owned(),
            vec![McpListTools::new("mcpl_second", "first-alphabetically", Vec::new())],
        );

        assert_eq!(
            registry
                .mcp_list_tool_items()
                .map(|item| item.server_label.as_str())
                .collect::<Vec<_>>(),
            ["second-alphabetically", "first-alphabetically"]
        );
    }

    fn assert_bound_mcp_identity(registry: &ToolRegistry) {
        let internal_name = "mcp__counter__increment";
        let mcp = registry.mcp_tool(internal_name).expect("bound MCP parameters");
        assert_eq!(mcp.internal_name, internal_name);
        assert_eq!(mcp.server_label, "counter");
        assert_eq!(mcp.tool_name, "increment");
        assert!(std::ptr::eq(
            mcp,
            registry.mcp_tool_by_identity("counter", "increment").unwrap()
        ));
        assert!(registry.mcp_tool_by_identity("Counter", "increment").is_none());
        assert!(registry.mcp_tool_by_identity("counter", internal_name).is_none());
        assert_eq!(registry.mcp_tools().count(), 2);
        let cloned = registry.clone();
        assert!(std::ptr::eq(mcp, cloned.mcp_tool(internal_name).unwrap()));
        for name in ["echo", "web_search", "missing"] {
            assert!(registry.mcp_tool(name).is_none());
        }
    }

    #[tokio::test]
    async fn build_with_handlers_registers_mixed_tools_and_runtime_metadata() {
        let mut executors = GatewayExecutors::from_config(
            Arc::new(reqwest::Client::new()),
            &crate::config::ToolRuntimeConfig::default(),
        )
        .expect("default tool configuration");
        executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "counter".to_owned(),
            handlers: vec![
                discovered_handler("counter", "increment", "mcp__counter__increment"),
                discovered_handler("counter", "get_value", "mcp__counter__get_value"),
            ],
        });
        let mut tools = mixed_tool_declarations();
        tools.push(
            serde_json::from_value::<ResponsesTool>(serde_json::json!({
                "type": "shell", "environment": {"type": "local"}
            }))
            .expect("shell declaration")
            .into(),
        );

        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("mixed registry");

        assert_eq!(registry.len(), 8);
        assert!(registry.contains_mcp_server_label("counter"));
        assert!(!registry.contains_mcp_server_label("missing"));
        assert_mcp_list_tools_metadata(&registry);
        assert_bound_mcp_identity(&registry);

        let expected_entries = [
            ("echo", ToolType::Function, None, false),
            ("freeform", ToolType::Custom, None, false),
            ("shell", ToolType::Shell, None, false),
            ("mcp__counter__increment", ToolType::Mcp, Some("counter"), true),
            ("mcp__counter__get_value", ToolType::Mcp, Some("counter"), true),
            ("web_search", ToolType::WebSearch, None, true),
            ("file_search", ToolType::FileSearch, None, true),
            (
                "agentic_ns__mcp__shell__run",
                ToolType::CodexNamespace,
                Some("mcp__shell"),
                false,
            ),
        ];
        for (name, tool_type, server_label, has_handler) in expected_entries {
            let entry = registry
                .lookup(name)
                .unwrap_or_else(|| panic!("missing registry entry '{name}'"));
            assert_eq!(entry.tool_type, tool_type, "unexpected type for '{name}'");
            assert_eq!(
                entry.server_label.as_deref(),
                server_label,
                "unexpected server label for '{name}'"
            );
            assert_eq!(
                matches!(entry.ownership, ToolOwnership::Gateway(Some(_))),
                has_handler,
                "unexpected handler for '{name}'"
            );
        }
        for name in [
            "mcp__counter__increment",
            "mcp__counter__get_value",
            "web_search",
            "file_search",
        ] {
            assert!(registry.is_gateway_owned_name(name), "'{name}' should be gateway-owned");
        }
        for name in ["echo", "freeform", "shell", "agentic_ns__mcp__shell__run"] {
            assert!(!registry.is_gateway_owned_name(name), "'{name}' should be client-owned");
        }

        let ToolDeclaration::Mcp(declared) = &tools[1] else {
            panic!("expected MCP declaration");
        };
        assert_eq!(declared.discovered_tools.len(), 2);
        assert_eq!(
            tools[1]
                .to_function_tools()
                .into_iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>(),
            ["mcp__counter__increment", "mcp__counter__get_value"]
        );

        let ToolDeclaration::Namespace(namespace) = &tools[4] else {
            panic!("expected namespace declaration");
        };
        assert!(matches!(
            namespace.tools.as_slice(),
            [crate::types::tools::CodexNamespaceMember::Function(function)] if function.name.as_str() == "run"
        ));
        assert_namespace_mapping(&registry);
    }

    #[tokio::test]
    async fn web_fetch_registers_only_with_an_enabled_executor() {
        let declaration = ToolDeclaration::WebFetch(crate::types::tools::WebFetchToolParam::default());
        let mut executors = GatewayExecutors::from_config(
            Arc::new(reqwest::Client::new()),
            &crate::config::ToolRuntimeConfig::default(),
        )
        .expect("default tool configuration");
        let registry = ToolRegistry::build_with_handlers(&mut [declaration.clone()], &mut executors)
            .await
            .expect("web_fetch registry");
        let entry = registry.lookup("web_fetch").expect("web_fetch entry");
        assert_eq!(entry.tool_type, ToolType::WebFetch);
        assert!(matches!(entry.ownership, ToolOwnership::Gateway(Some(_))));
        assert!(registry.is_gateway_owned_name("web_fetch"));

        let error = ToolRegistry::build_with_handlers(&mut [declaration], &mut GatewayExecutors::default())
            .await
            .expect_err("a disabled executor must not register a placeholder");
        assert!(matches!(error, ToolError::Config(message) if message.contains("web_fetch is disabled")));
    }

    /// The status a handler sets on its output reaches the dispatcher's caller
    /// unchanged, so a loop never has to parse an output to learn it.
    #[tokio::test]
    async fn dispatch_carries_the_handlers_output_status() {
        use std::pin::Pin;

        use crate::tool::handler::{GatewayExecutor, ToolHandler, ToolOutputStatus};
        use crate::types::io::FunctionTool;
        use crate::types::tools::WebSearchToolParam;

        struct Refusing;

        impl ToolHandler for Refusing {
            type ToolParams = WebSearchToolParam;

            fn tool_type(&self) -> ToolType {
                ToolType::WebSearch
            }

            fn validate(&self, _params: &WebSearchToolParam) -> Result<(), ToolError> {
                Ok(())
            }

            fn normalize(&self, _params: &WebSearchToolParam) -> Vec<FunctionTool> {
                Vec::new()
            }
        }

        impl GatewayExecutor for Refusing {
            type ExecutionParams = WebSearchToolParam;

            fn started_output(&self, call: &FunctionToolCall, _params: &WebSearchToolParam) -> Option<OutputItem> {
                web_search::started_output_item(call)
            }

            fn public_output(
                &self,
                call: &FunctionToolCall,
                output: &ToolOutput,
                status: GatewayCallStatus,
                _params: &WebSearchToolParam,
            ) -> Option<OutputItem> {
                web_search::output_item(call, output, status.into())
            }

            fn execute(
                &self,
                call_id: &str,
                _tool_name: &str,
                _arguments: &str,
                _params: &WebSearchToolParam,
            ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
                let call_id = call_id.to_owned();
                Box::pin(async move { Ok(ToolOutput::failure(call_id, r#"{"error":"refused"}"#)) })
            }
        }

        let mut entries = HashMap::new();
        entries.insert(
            "probe".to_owned(),
            ToolEntry::gateway(
                ToolType::WebSearch,
                None,
                Some(GatewayBinding::new(Arc::new(Refusing), WebSearchToolParam::default())),
            ),
        );
        let registry = ToolRegistry {
            entries,
            ..ToolRegistry::default()
        };
        let call = FunctionToolCall {
            async_execution: false,
            agent: None,
            id: "fc_1".to_owned(),
            call_id: "call_1".to_owned(),
            name: "probe".to_owned(),
            arguments: "{}".to_owned(),
            status: crate::types::event::MessageStatus::Completed,
            namespace: None,
        };

        let result = registry.dispatch(&call).await.expect("a gateway entry dispatches");
        let output = result.output.expect("the handler answered");
        assert_eq!(result.tool_type, ToolType::WebSearch);
        assert_eq!(output.call_id, "call_1");
        assert_eq!(output.status, ToolOutputStatus::Failure);
        assert!(output.is_failure());
    }

    #[tokio::test]
    async fn build_with_handlers_rejects_unavailable_code_interpreter_before_entry_creation() {
        let mut tools: Vec<ToolDeclaration> = vec![
            serde_json::from_value::<ResponsesTool>(serde_json::json!({
                "type": "code_interpreter",
                "container": {"type": "auto"}
            }))
            .expect("code interpreter declaration")
            .into(),
        ];
        let mut executors = GatewayExecutors::default();

        let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect_err("unavailable code interpreter must not register a placeholder entry");

        assert!(matches!(
            error,
            ToolError::Config(message) if message.contains("code_interpreter")
        ));
    }

    #[tokio::test]
    async fn build_with_handlers_accepts_client_tools_named_code_interpreter_without_builtin() {
        for declaration in [
            serde_json::json!({"type": "function", "name": "code_interpreter"}),
            serde_json::json!({"type": "custom", "name": "code_interpreter"}),
        ] {
            let mut tools = vec![ToolDeclaration::from(
                serde_json::from_value::<ResponsesTool>(declaration).expect("client declaration"),
            )];
            let mut executors = GatewayExecutors::default();

            let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
                .await
                .expect("client tool name remains available without the built-in");
            assert!(registry.lookup("code_interpreter").is_some());
        }
    }

    #[tokio::test]
    async fn build_with_handlers_rejects_code_interpreter_name_collision_before_unavailable() {
        for conflicting_tool in [
            serde_json::json!({"type": "function", "name": "code_interpreter"}),
            serde_json::json!({"type": "custom", "name": "code_interpreter"}),
        ] {
            let mut tools = serde_json::from_value::<Vec<ResponsesTool>>(serde_json::json!([
                {"type": "code_interpreter", "container": {"type": "auto"}},
                conflicting_tool
            ]))
            .expect("individual declarations parse")
            .into_iter()
            .map(ToolDeclaration::from)
            .collect::<Vec<_>>();
            let mut executors = GatewayExecutors::default();

            let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
                .await
                .expect_err("fixed model-visible name collisions must fail before availability handling");

            assert!(
                error
                    .to_string()
                    .contains("fixed model-visible tool name 'code_interpreter'")
            );
        }
    }

    #[tokio::test]
    async fn build_with_handlers_retains_mcp_discovery_failure_output() {
        let mut tools = vec![unreachable_declaration("unreachable")];
        let mut executors = GatewayExecutors::default();

        let registry = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect("discovery failures should become response metadata");

        let [list_tools] = registry.mcp_list_tools_items["unreachable"].as_slice() else {
            panic!("expected one MCP list-tools item");
        };
        assert_eq!(list_tools.server_label, "unreachable");
        assert!(list_tools.tools.is_empty());
        assert!(
            list_tools
                .error
                .as_deref()
                .is_some_and(|error| error.contains("failed"))
        );
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn build_with_handlers_guarded_rejects_aggregate_mcp_discovery_bytes() {
        let mut executors = GatewayExecutors::default();
        let description = "x".repeat(600);
        for server_label in ["first", "second"] {
            executors.insert(GatewayExecutorRegistration::Mcp {
                server_label: server_label.to_owned(),
                handlers: vec![discovered_handler_with_description(
                    server_label,
                    "tool",
                    &format!("mcp__{server_label}__tool"),
                    &description,
                )],
            });
        }
        let mut tools = vec![configured_declaration("first"), configured_declaration("second")];
        let mut consumed = 0usize;

        let error = ToolRegistry::build_with_handlers_guarded(
            &mut tools,
            &mut executors,
            None,
            |bytes| {
                consumed = consumed.saturating_add(bytes);
                if consumed > 2_048 {
                    return Err(ToolError::Execution("test MCP discovery budget exceeded".to_owned()));
                }
                Ok(())
            },
            || std::future::ready(()),
        )
        .await
        .expect_err("aggregate MCP discovery must use the caller's shared budget");

        assert!(matches!(error, ToolError::Execution(message) if message.contains("budget exceeded")));
    }

    #[tokio::test]
    async fn build_with_handlers_applies_a_default_mcp_discovery_budget() {
        let mut executors = GatewayExecutors::default();
        let description = "x".repeat(MAX_MCP_DISCOVERY_BYTES / 4);
        for server_label in ["first", "second"] {
            executors.insert(GatewayExecutorRegistration::Mcp {
                server_label: server_label.to_owned(),
                handlers: vec![discovered_handler_with_description(
                    server_label,
                    "tool",
                    &format!("mcp__{server_label}__tool"),
                    &description,
                )],
            });
        }
        let mut tools = vec![configured_declaration("first"), configured_declaration("second")];

        let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect_err("the standalone registry builder must enforce its own discovery budget");

        assert!(matches!(
            error,
            ToolError::Execution(message)
                if message.contains("MCP discovery metadata exceeded")
                    && message.contains(&MAX_MCP_DISCOVERY_BYTES.to_string())
        ));
    }

    #[tokio::test]
    async fn build_with_handlers_rejects_too_many_mcp_declarations_before_discovery() {
        let mut accepted_executors = GatewayExecutors::default();
        let mut exact_limit = Vec::new();
        for index in 0..MAX_MCP_SERVERS_PER_REQUEST {
            let server_label = format!("accepted-server-{index}");
            accepted_executors.insert(GatewayExecutorRegistration::Mcp {
                server_label: server_label.clone(),
                handlers: vec![discovered_handler(
                    &server_label,
                    "tool",
                    &format!("mcp__accepted_server_{index}__tool"),
                )],
            });
            exact_limit.push(configured_declaration(&server_label));
        }
        ToolRegistry::build_with_handlers(&mut exact_limit, &mut accepted_executors)
            .await
            .expect("the documented MCP declaration limit must be accepted");

        let mut tools = (0..=MAX_MCP_SERVERS_PER_REQUEST)
            .map(|index| configured_declaration(&format!("server-{index}")))
            .collect::<Vec<_>>();
        let mut executors = GatewayExecutors::default();

        let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect_err("too many MCP declarations must fail before discovery");

        assert!(matches!(
            error,
            ToolError::Config(message)
                if message.contains("MCP server declarations")
                    && message.contains(&MAX_MCP_SERVERS_PER_REQUEST.to_string())
        ));
    }

    #[tokio::test]
    async fn build_with_handlers_rejects_too_many_discovered_mcp_tools() {
        let first_count = MAX_DISCOVERED_MCP_TOOLS_PER_REQUEST / 2;
        let second_count = MAX_DISCOVERED_MCP_TOOLS_PER_REQUEST - first_count;
        let mut accepted_executors = GatewayExecutors::default();
        accepted_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "accepted-first".to_owned(),
            handlers: discovered_handlers("accepted-first", 0, first_count),
        });
        accepted_executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "accepted-second".to_owned(),
            handlers: discovered_handlers("accepted-second", first_count, second_count),
        });
        let mut accepted_tools = vec![
            configured_declaration("accepted-first"),
            configured_declaration("accepted-second"),
        ];
        ToolRegistry::build_with_handlers(&mut accepted_tools, &mut accepted_executors)
            .await
            .expect("the documented discovered MCP tool limit must be accepted across servers");

        let mut executors = GatewayExecutors::default();
        executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "first".to_owned(),
            handlers: discovered_handlers("first", 0, first_count),
        });
        executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "second".to_owned(),
            handlers: discovered_handlers("second", first_count, second_count + 1),
        });
        let mut tools = vec![configured_declaration("first"), configured_declaration("second")];

        let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect_err("too many discovered MCP tools must fail");

        assert!(matches!(
            error,
            ToolError::Execution(message)
                if message.contains("discovered MCP tools")
                    && message.contains(&MAX_DISCOVERED_MCP_TOOLS_PER_REQUEST.to_string())
        ));
    }

    /// A registry built directly, for a request without tool search, applies the catalog's name rule with its message
    /// before any MCP declaration is checked or discovered.
    #[tokio::test]
    async fn the_registry_applies_the_catalog_name_rule_before_discovery() {
        let mut tools: Vec<ToolDeclaration> = serde_json::from_value::<Vec<ResponsesTool>>(serde_json::json!([
            {"type": "function", "name": "agentic_ns__mcp__shell__run"},
            {"type": "namespace", "name": "mcp__shell", "tools": [{"type": "function", "name": "run"}]},
            {"type": "mcp", "server_label": "docs", "connector_id": "connector_dropbox"}
        ]))
        .expect("tools")
        .into_iter()
        .map(ToolDeclaration::from)
        .collect();

        let error = ToolRegistry::build_with_handlers(&mut tools, &mut GatewayExecutors::default())
            .await
            .expect_err("a colliding member name must fail");

        assert_eq!(
            error.to_string(),
            "invalid tool config: codex namespace member mcp__shell.run generates name agentic_ns__mcp__shell__run, \
             which collides with a declared function tool"
        );
    }

    #[tokio::test]
    async fn duplicate_mcp_server_labels_are_rejected() {
        let mut tools = vec![declaration("counter"), declaration("counter")];
        let mut executors = GatewayExecutors::default();

        let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect_err("duplicate server_label must fail");

        assert!(
            matches!(error, ToolError::Config(message) if message.contains("duplicate MCP declarations") && message.contains("counter"))
        );
    }

    #[tokio::test]
    async fn cross_server_internal_name_collisions_are_rejected() {
        let internal_name = "mcp__foo__bar__baz";
        let mut executors = GatewayExecutors::default();
        executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "foo".to_owned(),
            handlers: vec![discovered_handler("foo", "bar__baz", internal_name)],
        });
        executors.insert(GatewayExecutorRegistration::Mcp {
            server_label: "foo__bar".to_owned(),
            handlers: vec![discovered_handler("foo__bar", "baz", internal_name)],
        });
        let mut tools = vec![configured_declaration("foo"), configured_declaration("foo__bar")];

        let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
            .await
            .expect_err("colliding derived MCP names must fail");

        assert!(matches!(
            error,
            ToolError::Config(message)
                if message.contains(internal_name) && message.matches("MCP tool").count() == 2
        ));
    }

    #[tokio::test]
    async fn discovered_mcp_name_collision_with_function_is_rejected_in_any_order() {
        let internal_name = "mcp__counter__increment";

        for mcp_first in [false, true] {
            let function = ToolDeclaration::from(
                serde_json::from_value::<ResponsesTool>(serde_json::json!({
                    "type": "function",
                    "name": internal_name
                }))
                .expect("function declaration"),
            );
            let mcp = configured_declaration("counter");
            let mut tools = if mcp_first {
                vec![mcp, function]
            } else {
                vec![function, mcp]
            };
            let mut executors = GatewayExecutors::default();
            executors.insert(GatewayExecutorRegistration::Mcp {
                server_label: "counter".to_owned(),
                handlers: vec![discovered_handler("counter", "increment", internal_name)],
            });

            let error = ToolRegistry::build_with_handlers(&mut tools, &mut executors)
                .await
                .expect_err("MCP internal name must not overwrite a function");

            assert!(matches!(
                error,
                ToolError::Config(message)
                    if message.contains(internal_name)
                        && message.contains("MCP tool")
                        && message.contains("function tool")
            ));
        }
    }
}
