use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use futures::future::LocalBoxFuture;

use crate::app::ServerConfig;
use crate::auth::OidcConfig;
use crate::telemetry::{self, DEFAULT_SHUTDOWN_TIMEOUT, TelemetryConfig, TelemetryError, TelemetryGuard};
use agentic_core::config::{
    Config, DEFAULT_MAX_CONCURRENT_GATEWAY_CALLS, PostgresConfig, SCHEMA_READY_ENV, ToolRuntimeConfig,
    default_database_url_in, ensure_agentic_api_home, normalize_base_url, parse_schema_ready_env,
};
use agentic_core::error::Error;
use agentic_core::executor::{
    MESSAGES_RESULT_KEY_ENV, MULTI_AGENT_TRANSCRIPT_KEY_ENV, MessagesResultKey, TranscriptSealer,
};
use agentic_core::tool::MCP_ALLOWED_HOSTS_ENV;
use agentic_core::types::file_search::FileSearchConfig;
use agentic_core::types::messages::{GATEWAY_TOOL_ALIASES_ENV, UPSTREAM_SERVER_TOOLS_ENV, UpstreamServerTools};
use agentic_core::utils::{parse_comma_list, trim_non_empty};
use tracing::warn;

#[cfg(feature = "embedded-code-interpreter")]
mod code_interpreter_startup;
mod config_file;
mod responses_config;
use crate::server;
mod environment;
#[cfg(feature = "openapi")]
use environment::parse_openapi_docs_env;
use environment::{
    CodeInterpreterEnvironmentValues, code_interpreter_config_from_operator_values, database_configs_from_env,
    parse_env_nonzero_usize, parse_env_nonzero_usize_value, sqlite_config_from_env,
};
mod server_settings;
mod web_fetch_config;
mod web_search_config;
use responses_config::{generated_responses_file_config, resolve_responses_config};

use config_file::{CodeInterpreterFileConfig, FileConfig, McpFileConfig, MessagesGatewayFileConfig, ToolsFileConfig};
use server::GatewayOptions;
use server_settings::{RateLimitArgs, generated_server_file_config, resolve_max_request_body_size, resolve_rate_limit};
use web_fetch_config::resolve_web_fetch_config;
use web_search_config::{generated_web_search_file_config, resolve_web_search_config};

/// Native startup supplied without adding an engine dependency to the published server crate.
pub type DirectRunner = for<'a> fn(
    Config,
    GatewayOptions<'a>,
    PathBuf,
    Option<String>,
) -> LocalBoxFuture<'a, Result<(), server::ServerError>>;

#[derive(Args, Clone)]
struct CommonArgs {
    #[arg(long, env = "OPENAI_API_KEY", hide_env_values = true, global = true)]
    openai_api_key: Option<String>,

    /// OIDC issuer for optional inbound bearer-token authentication.
    #[arg(long, env = "OIDC_ISSUER", global = true)]
    oidc_issuer: Option<String>,

    /// Required bearer-token audience when `OIDC_ISSUER` is configured.
    #[arg(long, env = "OIDC_AUDIENCE", global = true)]
    oidc_audience: Option<String>,

    #[arg(long, env = "GATEWAY_HOST", default_value = "0.0.0.0", global = true)]
    gateway_host: String,

    #[arg(long, env = "GATEWAY_PORT", default_value_t = 9000, global = true)]
    gateway_port: u16,

    #[arg(long, default_value_t = 600.0, global = true)]
    llm_ready_timeout_s: f64,

    #[arg(long, default_value_t = 2.0, global = true)]
    llm_ready_interval_s: f64,

    /// Skip the upstream /health readiness probe. Useful for hosted OpenAI-compatible providers.
    #[arg(long, env = "SKIP_LLM_READY_CHECK", default_value_t = false, global = true)]
    skip_llm_ready_check: bool,

    /// Maximum serialized request size in bytes for HTTP bodies and WebSocket messages.
    /// Covers JSON overhead, replayed history, and base64 attachments; unrelated to the
    /// upstream token context limit. Overrides `AGENTIC_MAX_REQUEST_BODY_SIZE_BYTES` and
    /// `server.max_request_body_size_bytes` in the configuration file.
    #[arg(long, global = true)]
    max_request_body_size_bytes: Option<NonZeroUsize>,

    #[command(flatten)]
    rate_limit: RateLimitArgs,

    /// `SQLite` or `PostgreSQL` URL for conversation and response storage.
    /// Defaults to `agentic_api.db` in the Agentic API home directory.
    #[arg(
        long,
        visible_alias = "database-url",
        env = "DATABASE_URL",
        hide_env_values = true,
        global = true
    )]
    db_url: Option<String>,
}

fn oidc_config_from_values(
    issuer: Option<&str>,
    audience: Option<&str>,
) -> Result<Option<OidcConfig>, server::ServerError> {
    match (issuer, audience) {
        (None, None) => Ok(None),
        (Some(issuer), Some(audience)) => Ok(Some(OidcConfig::new(issuer, audience)?)),
        _ => Err(Error::Config("OIDC_ISSUER and OIDC_AUDIENCE must be configured together".to_owned()).into()),
    }
}

#[derive(Parser)]
#[command(
    name = "agentic-server",
    about = "Stateful API gateway for vLLM Responses API",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Base URL for the standalone OpenAI-compatible inference server.
    #[arg(long, env = "LLM_API_BASE")]
    llm_api_base: Option<String>,

    /// Override the model in model.config when using the native runtime.
    #[arg(long, conflicts_with = "llm_api_base")]
    model: Option<String>,

    #[command(flatten)]
    common: CommonArgs,
}

#[derive(Subcommand)]
enum Commands {
    /// Spawn vLLM and run the gateway in the foreground
    Serve {
        /// Model name or path
        model: String,

        /// vLLM server port
        #[arg(long, default_value_t = 8000)]
        port: u16,

        /// Additional arguments passed through to vLLM
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        llm_args: Vec<String>,
    },
}

fn resolve_messages_result_key(
    value: Result<String, std::env::VarError>,
) -> Result<Option<Arc<MessagesResultKey>>, Error> {
    match value {
        Ok(value) => MessagesResultKey::from_env_value(Some(&value))
            .map(|key| key.map(Arc::new))
            .map_err(|error| Error::Config(error.to_string())),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(Error::Config(format!(
            "failed to read {MESSAGES_RESULT_KEY_ENV}: {error}"
        ))),
    }
}

fn build_config(
    llm_api_base: String,
    agentic_home: &Path,
    common: &CommonArgs,
    file: &FileConfig,
) -> Result<Config, Error> {
    // Only the default SQLite database in the Agentic API home may be recreated at startup;
    // an explicit DATABASE_URL or `database_url` in config.toml is never recreated.
    let configured_db_url = common.db_url.clone().or_else(|| file.database_url.clone());
    let (db_url, postgres, sqlite) = if let Some(url) = configured_db_url {
        let (postgres, sqlite) = database_configs_from_env(&url)?;
        (Some(url), postgres, sqlite)
    } else {
        let mut sqlite = sqlite_config_from_env()?;
        sqlite.recreate_outdated_schema = true;
        (
            Some(default_database_url_in(agentic_home)?),
            PostgresConfig::default(),
            sqlite,
        )
    };
    let schema_ready = parse_schema_ready_env(std::env::var(SCHEMA_READY_ENV))?;
    let web_search = resolve_web_search_config(&file.web_search, environment_value)?;
    let web_fetch = resolve_web_fetch_config(&file.web_fetch, environment_value)?;
    let mcp_allowed_hosts = environment_value(MCP_ALLOWED_HOSTS_ENV)
        .map_or_else(|| file.mcp.allowed_hosts.clone(), |value| parse_comma_list(&value));
    let messages_gateway_tool_aliases = resolve_optional_env_override(
        std::env::var(GATEWAY_TOOL_ALIASES_ENV).ok(),
        file.messages_gateway.tool_aliases.as_deref(),
    );
    let messages_upstream_server_tools = resolve_optional_env_override(
        std::env::var(UPSTREAM_SERVER_TOOLS_ENV).ok(),
        file.messages_gateway.upstream_server_tools.as_deref(),
    );
    if let Some(raw) = &messages_upstream_server_tools {
        UpstreamServerTools::parse(raw).map_err(Error::Config)?;
    }
    let messages_result_key = resolve_messages_result_key(std::env::var(MESSAGES_RESULT_KEY_ENV))?;
    let multi_agent_transcript_key = TranscriptSealer::from_env_value(std::env::var(MULTI_AGENT_TRANSCRIPT_KEY_ENV))?;
    let max_concurrent_gateway_calls_default = file
        .tools
        .max_concurrent_gateway_calls
        .unwrap_or(DEFAULT_MAX_CONCURRENT_GATEWAY_CALLS);
    let max_concurrent_gateway_calls = parse_env_nonzero_usize(
        "AGENTIC_MAX_CONCURRENT_GATEWAY_CALLS",
        max_concurrent_gateway_calls_default,
    )?;
    let code_interpreter = code_interpreter_config_from_operator_values(
        &file.code_interpreter,
        CodeInterpreterEnvironmentValues::from_process(),
    )?;
    let responses_config = resolve_responses_config(&file.responses)?;
    Ok(Config {
        llm_api_base,
        openai_api_key: common.openai_api_key.clone(),
        llm_ready_timeout_s: common.llm_ready_timeout_s,
        llm_ready_interval_s: common.llm_ready_interval_s,
        skip_llm_ready_check: common.skip_llm_ready_check,
        db_url,
        schema_ready,
        postgres,
        sqlite,
        max_request_body_size: resolve_max_request_body_size(
            common.max_request_body_size_bytes,
            file.server.max_request_body_size_bytes,
        )?
        .get(),
        tools: ToolRuntimeConfig {
            file_search: FileSearchConfig {
                sqlite_vec_extension_path: std::env::var_os("AGENTIC_FILE_SEARCH_SQLITE_VEC_EXTENSION_PATH")
                    .map(PathBuf::from)
                    .or_else(|| file.file_search.sqlite_vec_extension_path.clone()),
                files_storage_dir: std::env::var_os("AGENTIC_FILES_STORAGE_DIR")
                    .map(PathBuf::from)
                    .or_else(|| file.files.storage_dir.clone())
                    .or_else(|| Some(agentic_home.join("files"))),
                embedding_base_url: environment_value("AGENTIC_FILE_SEARCH_EMBEDDING_BASE_URL")
                    .or_else(|| file.file_search.embedding_base_url.clone()),
                embedding_model: environment_value("AGENTIC_FILE_SEARCH_EMBEDDING_MODEL")
                    .or_else(|| file.file_search.embedding_model.clone()),
                embedding_api_key: environment_value("AGENTIC_FILE_SEARCH_EMBEDDING_API_KEY")
                    .or_else(|| file.file_search.api_key_env.as_deref().and_then(environment_value)),
            },
            web_search,
            web_fetch,
            mcp_servers: file.mcp_servers.clone(),
            mcp_allowed_hosts,
            messages_gateway_tool_aliases,
            messages_upstream_server_tools,
            messages_result_key,
            multi_agent_transcript_key,
            code_interpreter,
            max_concurrent_gateway_calls,
        },
        responses: responses_config,
        model_capabilities: file.model_capabilities(),
    })
}

fn gateway_options<'a>(
    common: &'a CommonArgs,
    file: &FileConfig,
    oidc: Option<OidcConfig>,
) -> Result<GatewayOptions<'a>, Error> {
    let cors_allowed_origins = environment_value("CORS_ALLOWED_ORIGINS")
        .map(|value| parse_comma_list(&value))
        .unwrap_or_default();
    #[cfg(feature = "openapi")]
    let enable_openapi_docs = parse_openapi_docs_env(std::env::var("ENABLE_OPENAPI_DOCS"))?;
    let rate_limit = resolve_rate_limit(&common.rate_limit, &file.server)?;
    Ok(GatewayOptions {
        host: &common.gateway_host,
        port: common.gateway_port,
        max_request_body_size: resolve_max_request_body_size(
            common.max_request_body_size_bytes,
            file.server.max_request_body_size_bytes,
        )?,
        server_config: ServerConfig {
            cors_allowed_origins,
            #[cfg(feature = "openapi")]
            enable_openapi_docs,
            rate_limit,
        },
        oidc,
    })
}

fn generated_file_config(
    llm_api_base: String,
    common: &CommonArgs,
    config: &Config,
    gateway: &GatewayOptions<'_>,
) -> FileConfig {
    FileConfig {
        llm_api_base: Some(llm_api_base),
        web_search: generated_web_search_file_config(&config.tools.web_search),
        mcp: McpFileConfig {
            allowed_hosts: config.tools.mcp_allowed_hosts.clone(),
        },
        server: generated_server_file_config(
            common.max_request_body_size_bytes,
            &common.rate_limit,
            gateway.max_request_body_size,
            gateway.server_config.rate_limit,
        ),
        tools: ToolsFileConfig {
            max_concurrent_gateway_calls: (config.tools.max_concurrent_gateway_calls
                != DEFAULT_MAX_CONCURRENT_GATEWAY_CALLS)
                .then_some(config.tools.max_concurrent_gateway_calls),
        },
        code_interpreter: CodeInterpreterFileConfig::default(),
        messages_gateway: MessagesGatewayFileConfig {
            tool_aliases: config.tools.messages_gateway_tool_aliases.clone(),
            upstream_server_tools: config.tools.messages_upstream_server_tools.clone(),
        },
        responses: generated_responses_file_config(&config.responses),
        mcp_servers: HashMap::new(),
        ..FileConfig::default()
    }
}

fn resolve_startup_config<'a>(
    raw_llm_api_base: String,
    agentic_home: &Path,
    common: &'a CommonArgs,
    loaded_file_config: Option<FileConfig>,
    oidc_config: Option<OidcConfig>,
) -> Result<(Config, GatewayOptions<'a>), Error> {
    let normalized_base = normalize_base_url(&raw_llm_api_base);
    if let Some(file_config) = loaded_file_config {
        let config = build_config(normalized_base, agentic_home, common, &file_config)?;
        let gateway = gateway_options(common, &file_config, oidc_config)?;
        return Ok((config, gateway));
    }
    let empty = FileConfig::default();
    let config = build_config(normalized_base.clone(), agentic_home, common, &empty)?;
    let gateway = gateway_options(common, &empty, oidc_config)?;
    let generated = generated_file_config(raw_llm_api_base, common, &config, &gateway);
    if let Some(existing) = generated.create_if_missing(agentic_home)? {
        let config = build_config(normalized_base, agentic_home, common, &existing)?;
        let gateway = gateway_options(common, &existing, gateway.oidc)?;
        return Ok((config, gateway));
    }
    Ok((config, gateway))
}

fn environment_value(name: &str) -> Option<String> {
    trim_non_empty(std::env::var(name).ok().as_deref())
}

fn resolve_optional_env_override(env: Option<String>, file: Option<&str>) -> Option<String> {
    match env {
        Some(raw) => trim_non_empty(Some(&raw)),
        None => file.map(str::to_owned),
    }
}

/// Upper bound for stopping the runtime once the gateway has drained. Request
/// tasks the drain deadline abandoned are dropped here, which finalizes their
/// spans and metrics; only in-flight blocking work can hold this up.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Run the gateway CLI with an optional native runtime supplied by the composition binary.
///
/// # Errors
/// Returns configuration, startup, or gateway failures after draining telemetry.
pub fn main(direct: Option<DirectRunner>) -> Result<(), server::ServerError> {
    #[cfg(feature = "embedded-code-interpreter")]
    if let Some(result) = code_interpreter_startup::run_worker() {
        return result.map_err(Into::into);
    }
    // Parse first so `--help`/`--version` never build exporters.
    let cli = Cli::parse();
    let agentic_home = ensure_agentic_api_home()?;
    let loaded_file_config = FileConfig::load(&agentic_home)?;
    #[cfg(feature = "embedded-code-interpreter")]
    code_interpreter_startup::prepare(loaded_file_config.as_ref())?;
    // Providers and the subscriber are created outside the runtime so the
    // guard outlives every task.
    let telemetry_config = TelemetryConfig::from_env().map_err(TelemetryError::from)?;
    let telemetry = telemetry::init(&telemetry_config)?;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = runtime.block_on(run(cli, agentic_home, loaded_file_config, direct));
    // Stop the runtime before flushing telemetry: connection tasks that outlived
    // the gateway drain are dropped now, so their final measurements land in
    // providers that are still accepting them.
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    shutdown_telemetry(telemetry);
    result
}

/// Flush exported telemetry after the runtime has stopped; failures are
/// logged rather than surfaced because the gateway result is what matters.
fn shutdown_telemetry(telemetry: TelemetryGuard) {
    if let Err(error) = telemetry.shutdown_blocking(DEFAULT_SHUTDOWN_TIMEOUT) {
        warn!(%error, "telemetry shutdown incomplete");
    }
}

async fn run(
    cli: Cli,
    agentic_home: PathBuf,
    loaded_file_config: Option<FileConfig>,
    direct: Option<DirectRunner>,
) -> Result<(), server::ServerError> {
    let Cli {
        command,
        llm_api_base,
        model,
        common,
    } = cli;
    let oidc_config = oidc_config_from_values(common.oidc_issuer.as_deref(), common.oidc_audience.as_deref())?;

    if command.is_none()
        && llm_api_base.is_none()
        && let Some(run_direct) = direct
    {
        let file_config = loaded_file_config.unwrap_or_default();
        let config = build_config(String::new(), &agentic_home, &common, &file_config)?;
        let gateway = gateway_options(&common, &file_config, oidc_config)?;
        return run_direct(config, gateway, agentic_home, model).await;
    }
    match command {
        None => {
            if model.is_some() {
                return Err(Error::Config("--model requires agentic-server-native".to_owned()).into());
            }
            let base = llm_api_base
                .or_else(|| loaded_file_config.as_ref().and_then(|file| file.llm_api_base.clone()))
                .ok_or_else(|| {
                    Error::Config(
                        "standalone mode requires llm_api_base in config.toml, LLM_API_BASE, or --llm-api-base; use `agentic-server serve <model>` for integrated mode"
                            .to_owned(),
                    )
                })?;
            let (config, gateway) =
                resolve_startup_config(base, &agentic_home, &common, loaded_file_config, oidc_config)?;
            server::run(config, gateway).await
        }
        Some(Commands::Serve { model, port, llm_args }) => {
            if llm_api_base.is_some() {
                return Err(Error::Config(
                    "--llm-api-base is only valid in standalone mode; remove it when using `serve`".to_owned(),
                )
                .into());
            }
            let (config, gateway) = resolve_startup_config(
                format!("http://127.0.0.1:{port}"),
                &agentic_home,
                &common,
                loaded_file_config,
                oidc_config,
            )?;
            let mut args = vec!["--model".to_owned(), model];
            args.push("--port".to_owned());
            args.push(port.to_string());
            args.extend(llm_args);
            server::run_with_llm(config, gateway, args).await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU64, NonZeroUsize};
    use std::time::Duration;

    use clap::{CommandFactory, Parser};

    use super::config_file::FileConfig;
    use super::environment::{
        CodeInterpreterEnvironmentValues, code_interpreter_config_from_operator_values, database_configs_from_env,
        parse_env_bool_value, parse_env_duration_value, parse_env_nonzero_u64_value, parse_env_nonzero_usize_value,
        parse_env_optional_duration_value, parse_env_temp_store_value, parse_env_u32_value, parse_env_u64_value,
    };
    use super::server_settings::resolve_max_request_body_size_value;
    use super::{Cli, Commands, oidc_config_from_values};
    use crate::app::DEFAULT_MAX_REQUEST_BODY_SIZE;
    use agentic_core::config::{
        DEFAULT_POSTGRES_ACQUIRE_TIMEOUT_SECONDS, DEFAULT_POSTGRES_IDLE_TIMEOUT_SECONDS,
        DEFAULT_POSTGRES_LOCK_TIMEOUT_SECONDS, DEFAULT_POSTGRES_MAX_CONNECTIONS,
        DEFAULT_POSTGRES_MIGRATION_TIMEOUT_SECONDS, DEFAULT_POSTGRES_STATEMENT_TIMEOUT_SECONDS,
        DEFAULT_SQLITE_MAX_CONNECTIONS, SqliteTempStore,
    };

    #[tokio::test]
    async fn native_startup_ignores_a_saved_http_url_and_passes_the_model_override() {
        fn native(
            config: super::Config,
            gateway: super::GatewayOptions<'_>,
            home: super::PathBuf,
            model: Option<String>,
        ) -> super::LocalBoxFuture<'_, Result<(), super::server::ServerError>> {
            Box::pin(async move {
                assert!(config.llm_api_base.is_empty());
                assert_eq!(gateway.port, 1234);
                assert!(gateway.oidc.map(|_| ()).is_none());
                assert!(home.is_dir());
                assert_eq!(model.as_deref(), Some("override"));
                Ok(())
            })
        }
        let cli = Cli::parse_from(["agentic-server-native", "--model", "override", "--gateway-port", "1234"]);
        let home = tempfile::tempdir().unwrap();
        let file = FileConfig {
            llm_api_base: Some("invalid-saved-http-url".to_owned()),
            ..FileConfig::default()
        };
        super::run(cli, home.path().to_owned(), Some(file), Some(native))
            .await
            .unwrap();
    }

    #[test]
    fn serve_uses_common_args_before_subcommand() {
        let cli = Cli::parse_from(["agentic-server", "--llm-ready-timeout-s", "0.1", "serve", "model-a"]);
        assert!((cli.common.llm_ready_timeout_s - 0.1).abs() < f64::EPSILON);
        assert!(matches!(cli.command, Some(Commands::Serve { .. })));
    }

    #[test]
    fn serve_uses_common_args_after_subcommand() {
        let cli = Cli::parse_from(["agentic-server", "serve", "--llm-ready-timeout-s", "0.1", "model-a"]);
        assert!((cli.common.llm_ready_timeout_s - 0.1).abs() < f64::EPSILON);
        assert!(matches!(cli.command, Some(Commands::Serve { .. })));
    }

    #[test]
    fn skip_llm_ready_check_can_be_set_from_cli() {
        let cli = Cli::parse_from([
            "agentic-server",
            "--llm-api-base",
            "http://localhost:8000",
            "--skip-llm-ready-check",
        ]);
        assert!(cli.common.skip_llm_ready_check);
    }

    #[test]
    fn standalone_base_url_uses_llm_api_base_flag() {
        let cli = Cli::parse_from(["agentic-server", "--llm-api-base", "http://localhost:8000"]);

        assert_eq!(cli.llm_api_base.as_deref(), Some("http://localhost:8000"));
    }

    #[test]
    fn oidc_configuration_requires_issuer_and_audience_together() {
        assert!(oidc_config_from_values(None, None).expect("disabled OIDC").is_none());
        assert!(oidc_config_from_values(Some("https://issuer.example"), None).is_err());
        assert!(oidc_config_from_values(None, Some("agentic-api")).is_err());
        assert!(
            oidc_config_from_values(Some("https://issuer.example"), Some("agentic-api"))
                .expect("complete OIDC configuration")
                .is_some()
        );
    }

    #[test]
    fn container_runtime_options_are_bound_to_environment_variables() {
        let command = Cli::command();

        for (argument, expected_env) in [
            ("llm_api_base", "LLM_API_BASE"),
            ("gateway_host", "GATEWAY_HOST"),
            ("gateway_port", "GATEWAY_PORT"),
            ("oidc_issuer", "OIDC_ISSUER"),
            ("oidc_audience", "OIDC_AUDIENCE"),
        ] {
            let env = command
                .get_arguments()
                .find(|arg| arg.get_id() == argument)
                .and_then(clap::Arg::get_env)
                .unwrap_or_else(|| panic!("{argument} must be configurable through {expected_env}"));

            assert_eq!(env, expected_env);
        }
    }

    #[test]
    fn sqlite_tuning_is_env_only_not_cli() {
        let mut help = Vec::new();
        Cli::command().write_long_help(&mut help).expect("render help");
        let help = String::from_utf8(help).expect("help is utf8");

        assert!(!help.contains("--sqlite-journal-size-limit-bytes"));
        assert!(!help.contains("--sqlite-max-connections"));
        assert!(!help.contains("--sqlite-temp-store"));
        assert!(!help.contains("--sqlite-mmap-size-bytes"));

        assert!(
            Cli::try_parse_from([
                "agentic-server",
                "--llm-api-base",
                "http://localhost:8000",
                "--sqlite-temp-store",
                "memory",
            ])
            .is_err()
        );
    }

    #[test]
    fn sqlite_tuning_env_parser_uses_defaults_and_rejects_invalid_values() {
        assert_eq!(
            parse_env_u32_value(
                "SQLITE_MAX_CONNECTIONS",
                Err(std::env::VarError::NotPresent),
                DEFAULT_SQLITE_MAX_CONNECTIONS
            )
            .expect("default value"),
            DEFAULT_SQLITE_MAX_CONNECTIONS
        );
        assert_eq!(
            parse_env_u32_value(
                "SQLITE_MAX_CONNECTIONS",
                Ok("6".to_owned()),
                DEFAULT_SQLITE_MAX_CONNECTIONS
            )
            .expect("parsed value"),
            6
        );
        assert!(
            parse_env_u32_value(
                "SQLITE_MAX_CONNECTIONS",
                Ok("0".to_owned()),
                DEFAULT_SQLITE_MAX_CONNECTIONS
            )
            .is_err()
        );
        assert!(
            parse_env_u32_value(
                "SQLITE_MAX_CONNECTIONS",
                Ok("not-a-number".to_owned()),
                DEFAULT_SQLITE_MAX_CONNECTIONS
            )
            .is_err()
        );

        assert_eq!(
            parse_env_u64_value("SQLITE_MMAP_SIZE_BYTES", Err(std::env::VarError::NotPresent), 1_024)
                .expect("default value"),
            1_024
        );
        assert_eq!(
            parse_env_u64_value("SQLITE_MMAP_SIZE_BYTES", Ok("4096".to_owned()), 1_024).expect("parsed value"),
            4_096
        );
        assert!(parse_env_u64_value("SQLITE_MMAP_SIZE_BYTES", Ok("not-a-number".to_owned()), 1_024).is_err());

        assert_eq!(
            parse_env_temp_store_value(Err(std::env::VarError::NotPresent)).expect("default temp store"),
            SqliteTempStore::Memory
        );
        assert_eq!(
            parse_env_temp_store_value(Ok("file".to_owned())).expect("file temp store"),
            SqliteTempStore::File
        );
        assert_eq!(
            parse_env_temp_store_value(Ok("2".to_owned())).expect("memory temp store"),
            SqliteTempStore::Memory
        );
        assert!(parse_env_temp_store_value(Ok("invalid".to_owned())).is_err());
    }

    #[test]
    fn gateway_concurrency_env_parser_requires_a_nonzero_value() {
        let default = agentic_core::config::DEFAULT_MAX_CONCURRENT_GATEWAY_CALLS;
        assert_eq!(
            parse_env_nonzero_usize_value(
                "AGENTIC_MAX_CONCURRENT_GATEWAY_CALLS",
                Err(std::env::VarError::NotPresent),
                default,
            )
            .expect("default value"),
            default
        );
        assert_eq!(
            parse_env_nonzero_usize_value("AGENTIC_MAX_CONCURRENT_GATEWAY_CALLS", Ok("3".to_owned()), default,)
                .expect("positive value")
                .get(),
            3
        );
        assert!(
            parse_env_nonzero_usize_value("AGENTIC_MAX_CONCURRENT_GATEWAY_CALLS", Ok("0".to_owned()), default,)
                .is_err()
        );
    }

    #[test]
    fn code_interpreter_environment_parsers_are_strict_and_default_disabled() {
        assert!(
            !parse_env_bool_value(
                "AGENTIC_CODE_INTERPRETER_ENABLED",
                Err(std::env::VarError::NotPresent),
                false,
            )
            .expect("missing enablement uses the disabled default")
        );
        assert!(
            parse_env_bool_value("AGENTIC_CODE_INTERPRETER_ENABLED", Ok("true".to_owned()), false,)
                .expect("true is accepted")
        );
        assert!(
            parse_env_bool_value(
                "AGENTIC_CODE_INTERPRETER_ENABLED",
                Ok("not-a-boolean".to_owned()),
                false,
            )
            .is_err()
        );

        let default_fuel = NonZeroU64::new(10).expect("nonzero test default");
        assert_eq!(
            parse_env_nonzero_u64_value("AGENTIC_CODE_INTERPRETER_MAX_FUEL", Ok("25".to_owned()), default_fuel,)
                .expect("positive fuel limit"),
            NonZeroU64::new(25).expect("nonzero test value")
        );
        assert!(
            parse_env_nonzero_u64_value("AGENTIC_CODE_INTERPRETER_MAX_FUEL", Ok("0".to_owned()), default_fuel,)
                .is_err()
        );
    }

    #[test]
    fn code_interpreter_operator_config_prefers_environment_over_file() {
        let file: FileConfig = toml::from_str(concat!(
            "[code_interpreter]\n",
            "enabled = false\n",
            "max_source_bytes = 313\n",
            "max_stdout_bytes = 64\n"
        ))
        .expect("valid code-interpreter file configuration");
        let mut environment = CodeInterpreterEnvironmentValues::not_present();
        environment.enabled = Ok("true".to_owned());
        environment.max_stdout_bytes = Ok("512".to_owned());
        let config = code_interpreter_config_from_operator_values(&file.code_interpreter, environment)
            .expect("valid operator configuration");

        assert!(config.enabled, "environment overrides the file enablement");
        assert_eq!(config.max_source_bytes.get(), 313, "file value is retained");
        assert_eq!(
            config.max_stdout_bytes.get(),
            512,
            "environment overrides the file output budget"
        );
    }

    #[test]
    fn postgres_timeout_parser_uses_defaults_and_allows_disabling_recycling() {
        assert_eq!(
            parse_env_duration_value(
                "POSTGRES_ACQUIRE_TIMEOUT_SECONDS",
                Err(std::env::VarError::NotPresent),
                DEFAULT_POSTGRES_ACQUIRE_TIMEOUT_SECONDS,
            )
            .expect("default acquire timeout"),
            Duration::from_secs(DEFAULT_POSTGRES_ACQUIRE_TIMEOUT_SECONDS)
        );
        assert_eq!(
            parse_env_duration_value(
                "POSTGRES_ACQUIRE_TIMEOUT_SECONDS",
                Ok("9".to_owned()),
                DEFAULT_POSTGRES_ACQUIRE_TIMEOUT_SECONDS,
            )
            .expect("explicit acquire timeout"),
            Duration::from_secs(9)
        );
        assert!(
            parse_env_duration_value(
                "POSTGRES_ACQUIRE_TIMEOUT_SECONDS",
                Ok("0".to_owned()),
                DEFAULT_POSTGRES_ACQUIRE_TIMEOUT_SECONDS,
            )
            .is_err()
        );
        assert_eq!(
            parse_env_optional_duration_value(
                "POSTGRES_IDLE_TIMEOUT_SECONDS",
                Ok("0".to_owned()),
                DEFAULT_POSTGRES_IDLE_TIMEOUT_SECONDS,
            )
            .expect("disabled idle timeout"),
            None
        );
        assert_eq!(
            parse_env_optional_duration_value(
                "POSTGRES_IDLE_TIMEOUT_SECONDS",
                Ok("45".to_owned()),
                DEFAULT_POSTGRES_IDLE_TIMEOUT_SECONDS,
            )
            .expect("explicit idle timeout"),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            parse_env_duration_value(
                "POSTGRES_LOCK_TIMEOUT_SECONDS",
                Err(std::env::VarError::NotPresent),
                DEFAULT_POSTGRES_LOCK_TIMEOUT_SECONDS,
            )
            .expect("default lock timeout"),
            Duration::from_secs(DEFAULT_POSTGRES_LOCK_TIMEOUT_SECONDS)
        );
        assert_eq!(
            parse_env_duration_value(
                "POSTGRES_MIGRATION_TIMEOUT_SECONDS",
                Err(std::env::VarError::NotPresent),
                DEFAULT_POSTGRES_MIGRATION_TIMEOUT_SECONDS,
            )
            .expect("default migration timeout"),
            Duration::from_secs(DEFAULT_POSTGRES_MIGRATION_TIMEOUT_SECONDS)
        );
        assert_eq!(
            parse_env_duration_value(
                "POSTGRES_STATEMENT_TIMEOUT_SECONDS",
                Err(std::env::VarError::NotPresent),
                DEFAULT_POSTGRES_STATEMENT_TIMEOUT_SECONDS,
            )
            .expect("default statement timeout"),
            Duration::from_secs(DEFAULT_POSTGRES_STATEMENT_TIMEOUT_SECONDS)
        );
        assert!(
            parse_env_u32_value(
                "POSTGRES_MAX_CONNECTIONS",
                Ok("0".to_owned()),
                DEFAULT_POSTGRES_MAX_CONNECTIONS,
            )
            .is_err()
        );
    }

    #[test]
    fn max_request_body_size_is_configurable_from_cli_env_and_file() {
        let cli = NonZeroUsize::new(4_096);
        let file = NonZeroUsize::new(2_048);
        let missing = || Err(std::env::VarError::NotPresent);

        assert_eq!(
            resolve_max_request_body_size_value(None, None, missing()).expect("default value"),
            DEFAULT_MAX_REQUEST_BODY_SIZE
        );
        assert_eq!(
            resolve_max_request_body_size_value(None, file, missing()).expect("file value"),
            file.expect("nonzero")
        );
        assert_eq!(
            resolve_max_request_body_size_value(None, file, Ok("8192".to_owned()))
                .expect("environment overrides the file")
                .get(),
            8_192
        );
        assert_eq!(
            resolve_max_request_body_size_value(cli, file, Ok("8192".to_owned()))
                .expect("CLI overrides the environment")
                .get(),
            4_096
        );
    }

    #[test]
    fn max_request_body_size_rejects_invalid_environment_overrides() {
        let cli = NonZeroUsize::new(4_096);

        assert!(resolve_max_request_body_size_value(None, None, Ok("0".to_owned())).is_err());
        assert!(resolve_max_request_body_size_value(None, None, Ok("-1".to_owned())).is_err());
        assert!(resolve_max_request_body_size_value(None, None, Ok("not-a-number".to_owned())).is_err());

        // An explicit CLI argument outranks the environment, so a stale or malformed
        // inherited value cannot block startup.
        assert_eq!(
            resolve_max_request_body_size_value(cli, None, Ok("0".to_owned()))
                .expect("CLI argument overrides a malformed environment value")
                .get(),
            4_096
        );
        assert_eq!(
            resolve_max_request_body_size_value(cli, None, Ok("not-a-number".to_owned()))
                .expect("CLI argument overrides an unparsable environment value")
                .get(),
            4_096
        );
    }

    #[test]
    fn max_request_body_size_argument_is_global() {
        let before = Cli::parse_from([
            "agentic-server",
            "--max-request-body-size-bytes",
            "4096",
            "serve",
            "model-a",
        ]);
        let after = Cli::parse_from([
            "agentic-server",
            "serve",
            "model-a",
            "--max-request-body-size-bytes",
            "4096",
        ]);

        assert_eq!(
            before.common.max_request_body_size_bytes.map(NonZeroUsize::get),
            Some(4_096)
        );
        assert_eq!(
            after.common.max_request_body_size_bytes.map(NonZeroUsize::get),
            Some(4_096)
        );
        assert!(
            Cli::try_parse_from([
                "agentic-server",
                "--llm-api-base",
                "http://localhost:8000",
                "--max-request-body-size-bytes",
                "0",
            ])
            .is_err()
        );
    }

    #[test]
    fn database_config_rejects_an_invalid_url() {
        let error = database_configs_from_env("not a database URL").expect_err("invalid URL must be rejected");
        assert!(error.to_string().contains("invalid DATABASE_URL"));
    }

    #[test]
    fn build_config_resolves_default_home_paths_and_recreation_flag() {
        let home = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from(["agentic-server", "--llm-api-base", "http://localhost:8000"]);
        let config = super::build_config(
            "http://localhost:8000".to_owned(),
            home.path(),
            &cli.common,
            &FileConfig::default(),
        )
        .expect("default config");
        assert!(config.sqlite.recreate_outdated_schema);
        assert_eq!(
            config.db_url.as_deref(),
            Some(
                agentic_core::config::default_database_url_in(home.path())
                    .unwrap()
                    .as_str()
            )
        );
        assert_eq!(
            config.tools.file_search.files_storage_dir.as_deref(),
            Some(home.path().join("files").as_path())
        );

        let explicit_file = FileConfig {
            database_url: Some("sqlite://?mode=memory".to_owned()),
            ..FileConfig::default()
        };
        let explicit = super::build_config(
            "http://localhost:8000".to_owned(),
            home.path(),
            &cli.common,
            &explicit_file,
        )
        .expect("explicit db config");
        assert!(!explicit.sqlite.recreate_outdated_schema);
        assert_eq!(explicit.db_url.as_deref(), Some("sqlite://?mode=memory"));
    }

    #[test]
    fn resolve_startup_config_validates_before_generating_config_file() {
        let home = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from([
            "agentic-server",
            "--llm-api-base",
            "http://localhost:8000",
            "--rate-limit-burst",
            "5",
        ]);
        let error =
            super::resolve_startup_config("http://localhost:8000".to_owned(), home.path(), &cli.common, None, None)
                .err()
                .expect("burst without rate limit must fail");
        assert!(error.to_string().contains("AGENTIC_RATE_LIMIT_BURST"), "{error}");
        assert!(
            !home.path().join(agentic_core::config::CONFIG_FILE_NAME).exists(),
            "invalid startup configuration must not write config.toml"
        );
    }

    #[test]
    fn resolve_messages_result_key_validates_values() {
        assert!(
            super::resolve_messages_result_key(Err(std::env::VarError::NotPresent))
                .unwrap()
                .is_none()
        );
        assert!(
            super::resolve_messages_result_key(Ok("   ".to_owned()))
                .unwrap()
                .is_none()
        );
        assert!(super::resolve_messages_result_key(Ok("short".to_owned())).is_err());
        assert!(
            super::resolve_messages_result_key(Ok("0123456789abcdef0123456789abcdef".to_owned()))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn resolve_optional_env_override_clears_file_when_present_but_empty() {
        assert_eq!(
            super::resolve_optional_env_override(None, Some("WebSearch=web_search")),
            Some("WebSearch=web_search".to_owned())
        );
        assert_eq!(
            super::resolve_optional_env_override(Some(String::new()), Some("WebSearch=web_search")),
            None
        );
        assert_eq!(
            super::resolve_optional_env_override(Some("   ".to_owned()), Some("web_search_20250305")),
            None
        );
        assert_eq!(
            super::resolve_optional_env_override(Some("web_search_20260209".to_owned()), Some("web_search_20250305")),
            Some("web_search_20260209".to_owned())
        );
    }

    #[cfg(feature = "openapi")]
    #[test]
    fn openapi_docs_env_treats_empty_as_disabled() {
        assert!(!super::parse_openapi_docs_env(Err(std::env::VarError::NotPresent)).unwrap());
        assert!(!super::parse_openapi_docs_env(Ok(String::new())).unwrap());
        assert!(!super::parse_openapi_docs_env(Ok("   ".to_owned())).unwrap());
        assert!(!super::parse_openapi_docs_env(Ok("0".to_owned())).unwrap());
        assert!(super::parse_openapi_docs_env(Ok("true".to_owned())).unwrap());
        assert!(super::parse_openapi_docs_env(Ok("1".to_owned())).unwrap());
        assert!(super::parse_openapi_docs_env(Ok("maybe".to_owned())).is_err());
    }
}
