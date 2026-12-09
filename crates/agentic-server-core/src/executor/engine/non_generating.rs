//! Local completion for a turn that produces no model output (e.g. WebSocket `generate: false`).

use std::num::NonZeroU64;

use serde::Serialize;
use serde_json::Value;

use crate::executor::error::ExecutorResult;
use crate::executor::persist::persist_turn;
use crate::executor::prepare::prepared_tool_view;
use crate::executor::rehydrate::rehydrate_for_tenant;
use crate::executor::request::{ExecutionContext, RequestContext};
use crate::executor::session::ResponseSession;
use crate::tool::McpDiscoveryState;
use crate::types::io::ResponseUsage;
use crate::types::request_response::{PromptCacheOptions, RequestPayload};
use crate::utils::common::{serialize_to_value, utcnow_str};

/// A validated non-generating turn ready to emit lifecycle events and persist.
///
/// Dropping this value without calling [`Self::persist`] releases any session
/// lease without storing the turn or publishing a checkpoint.
#[must_use = "persist the prepared turn or drop it to release its session lease"]
pub struct NonGeneratingTurn {
    ctx: RequestContext,
    created_at: i64,
}

#[derive(Serialize)]
struct NonGeneratingLifecycleEvent<'a> {
    #[serde(rename = "type")]
    event_type: &'static str,
    sequence_number: u32,
    response: NonGeneratingResponse<'a>,
}

#[derive(Serialize)]
struct ConversationRef<'a> {
    id: &'a str,
}

#[derive(Serialize)]
struct NonGeneratingResponse<'a> {
    id: &'a str,
    object: &'static str,
    created_at: i64,
    model: &'a str,
    status: &'static str,
    output: [(); 0],
    usage: Option<ResponseUsage>,
    incomplete_details: Option<()>,
    error: Option<()>,
    previous_response_id: Option<&'a str>,
    instructions: Option<&'a str>,
    max_tool_calls: Option<NonZeroU64>,
    prompt_cache_options: Option<&'a PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation: Option<ConversationRef<'a>>,
}

impl NonGeneratingTurn {
    /// Rehydrate and validate a turn for local completion without model generation.
    ///
    /// # Errors
    /// Returns rehydration failures, invalid multi-agent continuation input,
    /// or checkpoint retention limit errors before publishing a checkpoint.
    pub async fn prepare(
        payload: RequestPayload,
        exec: &ExecutionContext,
        session: Option<&ResponseSession>,
        tenant_id: &str,
    ) -> ExecutorResult<Self> {
        let mut ctx = rehydrate_for_tenant(payload, exec, session, tenant_id).await?;
        // Checked against the tools a generating turn offers, its searched functions included; a multi-agent turn
        // checks each agent's view as it prepares it, and a compaction turn, which runs no agent, its public tools.
        // This turn discovers no MCP tools: its MCP names are checked when a later turn discovers them.
        if !ctx.enriched_request.multi_agent_enabled() {
            let names = ctx.checked_tool_choice_names();
            prepared_tool_view(&mut ctx)?.validate_function_tool_choice(McpDiscoveryState::PreDiscovery, names)?;
        } else if ctx.original_request.input.has_compaction_trigger() {
            ctx.validate_function_tool_choice(McpDiscoveryState::PreDiscovery)?;
        }
        super::multi_agent::prepare_without_inference(&mut ctx, exec)?;
        Ok(Self {
            ctx,
            created_at: utcnow_str(),
        })
    }

    /// Build the paired `response.created` and `response.completed` lifecycle events.
    ///
    /// # Errors
    /// Returns `serde_json::Error` if either typed event cannot be serialized.
    pub fn lifecycle_events(&self) -> Result<(Value, Value), serde_json::Error> {
        let created = serialize_to_value(&self.event("response.created", "in_progress", 0, None))?;
        let completed =
            serialize_to_value(&self.event("response.completed", "completed", 1, Some(ResponseUsage::default())))?;
        Ok((created, completed))
    }

    /// Persist this non-generating turn and publish any session checkpoint.
    ///
    /// # Errors
    /// Returns tool-preparation or storage persistence errors.
    pub async fn persist(self, exec: &ExecutionContext) -> ExecutorResult<()> {
        persist_turn(self.ctx, exec).await
    }

    fn event(
        &self,
        event_type: &'static str,
        status: &'static str,
        sequence_number: u32,
        usage: Option<ResponseUsage>,
    ) -> NonGeneratingLifecycleEvent<'_> {
        NonGeneratingLifecycleEvent {
            event_type,
            sequence_number,
            response: NonGeneratingResponse {
                id: &self.ctx.response_id,
                object: "response",
                created_at: self.created_at,
                model: &self.ctx.enriched_request.model,
                status,
                output: [],
                usage,
                incomplete_details: None,
                error: None,
                previous_response_id: self.ctx.original_request.previous_response_id.as_deref(),
                instructions: self.ctx.enriched_request.instructions.as_deref(),
                max_tool_calls: self.ctx.max_tool_calls(),
                prompt_cache_options: self.ctx.original_request.prompt_cache_options.as_ref(),
                conversation: self.ctx.conversation_id.as_deref().map(|id| ConversationRef { id }),
            },
        }
    }
}
