mod catalog;
mod harness;
mod server;

pub use server::{ensure_server_binary, run_server, server_args, server_binary_path};
use server::{server_command, stop_server};

pub use catalog::resolve_model;
#[cfg(test)]
use catalog::{CATALOG_MODEL_GRACE, CatalogBudget, MAX_CATALOG_BYTES, catalog_selection};
use catalog::{CodexModelSelection, resolve_codex_selection};
pub use harness::validate_harness_binary;
#[cfg(test)]
use harness::{build_harness_command, harness_launch_args};
use harness::{prepare_harness_environment, spawn_harness, stop_harness, validate_claude_passthrough};

use std::{path::Path, time::Duration};

use agentic_core::error::Error;
use reqwest::Client;
use tokio::time::{Instant, sleep};

use crate::{
    agentic_cli::{AttachedHarnessOptions, Harness, HarnessOptions, SourceOptions},
    agentic_harness::HarnessEnv,
    agentic_output::redact_url,
    server::shutdown_signal,
};

/// Reasoning effort passed to Claude Code unless `AGENTIC_CLAUDE_EFFORT` overrides it.
///
/// Qwen chat templates served by vLLM accept `low`, `medium`, and `xhigh`; Claude Code's
/// default of `high` is rejected by the template, so the CLI always pins a compatible value.
pub const DEFAULT_CLAUDE_EFFORT: &str = "medium";
const CLAUDE_EFFORT_ENV: &str = "AGENTIC_CLAUDE_EFFORT";
const PLACEHOLDER_MODEL: &str = "agentic-api";
/// Readiness and catalog polling schedule for a gateway the launcher did not start.
const ATTACHED_GATEWAY_POLL: PollSchedule = PollSchedule::new(Duration::from_secs(30), Duration::from_millis(250));

/// Wall-clock timeout and retry interval for gateway readiness and catalog polling.
#[derive(Clone, Copy, Debug)]
pub struct PollSchedule {
    /// Overall wall-clock budget for polling.
    pub timeout: Duration,
    /// Delay between attempts.
    pub interval: Duration,
}

impl PollSchedule {
    /// Creates a polling schedule from an overall timeout and retry interval.
    #[must_use]
    pub const fn new(timeout: Duration, interval: Duration) -> Self {
        Self { timeout, interval }
    }
}

#[must_use]
pub fn claude_effort() -> String {
    std::env::var(CLAUDE_EFFORT_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_CLAUDE_EFFORT.to_owned())
}

/// Wait until the gateway is live and, unless skipped, its upstream is ready.
///
/// # Errors
///
/// Returns a configuration error when the timeout expires.
pub async fn wait_for_gateway(
    client: &Client,
    gateway_url: &str,
    poll: PollSchedule,
    skip_llm_ready_check: bool,
) -> Result<(), Error> {
    let deadline = Instant::now() + poll.timeout;
    let health_url = format!("{}/health", gateway_url.trim_end_matches('/'));
    let ready_url = format!("{}/ready", gateway_url.trim_end_matches('/'));
    let ready = tokio::time::timeout_at(deadline, async {
        while Instant::now() < deadline {
            let health_ok = client
                .get(&health_url)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success());
            let ready_ok = skip_llm_ready_check
                || client
                    .get(&ready_url)
                    .send()
                    .await
                    .is_ok_and(|response| response.status().is_success());
            if health_ok && ready_ok {
                // A completed future can win timeout polling after the deadline.
                return Instant::now() < deadline;
            }
            sleep(poll.interval).await;
        }
        false
    })
    .await
    .unwrap_or(false);

    if ready {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "gateway did not become ready at {}",
            redact_url(gateway_url)
        )))
    }
}

/// The model a harness will run, with the metadata that harness needs to configure it.
#[derive(Debug)]
enum HarnessModel {
    Codex(CodexModelSelection),
    Claude(String),
}

enum HarnessModelSource<'a> {
    Session(&'a SourceOptions),
    Attached(&'a str),
}

struct HarnessLaunchSpec<'a> {
    harness: Harness,
    gateway_url: &'a str,
    api_key: Option<&'a str>,
    model_source: HarnessModelSource<'a>,
    poll: PollSchedule,
    skip_llm_ready_check: bool,
    inherit_claude_auth_token: bool,
}

/// Resolve the model each harness will run.
///
/// Codex reads its model and capabilities from the gateway catalog; Claude Code keeps using the
/// upstream model listing (or explicit attached model), which needs no capability metadata.
///
/// # Errors
///
/// Returns a configuration error when no model can be resolved.
async fn resolve_harness_model(client: &Client, spec: &HarnessLaunchSpec<'_>) -> Result<HarnessModel, Error> {
    match spec.harness {
        Harness::Codex => {
            let requested_model = match spec.model_source {
                HarnessModelSource::Session(source) => source.upstream.as_ref().and(source.model.as_deref()),
                HarnessModelSource::Attached(model) => Some(model),
            };
            Ok(HarnessModel::Codex(
                resolve_codex_selection(client, spec.gateway_url, requested_model, spec.api_key, spec.poll).await?,
            ))
        }
        Harness::Claude => {
            let model = match spec.model_source {
                HarnessModelSource::Session(source) => resolve_model(client, source, spec.api_key).await?,
                HarnessModelSource::Attached(model) => model.to_owned(),
            };
            Ok(HarnessModel::Claude(model))
        }
    }
}

async fn prepare_harness_launch(
    spec: &HarnessLaunchSpec<'_>,
    session_root: &Path,
    claude_state_root: &Path,
) -> Result<HarnessEnv, Error> {
    let client = gateway_client()?;
    wait_for_gateway(&client, spec.gateway_url, spec.poll, spec.skip_llm_ready_check).await?;
    let model = resolve_harness_model(&client, spec).await?;
    prepare_harness_environment(
        &model,
        spec.gateway_url,
        spec.api_key,
        spec.inherit_claude_auth_token,
        session_root,
        claude_state_root,
    )
}

/// Run one gateway-plus-harness session and return the harness exit status.
///
/// # Errors
///
/// Returns an error when a child cannot start or readiness fails.
pub async fn run_session(
    current_exe: &Path,
    harness: Harness,
    options: HarnessOptions,
) -> Result<std::process::ExitStatus, Error> {
    if matches!(harness, Harness::Claude) {
        if options.source.upstream.is_none() {
            return Err(Error::Config(
                "Claude Code requires --upstream; direct Messages inference is not supported yet".to_owned(),
            ));
        }
        validate_claude_passthrough(&options.harness_args)?;
    }
    let shutdown = shutdown_signal()?;
    tokio::pin!(shutdown);
    let gateway_url = format!("http://{}:{}", options.common.gateway_host, options.common.gateway_port);
    let session_root = create_session_root("agentic-api-session")?;
    let claude_state_root = harness_state_root(harness, session_root.path())?;
    let mut server = server_command(current_exe, &options.source, &options.common)?.spawn()?;
    let spec = HarnessLaunchSpec {
        harness,
        gateway_url: &gateway_url,
        api_key: options.common.api_key.as_deref(),
        model_source: HarnessModelSource::Session(&options.source),
        poll: PollSchedule::new(
            Duration::from_secs_f64(options.common.llm_ready_timeout_s),
            Duration::from_secs_f64(options.common.llm_ready_interval_s),
        ),
        skip_llm_ready_check: options.common.skip_llm_ready_check,
        inherit_claude_auth_token: true,
    };
    let result = async {
        let preparation = prepare_harness_launch(&spec, session_root.path(), &claude_state_root);
        let harness_env = tokio::select! {
            biased;
            () = &mut shutdown => return stop_server(&mut server).await.map_err(Into::into),
            status = server.wait() => return Err(Error::LlmProcessExited { status: status?.to_string() }),
            result = preparation => result?,
        };
        if !options.common.quiet {
            println!("{}", harness_env.summary);
        }
        let mut harness_child = spawn_harness(harness, options.common.yolo, &options.harness_args, &harness_env)?;
        tokio::select! {
            status = harness_child.wait() => status.map_err(Into::into),
            () = &mut shutdown => stop_harness(&mut harness_child).await.map_err(Into::into),
            status = server.wait() => {
                let _ = stop_harness(&mut harness_child).await;
                Err(Error::LlmProcessExited { status: status?.to_string() })
            }
        }
    }
    .await;
    cleanup(&mut server, session_root.path()).await;
    result
}

/// Launch a coding harness against an already-running Agentic API gateway.
///
/// # Errors
///
/// Returns an error when the gateway is not ready, configuration cannot be written, or the harness cannot start.
pub async fn run_attached_harness(
    harness: Harness,
    options: AttachedHarnessOptions,
) -> Result<std::process::ExitStatus, Error> {
    if matches!(harness, Harness::Claude) {
        validate_claude_passthrough(&options.harness_args)?;
    }
    let shutdown = shutdown_signal()?;
    tokio::pin!(shutdown);
    let session_root = create_session_root("agentic-api-harness")?;
    let claude_state_root = harness_state_root(harness, session_root.path())?;
    let spec = HarnessLaunchSpec {
        harness,
        gateway_url: &options.gateway_url,
        api_key: options.api_key.as_deref(),
        model_source: HarnessModelSource::Attached(&options.model),
        poll: ATTACHED_GATEWAY_POLL,
        skip_llm_ready_check: false,
        inherit_claude_auth_token: false,
    };

    let result = async {
        let preparation = prepare_harness_launch(&spec, session_root.path(), &claude_state_root);
        let harness_env = tokio::select! {
            biased;
            () = &mut shutdown => {
                return Err(Error::Config("interrupted while preparing harness".to_owned()));
            }
            result = preparation => result?,
        };
        if !options.quiet {
            println!("{}", harness_env.summary);
        }
        let mut child = spawn_harness(harness, options.yolo, &options.harness_args, &harness_env)?;
        tokio::select! {
            status = child.wait() => status.map_err(Into::into),
            () = &mut shutdown => stop_harness(&mut child).await.map_err(Into::into),
        }
    }
    .await;
    let _ = tokio::fs::remove_dir_all(session_root.path()).await;
    result
}

async fn cleanup(server: &mut tokio::process::Child, session_root: &Path) {
    if let Err(error) = stop_server(server).await {
        tracing::warn!(%error, "gateway process cleanup failed");
    }
    let _ = tokio::fs::remove_dir_all(session_root).await;
}

struct SessionRoot {
    directory: tempfile::TempDir,
}

impl SessionRoot {
    fn path(&self) -> &Path {
        self.directory.path()
    }
}

fn create_session_root(prefix: &str) -> Result<SessionRoot, Error> {
    let prefix = format!("{prefix}-");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(SessionRoot {
        directory: builder.tempdir()?,
    })
}

fn harness_state_root(
    harness: crate::agentic_cli::Harness,
    temporary_root: &Path,
) -> Result<std::path::PathBuf, Error> {
    match harness {
        crate::agentic_cli::Harness::Claude => Ok(agentic_core::config::agentic_api_home()?
            .join("harnesses")
            .join("claude")),
        crate::agentic_cli::Harness::Codex => Ok(temporary_root.to_owned()),
    }
}

fn gateway_client() -> Result<Client, Error> {
    Client::builder()
        .timeout(Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(Error::HttpClient)
}

#[cfg(test)]
mod tests;
