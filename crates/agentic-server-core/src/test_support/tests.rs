use std::process::Command;

use super::TestContext;
use crate::executor::request::DEFAULT_STREAMING_TIMEOUT;

const CHILD_ENV: &str = "AGENTIC_TEST_CONTEXT_CHILD";

/// Runs in a child process with malformed or non-default execution settings exported, so this process's
/// environment is never changed.
#[test]
fn build_reads_no_execution_settings_from_the_environment() {
    if std::env::var_os(CHILD_ENV).is_some() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let context = runtime.block_on(TestContext::new("http://upstream.invalid").build());
        assert!(!context.messages_gateway_tools.is_gateway_owned("WebSearch"));
        assert!(context.messages_upstream_server_tools.is_empty());
        assert_eq!(context.streaming_timeout, DEFAULT_STREAMING_TIMEOUT);
        return;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("test_support::tests::build_reads_no_execution_settings_from_the_environment")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .env("AGENTIC_MESSAGES_RESULT_KEY", "short")
        .env("AGENTIC_MULTI_AGENT_TRANSCRIPT_KEY", "invalid-base64")
        .env("AGENTIC_MCP_ALLOWED_HOSTS", "mcp.invalid")
        .env("AGENTIC_API_SCHEMA_READY", "1")
        .env("MESSAGES_UPSTREAM_SERVER_TOOLS", "not_a_native_tool")
        .env("MESSAGES_GATEWAY_TOOL_ALIASES", "WebSearch=web_search")
        .env("STREAMING_CHUNK_TIMEOUT_S", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "child test failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed"), "child ran no test: {stdout}");
}
