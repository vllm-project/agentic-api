//! `agentic-llm-d` — the coordinator calls `hydrate`, runs inference against its
//! own model fleet, then calls `persist`. This binary does neither.

use agentic_core::types::model_capabilities::ModelCapabilities;
use clap::Parser;
use tokio_util::sync::CancellationToken;

use agentic_core::config::{
    Config, PostgresConfig, ResponsesConfig, SCHEMA_READY_ENV, SqliteConfig, ToolRuntimeConfig,
    default_database_url_in, ensure_agentic_api_home, parse_schema_ready_value,
};
use agentic_core::types::file_search::FileSearchConfig;
use agentic_llm_d::runner;

#[derive(Parser)]
#[command(name = "agentic-llm-d", about = "agentic-api backend mode for the llm-d coordinator")]
struct Cli {
    /// Matches `agentic-server`'s default. Keep the listener cluster-internal.
    #[arg(long, env = "AGENTIC_LLM_D_HOST", default_value = "0.0.0.0")]
    host: String,
    #[arg(long, env = "AGENTIC_LLM_D_PORT", default_value_t = 8081)]
    port: u16,
    /// Defaults to the local database under the agentic-api home.
    #[arg(long, env = "DATABASE_URL")]
    db_url: Option<String>,

    /// Treat the database schema as supervisor-managed, skipping migrations.
    #[arg(
        long,
        env = SCHEMA_READY_ENV,
        default_value_t = false,
        default_missing_value = "true",
        num_args = 0..=1,
        value_parser = parse_schema_ready_arg,
    )]
    schema_ready: bool,

    /// Seals the context passed between hydrate and persist. Without it a caller
    /// could forge one and write turns under any id. 32+ characters of
    /// independently generated randomness, distinct from the API token.
    #[arg(long, env = "AGENTIC_LLM_D_SIGNING_KEY", hide_env_values = true)]
    signing_key: String,

    /// Shared secret every split-route caller must present; these endpoints read
    /// and write conversation history. Same requirement as the signing key.
    #[arg(long, env = "AGENTIC_LLM_D_API_TOKEN", hide_env_values = true)]
    api_token: String,
}

#[tokio::main]
async fn main() -> Result<(), runner::Error> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    let (db_url, sqlite, files_storage_dir) = if let Some(url) = cli.db_url {
        (Some(url), SqliteConfig::default(), None)
    } else {
        let home = ensure_agentic_api_home()?;
        let sqlite = SqliteConfig {
            recreate_outdated_schema: true,
            ..SqliteConfig::default()
        };
        (Some(default_database_url_in(&home)?), sqlite, Some(home.join("files")))
    };

    // Every model-facing field is inert here; llm-d owns the fleet.
    let config = Config {
        llm_api_base: String::new(),
        openai_api_key: None,
        llm_ready_timeout_s: 0.0,
        llm_ready_interval_s: 0.0,
        skip_llm_ready_check: true,
        db_url,
        schema_ready: cli.schema_ready,
        postgres: PostgresConfig::default(),
        sqlite,
        max_request_body_size: agentic_core::executor::DEFAULT_MAX_REQUEST_BODY_SIZE_BYTES,
        tools: ToolRuntimeConfig {
            file_search: FileSearchConfig {
                files_storage_dir,
                ..FileSearchConfig::default()
            },
            ..ToolRuntimeConfig::default()
        },
        responses: ResponsesConfig::default(),
        model_capabilities: ModelCapabilities::default(),
    };

    let shutdown = CancellationToken::new();
    let on_signal = shutdown.clone();
    tokio::spawn(async move {
        if shutdown_signal().await.is_ok() {
            on_signal.cancel();
        }
    });

    runner::serve(
        &config,
        cli.signing_key.into_bytes(),
        cli.api_token,
        &cli.host,
        cli.port,
        shutdown,
    )
    .await
}

/// SIGTERM's default action would bypass graceful shutdown and cut off in-flight
/// requests.
#[cfg(unix)]
async fn shutdown_signal() -> Result<(), std::io::Error> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> Result<(), std::io::Error> {
    tokio::signal::ctrl_c().await
}

fn parse_schema_ready_arg(raw: &str) -> Result<bool, String> {
    parse_schema_ready_value(raw).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(extra: &[&str]) -> Result<Cli, clap::Error> {
        let mut args = vec![
            "agentic-llm-d",
            "--signing-key",
            "0123456789abcdef0123456789abcdef",
            "--api-token",
            "fedcba9876543210fedcba9876543210",
        ];
        args.extend_from_slice(extra);
        Cli::try_parse_from(args)
    }

    #[test]
    fn schema_ready_accepts_flag_and_legacy_env_tokens() {
        assert!(!parse_args(&[]).unwrap().schema_ready);
        assert!(parse_args(&["--schema-ready"]).unwrap().schema_ready);
        let with_following_flag = parse_args(&["--schema-ready", "--port", "9000"]).unwrap();
        assert!(with_following_flag.schema_ready);
        assert_eq!(with_following_flag.port, 9000);
        for token in ["1", "true", "t", "yes", "y", "on"] {
            assert!(
                parse_args(&[&format!("--schema-ready={token}")]).unwrap().schema_ready,
                "expected true for {token}"
            );
        }
        for token in ["", "0", "false", "f", "no", "n", "off"] {
            assert!(
                !parse_args(&[&format!("--schema-ready={token}")]).unwrap().schema_ready,
                "expected false for {token}"
            );
        }
        assert!(parse_args(&["--schema-ready=maybe"]).is_err());
    }
}
