#!/usr/bin/env bash
# Records which `tool_choice.allowed_tools` entry shapes a provider accepts.
#
# The `allowed-tools-selectors` items scenario of record_cassette.py sends one non-streaming,
# unstored turn per entry shape. Every turn declares a function, a custom tool, a namespace, tool
# search with a deferred function, web search, image generation and the public Microsoft Learn MCP
# server, and selects one entry with `mode: auto`:
#   function (with a declared name, without a name, with an undeclared name), custom, namespace,
#   tool_search, shell and code_interpreter (each without and with `name`), web_search (without and
#   with `name`), web_search_preview, image_generation, mcp (server_label only, and with a tool
#   name), file_search (not declared), and an unknown type.
# A local shell and code interpreter cannot be declared together, so a shell or code_interpreter
# turn adds that one tool to the shared declarations.
# The prompt asks for no tool call, so an accepted shape completes with a short message and a
# rejected one keeps the provider's error. Every turn is kept as evidence.
#
# ALLOWED_TOOLS_RECORD_SET=openai (default) records the OpenAI reference; =gateway records the
# gateway at GATEWAY_URL (it must allow learn.microsoft.com for MCP); =all records both.
#
# Usage from the repository root (OPENAI_API_KEY in the environment):
#   bash crates/agentic-server-core/tests/cassettes/record_allowed_tools_cassettes.sh

set -euo pipefail

SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPTS_DIR
readonly BASE_DIR="${SCRIPTS_DIR}/tool_choice"
readonly TURNS=18

record_selectors() {
  local endpoint_flag="$1"
  local endpoint="$2"
  local model="$3"
  local output="$4"

  echo "Recording allowed_tools selectors against ${endpoint} with ${model}"
  python "${SCRIPTS_DIR}/record_cassette.py" \
    --mode items \
    --items-scenario allowed-tools-selectors \
    --turns "${TURNS}" \
    --no-stream \
    --model "${model}" \
    "${endpoint_flag}" "${endpoint}" \
    --output "${output}"
  echo "Recorded ${output}"
}

main() {
  local record_set="${ALLOWED_TOOLS_RECORD_SET:-openai}"
  local openai_model="${OPENAI_MODEL:-gpt-5.6}"
  local gateway_url="${GATEWAY_URL:-http://localhost:9000}"
  local gateway_model="${MODEL:-Qwen/Qwen3.6-35B-A3B-FP8}"

  mkdir -p "${BASE_DIR}"
  if [[ "${record_set}" == "openai" || "${record_set}" == "all" ]]; then
    if [[ -z "${OPENAI_API_KEY:-}" ]]; then
      echo "ERROR: OPENAI_API_KEY must be set for ALLOWED_TOOLS_RECORD_SET=${record_set}" >&2
      exit 1
    fi
    record_selectors --openai https://api.openai.com "${openai_model}" \
      "${BASE_DIR}/allowed-tools-selectors-openai-reference-${openai_model//[\/: ]/-}-nonstreaming.yaml"
  fi
  if [[ "${record_set}" == "gateway" || "${record_set}" == "all" ]]; then
    record_selectors --gateway "${gateway_url}" "${gateway_model}" \
      "${BASE_DIR}/allowed-tools-selectors-gateway-${gateway_model//[\/: ]/-}-nonstreaming.yaml"
  fi
}

main "$@"
