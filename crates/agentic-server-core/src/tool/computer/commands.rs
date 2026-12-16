//! The CDP commands the computer tool sends, with the result fields it reads.

use serde::{Deserialize, Serialize};

use super::cdp::{CdpCommand, Empty};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateBrowserContext {
    /// Closing the connection disposes the context, so a dropped session leaves nothing behind in the browser.
    pub(crate) dispose_on_detach: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BrowserContextCreated {
    pub(crate) browser_context_id: String,
}

impl CdpCommand for CreateBrowserContext {
    const METHOD: &'static str = "Target.createBrowserContext";
    type Response = BrowserContextCreated;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateTarget<'a> {
    pub(crate) url: &'a str,
    pub(crate) browser_context_id: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TargetCreated {
    pub(crate) target_id: String,
}

impl CdpCommand for CreateTarget<'_> {
    const METHOD: &'static str = "Target.createTarget";
    type Response = TargetCreated;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AttachToTarget<'a> {
    pub(crate) target_id: &'a str,
    pub(crate) flatten: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Attached {
    pub(crate) session_id: String,
}

impl CdpCommand for AttachToTarget<'_> {
    const METHOD: &'static str = "Target.attachToTarget";
    type Response = Attached;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RequestPattern {
    url_pattern: &'static str,
    request_stage: &'static str,
}

/// Pauses requests before they are sent, so the URL policy decides each one.
#[derive(Serialize)]
pub(crate) struct FetchEnable {
    patterns: [RequestPattern; 1],
}

impl FetchEnable {
    /// Every request, at the request stage.
    pub(crate) const fn all() -> Self {
        Self {
            patterns: [RequestPattern {
                url_pattern: "*",
                request_stage: "Request",
            }],
        }
    }
}

impl CdpCommand for FetchEnable {
    const METHOD: &'static str = "Fetch.enable";
    type Response = Empty;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContinueRequest<'a> {
    pub(crate) request_id: &'a str,
}

impl CdpCommand for ContinueRequest<'_> {
    const METHOD: &'static str = "Fetch.continueRequest";
    type Response = Empty;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FailRequest<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) error_reason: &'static str,
}

impl CdpCommand for FailRequest<'_> {
    const METHOD: &'static str = "Fetch.failRequest";
    type Response = Empty;
}

/// Attaches to each new target, held before it runs until it is configured or closed.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetAutoAttach {
    auto_attach: bool,
    wait_for_debugger_on_start: bool,
    flatten: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    filter: Option<[TargetFilter; 3]>,
}

#[derive(Serialize)]
pub(crate) struct TargetFilter {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl SetAutoAttach {
    /// On a page or frame session: the frames and workers it starts.
    pub(crate) const fn held() -> Self {
        Self {
            auto_attach: true,
            wait_for_debugger_on_start: true,
            flatten: true,
            filter: None,
        }
    }

    /// On the browser session: every new page (popups included), shared worker, and service worker. A page or
    /// service worker is held before its first request; Chrome starts a shared worker without waiting.
    pub(crate) const fn new_targets() -> Self {
        Self {
            auto_attach: true,
            wait_for_debugger_on_start: true,
            flatten: true,
            filter: Some([
                TargetFilter { kind: "page" },
                TargetFilter { kind: "shared_worker" },
                TargetFilter { kind: "service_worker" },
            ]),
        }
    }
}

impl CdpCommand for SetAutoAttach {
    const METHOD: &'static str = "Target.setAutoAttach";
    type Response = Empty;
}

#[derive(Serialize)]
pub(crate) struct RunIfWaitingForDebugger {}

impl CdpCommand for RunIfWaitingForDebugger {
    const METHOD: &'static str = "Runtime.runIfWaitingForDebugger";
    type Response = Empty;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DetachFromTarget<'a> {
    pub(crate) session_id: &'a str,
}

impl CdpCommand for DetachFromTarget<'_> {
    const METHOD: &'static str = "Target.detachFromTarget";
    type Response = Empty;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloseTarget<'a> {
    pub(crate) target_id: &'a str,
}

impl CdpCommand for CloseTarget<'_> {
    const METHOD: &'static str = "Target.closeTarget";
    type Response = Empty;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetDeviceMetricsOverride {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) device_scale_factor: u32,
    pub(crate) mobile: bool,
}

impl CdpCommand for SetDeviceMetricsOverride {
    const METHOD: &'static str = "Emulation.setDeviceMetricsOverride";
    type Response = Empty;
}

/// Turns on page events, which include the JavaScript dialogs the session must answer.
/// Turns prerendering off: Chrome fetches a speculation-rules prerender outside the page's request interception.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetPrerenderingAllowed {
    pub(crate) is_allowed: bool,
}

impl CdpCommand for SetPrerenderingAllowed {
    const METHOD: &'static str = "Page.setPrerenderingAllowed";
    type Response = Empty;
}

#[derive(Serialize)]
pub(crate) struct PageEnable {}

impl CdpCommand for PageEnable {
    const METHOD: &'static str = "Page.enable";
    type Response = Empty;
}

/// Turns on inspector events, which report a crashed page.
#[derive(Serialize)]
pub(crate) struct InspectorEnable {}

impl CdpCommand for InspectorEnable {
    const METHOD: &'static str = "Inspector.enable";
    type Response = Empty;
}

#[derive(Serialize)]
pub(crate) struct HandleJavaScriptDialog {
    pub(crate) accept: bool,
}

impl CdpCommand for HandleJavaScriptDialog {
    const METHOD: &'static str = "Page.handleJavaScriptDialog";
    type Response = Empty;
}

#[derive(Serialize)]
pub(crate) struct Navigate<'a> {
    pub(crate) url: &'a str,
}

impl CdpCommand for Navigate<'_> {
    const METHOD: &'static str = "Page.navigate";
    type Response = Empty;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Evaluate<'a> {
    pub(crate) expression: &'a str,
    pub(crate) return_by_value: bool,
}

#[derive(Deserialize)]
pub(crate) struct Evaluated {
    pub(crate) result: RemoteValue,
}

#[derive(Deserialize)]
pub(crate) struct RemoteValue {
    #[serde(default)]
    pub(crate) value: Option<serde_json::Value>,
}

impl CdpCommand for Evaluate<'_> {
    const METHOD: &'static str = "Runtime.evaluate";
    type Response = Evaluated;
}

/// `Input.dispatchMouseEvent`. Optional fields are left out when unset.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MouseEvent {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) x: f64,
    pub(crate) y: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) button: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) buttons: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) click_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) delta_x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) delta_y: Option<f64>,
    pub(crate) modifiers: u32,
}

impl CdpCommand for MouseEvent {
    const METHOD: &'static str = "Input.dispatchMouseEvent";
    type Response = Empty;
}

/// `Input.dispatchKeyEvent`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeyEvent<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) key: &'a str,
    pub(crate) code: &'a str,
    pub(crate) windows_virtual_key_code: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<&'a str>,
    pub(crate) modifiers: u32,
}

impl CdpCommand for KeyEvent<'_> {
    const METHOD: &'static str = "Input.dispatchKeyEvent";
    type Response = Empty;
}

#[derive(Serialize)]
pub(crate) struct InsertText<'a> {
    pub(crate) text: &'a str,
}

impl CdpCommand for InsertText<'_> {
    const METHOD: &'static str = "Input.insertText";
    type Response = Empty;
}

#[derive(Serialize)]
pub(crate) struct CaptureScreenshot {
    pub(crate) format: &'static str,
    pub(crate) quality: u32,
}

#[derive(Deserialize)]
pub(crate) struct Screenshot {
    /// Base64 image bytes.
    pub(crate) data: String,
}

impl CdpCommand for CaptureScreenshot {
    const METHOD: &'static str = "Page.captureScreenshot";
    type Response = Screenshot;
}
