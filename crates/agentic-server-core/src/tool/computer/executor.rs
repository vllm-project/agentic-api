//! The gateway executor for `{"type": "computer", "execution": "server"}`.
//!
//! Each call runs its batch of actions in the response's browser session, then reports to the model: what ran, the
//! page's address, what the browser refused, and the screenshot. The client receives the `computer_call` and a
//! `computer_call_output` whose screenshot has no image unless the declaration keeps it as a file.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use tracing::Instrument as _;
use url::Url;

use super::cdp::CdpError;
use super::lease::{ComputerLease, SessionOrigin};
use super::pool::SessionPool;
use super::{ComputerArguments, ComputerHandler, public_item_id};
use crate::tool::file_search::FileSearchService;
use crate::tool::handler::{
    GatewayExecutor, GatewayToolEventPlan, ToolError, ToolHandler, ToolOutput, ToolOutputImage,
};
use crate::tool::registry::ToolType;
use crate::types::io::input::InputImageContent;
use crate::types::io::output::{FunctionToolCall, GatewayCallStatus};
use crate::types::io::{
    ComputerAction, ComputerCall, ComputerCallOutputMessage, ComputerCallStatus, ComputerScreenshot, FunctionTool,
    OutputItem,
};
use crate::types::tools::{ComputerScreenshotRetention, ComputerToolParam};

/// Actions one call may batch.
pub(crate) const MAX_ACTIONS_PER_CALL: usize = 20;

/// Largest text one `type` action types: it travels as one browser command, so the command channel's items stay
/// bounded.
pub(crate) const MAX_TYPE_TEXT_BYTES: usize = 64 * 1024;
/// Time from the start of a call, opening the browser included, after which no further action starts and the
/// action in progress is cut off. The report and screenshot that follow fit the rest of the gateway's 60-second call
/// timeout: a browser command that does not answer in time retires the session, and the remaining browser work is
/// skipped.
const ACTION_BUDGET: Duration = Duration::from_secs(40);
/// The page address the report quotes, and the whole report: a page chooses its own address, and the report must stay
/// inside the room the screenshot leaves in the gateway's tool output limit.
const MAX_REPORTED_URL_BYTES: usize = 2 * 1024;
/// Time after the action deadline for the page address, the screenshot and its upload, so the call reports within the
/// gateway's 60-second call timeout.
const REPORT_BUDGET: Duration = Duration::from_secs(15);
const MAX_REPORT_BYTES: usize = 8 * 1024;

/// Runs computer calls in the operator's browser.
pub(crate) struct ComputerExecutor {
    pool: Arc<SessionPool>,
}

/// One request's binding of the computer tool: its session lease and what it keeps of each screenshot.
#[derive(Clone)]
pub(crate) struct ComputerExecutionParams {
    pub(crate) lease: Arc<ComputerLease>,
    pub(crate) retention: ComputerScreenshotRetention,
    pub(crate) files: Option<FileSearchService>,
}

impl ComputerExecutor {
    pub(crate) const fn new(pool: Arc<SessionPool>) -> Self {
        Self { pool }
    }

    pub(crate) const fn pool(&self) -> &Arc<SessionPool> {
        &self.pool
    }

    async fn run(&self, call_id: &str, actions: Vec<ComputerAction>, params: &ComputerExecutionParams) -> ToolOutput {
        let deadline = Instant::now() + ACTION_BUDGET;
        let mut report = String::new();
        let mut leased = match tokio::time::timeout_at(deadline.into(), params.lease.acquire()).await {
            Ok(Ok(leased)) => leased,
            Ok(Err(error)) => return ToolOutput::failure(call_id, format!("The browser is unavailable: {error}.")),
            Err(_) => return ToolOutput::failure(call_id, "The browser did not open in time."),
        };
        match leased.origin {
            SessionOrigin::Continued => {}
            SessionOrigin::Opened => report.push_str("Opened a new browser session. "),
            SessionOrigin::Replaced => {
                report.push_str(
                    "No earlier browser session was found (it expired, stopped working, another response \
                     continued it, or it was never opened here); a new one was opened. ",
                );
            }
        }
        let Some(session) = leased.session() else {
            return ToolOutput::failure(call_id, "The browser session is unavailable.");
        };
        let (ran, failure) = session.run(&actions, deadline).await;
        let _ = write!(report, "Ran {ran} of {} actions.", actions.len());
        let failed = match &failure {
            Some((index, error)) => {
                let _ = write!(report, " Action {} failed: {}.", index + 1, error);
                true
            }
            None if ran < actions.len() => {
                report.push_str(if session.is_reusable() {
                    " The remaining actions were skipped: the call ran out of time."
                } else {
                    " The remaining actions were skipped: the browser stopped responding."
                });
                true
            }
            None => false,
        };
        let report_deadline = tokio::time::Instant::from_std(deadline + REPORT_BUDGET);
        if let Some(url) = tokio::time::timeout_at(report_deadline, session.current_url())
            .await
            .ok()
            .flatten()
        {
            let _ = write!(report, " The page is {}.", truncated(&url, MAX_REPORTED_URL_BYTES));
            tracing::info!(target: "agentic.computer.audit", host = host_of(&url), "page after batch");
        }
        let events = session.take_report();
        if !events.blocked_hosts.is_empty() {
            let _ = write!(
                report,
                " The gateway's domain policy blocked requests to: {}.",
                events.blocked_hosts.join(", ")
            );
        }
        if !events.dialogs.is_empty() {
            let _ = write!(
                report,
                " The browser answered dialogs (alerts accepted, confirmations cancelled): {}.",
                events.dialogs.join("; ")
            );
        }
        if events.popups_closed > 0 {
            let _ = write!(
                report,
                " Closed {} new window(s); the browser keeps one page.",
                events.popups_closed
            );
        }
        let max_base64 = self.pool.settings().max_screenshot_base64;
        let screenshot = tokio::time::timeout_at(report_deadline, session.screenshot(max_base64))
            .await
            .unwrap_or(Err(CdpError::Timeout("Page.captureScreenshot")));
        drop(leased);
        let mut unkept = false;
        let image = match screenshot {
            Ok(data) => {
                let (image, unkept_reason) = self.image(call_id, data, params, report_deadline).await;
                if let Some(reason) = unkept_reason {
                    let _ = write!(report, " The screenshot was not kept as a file: {reason}.");
                    unkept = true;
                }
                Some(image)
            }
            Err(error) => {
                let _ = write!(report, " No screenshot: {error}.");
                None
            }
        };
        let report = truncated(&report, MAX_REPORT_BYTES).into_owned();
        // A screenshot the declaration keeps as a file but that was not stored leaves the call incomplete: the client
        // asked for the file and does not get it.
        let output = if failed || unkept || image.is_none() {
            ToolOutput::failure(call_id, report)
        } else {
            ToolOutput::success(call_id, report)
        };
        match image {
            Some(image) => output.with_image(image),
            None => output,
        }
    }

    /// The screenshot for the model, stored as a file too when the declaration keeps it, and why a screenshot the
    /// declaration keeps was not stored.
    async fn image(
        &self,
        call_id: &str,
        data: String,
        params: &ComputerExecutionParams,
        deadline: tokio::time::Instant,
    ) -> (ToolOutputImage, Option<String>) {
        let (file_id, unkept) = match (&params.retention, &params.files) {
            (ComputerScreenshotRetention::File, Some(files)) => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&data)
                    .unwrap_or_default();
                let filename = format!("computer-screenshot-{call_id}.jpg");
                match tokio::time::timeout_at(deadline, files.upload_file(&filename, "image/jpeg", "vision", bytes))
                    .await
                {
                    Ok(Ok(file)) => (Some(file.id), None),
                    Err(_) => {
                        tracing::warn!("computer screenshot was not stored in time");
                        (None, Some("it was not stored in time".to_owned()))
                    }
                    Ok(Err(error)) => {
                        let reason = error.public_message();
                        tracing::warn!(error = %reason, "computer screenshot could not be stored");
                        (None, Some(reason))
                    }
                }
            }
            (ComputerScreenshotRetention::File | ComputerScreenshotRetention::None, _) => (None, None),
        };
        let image = ToolOutputImage {
            data_url: format!("data:image/jpeg;base64,{data}"),
            file_id,
        };
        (image, unkept)
    }
}

/// `text` cut to at most `max` bytes on a character boundary, marked with an ellipsis when cut.
fn truncated(text: &str, max: usize) -> Cow<'_, str> {
    if text.len() <= max {
        return Cow::Borrowed(text);
    }
    let end = text.floor_char_boundary(max.saturating_sub('…'.len_utf8()));
    Cow::Owned(format!("{}…", &text[..end]))
}

fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

impl ToolHandler for ComputerExecutor {
    type ToolParams = ComputerToolParam;

    fn tool_type(&self) -> ToolType {
        ToolType::Computer
    }

    fn validate(&self, params: &ComputerToolParam) -> Result<(), ToolError> {
        ComputerHandler.validate(params)
    }

    fn normalize(&self, params: &ComputerToolParam) -> Vec<FunctionTool> {
        ComputerHandler.normalize(params)
    }
}

impl GatewayExecutor for ComputerExecutor {
    type ExecutionParams = ComputerExecutionParams;

    fn execute(
        &self,
        call_id: &str,
        _tool_name: &str,
        arguments: &str,
        params: &Self::ExecutionParams,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
        let call_id = call_id.to_owned();
        let arguments = ComputerArguments::parse(arguments);
        let params = params.clone();
        let span = tracing::info_span!(
            "agentic.computer.call",
            response_id = %params.lease.scope().response_id,
            call_id = %call_id,
        );
        Box::pin(
            async move {
                let Some(ComputerArguments { actions }) = arguments else {
                    return Err(ToolError::Execution(
                        "the computer call's arguments are not a valid action batch".to_owned(),
                    ));
                };
                if actions.len() > MAX_ACTIONS_PER_CALL {
                    return Err(ToolError::Execution(format!(
                        "a computer call may batch at most {MAX_ACTIONS_PER_CALL} actions; this one has {}",
                        actions.len()
                    )));
                }
                if let Some(bytes) = actions.iter().find_map(|action| match action {
                    ComputerAction::Type { text } if text.len() > MAX_TYPE_TEXT_BYTES => Some(text.len()),
                    _ => None,
                }) {
                    return Err(ToolError::Execution(format!(
                        "a computer call may type at most {MAX_TYPE_TEXT_BYTES} bytes in one action; this one types {bytes}"
                    )));
                }
                Ok(self.run(&call_id, actions, &params).await)
            }
            .instrument(span),
        )
    }

    fn plan_gateway_events(&self, call: &FunctionToolCall, params: &Self::ExecutionParams) -> GatewayToolEventPlan {
        GatewayToolEventPlan::new(self.started_output(call, params)).with_executed_follow_up()
    }

    fn started_output(&self, call: &FunctionToolCall, _params: &Self::ExecutionParams) -> Option<OutputItem> {
        Some(OutputItem::ComputerCall(ComputerCall {
            agent: call.agent.clone(),
            id: Some(public_item_id(&call.id)),
            call_id: call.call_id.clone(),
            actions: None,
            pending_safety_checks: None,
            status: Some(ComputerCallStatus::InProgress),
            extra: HashMap::new(),
        }))
    }

    fn public_output(
        &self,
        call: &FunctionToolCall,
        output: &ToolOutput,
        status: GatewayCallStatus,
        _params: &Self::ExecutionParams,
    ) -> Option<OutputItem> {
        // A batch that does not parse ran nothing: it is shown, and stored, as an empty batch, which history accepts.
        let actions = ComputerArguments::parse(&call.arguments).map_or_else(Vec::new, |arguments| arguments.actions);
        Some(OutputItem::ComputerCall(ComputerCall {
            agent: call.agent.clone(),
            id: Some(public_item_id(&call.id)),
            call_id: call.call_id.clone(),
            actions: Some(actions),
            pending_safety_checks: None,
            status: Some(call_status(output, status)),
            extra: HashMap::new(),
        }))
    }

    fn follow_up_output(
        &self,
        call: &FunctionToolCall,
        output: &ToolOutput,
        status: GatewayCallStatus,
        _params: &Self::ExecutionParams,
    ) -> Option<OutputItem> {
        let file_id = output.image.as_ref().and_then(|image| image.file_id.clone());
        Some(OutputItem::ComputerCallOutput(ComputerCallOutputMessage {
            id: Some(output_item_id(&call.id)),
            call_id: call.call_id.clone(),
            output: ComputerScreenshot::ComputerScreenshot(InputImageContent {
                file_id,
                image_url: None,
                detail: None,
                extra: serde_json::Map::new(),
            }),
            acknowledged_safety_checks: None,
            status: Some(call_status(output, status)),
            extra: HashMap::new(),
            omit_image_url: false,
        }))
    }
}

/// `incomplete` when the batch did not finish; the model-facing output says why.
fn call_status(output: &ToolOutput, status: GatewayCallStatus) -> ComputerCallStatus {
    if output.is_failure() || status != GatewayCallStatus::Completed {
        ComputerCallStatus::Incomplete
    } else {
        ComputerCallStatus::Completed
    }
}

/// The public `cuo_` ID of a call's output, sharing the call's suffix.
fn output_item_id(item_id: &str) -> String {
    let call_id = public_item_id(item_id);
    format!("cuo_{}", call_id.strip_prefix("cu_").unwrap_or(&call_id))
}
