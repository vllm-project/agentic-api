//! Launch a coding harness: its binary, arguments, environment, and child process.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use agentic_core::error::Error;
use tokio::process::{Child, Command};

use crate::agentic_cli::Harness;
use crate::agentic_harness::{CLAUDE_CANONICAL_MODEL, HarnessEnv, prepare_claude_home_with_state, prepare_codex_home};

use super::{HarnessModel, claude_effort};

const CLAUDE_TOOLS: &str = "Bash,Edit,Read,WebSearch";

const fn harness_binary_names(harness: Harness) -> (&'static str, &'static str) {
    match harness {
        Harness::Codex => ("codex", "AGENTIC_CODEX_BIN"),
        Harness::Claude => ("claude", "AGENTIC_CLAUDE_BIN"),
    }
}

pub(super) fn harness_binary(harness: Harness) -> OsString {
    let (binary_name, override_name) = harness_binary_names(harness);
    env::var_os(override_name).unwrap_or_else(|| binary_name.into())
}

/// Verify that the selected harness binary (or its override) is available on disk or in `PATH`.
///
/// # Errors
///
/// Returns a configuration error when the binary cannot be located.
pub fn validate_harness_binary(harness: Harness) -> Result<(), Error> {
    let (_, override_name) = harness_binary_names(harness);
    let binary = harness_binary(harness);
    if !executable_available(&binary) {
        return Err(Error::Config(format!(
            "{} not found; install it or set {override_name}",
            binary.to_string_lossy()
        )));
    }
    Ok(())
}

fn executable_available(binary: &OsStr) -> bool {
    let path = Path::new(binary);
    if path.components().count() > 1 {
        path.is_file()
    } else {
        which(binary).is_some()
    }
}

fn which(binary: &OsStr) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|path| path.join(binary))
        .find(|path| path.is_file())
}

pub(super) fn harness_launch_args(
    harness: Harness,
    yolo: bool,
    claude_effort: &str,
    managed: &[String],
    passthrough: &[String],
) -> Vec<String> {
    let mut args = Vec::with_capacity(managed.len() + passthrough.len() + 3);
    match harness {
        Harness::Codex => {
            if yolo {
                args.push("--dangerously-bypass-approvals-and-sandbox".to_owned());
            }
        }
        Harness::Claude => {
            if yolo {
                args.push("--dangerously-skip-permissions".to_owned());
            }
            args.extend([
                "--model".to_owned(),
                CLAUDE_CANONICAL_MODEL.to_owned(),
                "--tools".to_owned(),
                CLAUDE_TOOLS.to_owned(),
                "--setting-sources".to_owned(),
                "user".to_owned(),
            ]);
            args.extend(["--effort".to_owned(), claude_effort.to_owned()]);
        }
    }
    args.extend_from_slice(managed);
    args.extend_from_slice(passthrough);
    args
}

pub(super) fn validate_claude_passthrough(passthrough: &[String]) -> Result<(), Error> {
    const MANAGED_FLAGS: [&str; 4] = ["--model", "--settings", "--setting-sources", "--bare"];
    if let Some(argument) = passthrough.iter().find(|argument| {
        MANAGED_FLAGS
            .iter()
            .any(|flag| argument.as_str() == *flag || argument.starts_with(&format!("{flag}=")))
    }) {
        return Err(Error::Config(format!(
            "Claude Code argument {argument} cannot be forwarded because Agentic API manages model and setting isolation"
        )));
    }
    Ok(())
}

pub(super) fn prepare_harness_environment(
    harness_model: &HarnessModel,
    gateway_url: &str,
    api_key: Option<&str>,
    inherit_claude_auth_token: bool,
    session_root: &Path,
    claude_state_root: &Path,
) -> Result<HarnessEnv, Error> {
    let inherited_auth_token = inherit_claude_auth_token
        .then(|| {
            env::var("ANTHROPIC_AUTH_TOKEN")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .flatten();
    let mut environment = match harness_model {
        HarnessModel::Codex(selection) => prepare_codex_home(
            session_root,
            gateway_url,
            &selection.model,
            &selection.capabilities,
            api_key,
        )
        .map_err(Error::from),
        HarnessModel::Claude(model) => prepare_claude_home_with_state(
            session_root,
            claude_state_root,
            gateway_url,
            model,
            inherited_auth_token.as_deref(),
            api_key,
        )
        .map_err(Error::from),
    }?;
    if matches!(harness_model, HarnessModel::Claude(_)) {
        // Claude Code gives CLAUDE_CODE_EFFORT_LEVEL precedence over --effort, so set both
        // to keep an inherited `high` from reaching the Qwen chat template.
        environment
            .environment
            .insert("CLAUDE_CODE_EFFORT_LEVEL".to_owned(), claude_effort());
    }
    Ok(environment)
}

pub(super) fn spawn_harness(
    harness: Harness,
    yolo: bool,
    passthrough: &[String],
    harness_env: &HarnessEnv,
) -> Result<Child, Error> {
    let (binary_name, override_name) = harness_binary_names(harness);
    let binary = harness_binary(harness);
    let mut harness_command = build_harness_command(&binary, harness, yolo, passthrough, harness_env);
    harness_command
        .spawn()
        .map_err(|error| Error::Config(format!("failed to launch {binary_name} ({override_name}): {error}")))
}

pub(super) async fn stop_harness(child: &mut Child) -> io::Result<ExitStatus> {
    let _ = child.kill().await;
    child.wait().await
}

pub(super) fn build_harness_command(
    binary: &OsStr,
    harness: Harness,
    yolo: bool,
    passthrough: &[String],
    harness_env: &HarnessEnv,
) -> Command {
    let mut harness_command = Command::new(binary);
    harness_command.kill_on_drop(true);
    harness_command.args(harness_launch_args(
        harness,
        yolo,
        &claude_effort(),
        &harness_env.arguments,
        passthrough,
    ));
    for name in &harness_env.environment_remove {
        harness_command.env_remove(name);
    }
    harness_command.envs(&harness_env.environment);
    harness_command.stdin(Stdio::inherit());
    harness_command.stdout(Stdio::inherit());
    harness_command.stderr(Stdio::inherit());
    harness_command
}
