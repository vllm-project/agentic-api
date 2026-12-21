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
# The `function-selectors` items scenario then records, in its own cassette, the `function`
# selectors resolved against the declared tools: a single selector and an `allowed_tools` entry
# with no `tools`, and with a function and a namespace declared, namespace members under another
# namespace, undeclared, declared, and named without their namespace, and an undeclared function.
#
# The `mcp-tool-choice` items scenario records, in its own cassette, `mcp` selectors against the
# Microsoft Learn MCP server: a single selector with and without a tool name, an undeclared server,
# an unknown and a filtered-out tool name, and `allowed_tools` entries in `required` mode, in `auto`
# mode naming an unknown tool, and naming an undeclared server.
#
# ALLOWED_TOOLS_RECORD_SET=openai (default) records the OpenAI reference; =gateway records the
# gateway at GATEWAY_URL (it must allow learn.microsoft.com for MCP); =all records both.
# SELECTOR_SCENARIOS lists the scenarios to record (default: all three).
#
# Usage from the repository root (OPENAI_API_KEY in the environment):
#   bash crates/agentic-server-core/tests/cassettes/record_allowed_tools_cassettes.sh

set -euo pipefail

SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly SCRIPTS_DIR
readonly BASE_DIR="${SCRIPTS_DIR}/tool_choice"
# Each scenario recorded, with its turn count.
readonly -A SCENARIO_TURNS=([allowed-tools-selectors]=18 [function-selectors]=7 [mcp-tool-choice]=8)

record_selectors() {
  local scenario="$1"
  local endpoint_flag="$2"
  local endpoint="$3"
  local model="$4"
  local output="$5"

  echo "Recording ${scenario} against ${endpoint} with ${model}"
  python "${SCRIPTS_DIR}/record_cassette.py" \
    --mode items \
    --items-scenario "${scenario}" \
    --turns "${SCENARIO_TURNS[${scenario}]}" \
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
  local -a scenarios
  read -r -a scenarios <<< "${SELECTOR_SCENARIOS:-allowed-tools-selectors function-selectors mcp-tool-choice}"

  mkdir -p "${BASE_DIR}"
  if [[ "${record_set}" == "openai" || "${record_set}" == "all" ]]; then
    if [[ -z "${OPENAI_API_KEY:-}" ]]; then
      echo "ERROR: OPENAI_API_KEY must be set for ALLOWED_TOOLS_RECORD_SET=${record_set}" >&2
      exit 1
    fi
    for scenario in "${scenarios[@]}"; do
      record_selectors "${scenario}" --openai https://api.openai.com "${openai_model}" \
        "${BASE_DIR}/${scenario}-openai-reference-${openai_model//[\/: ]/-}-nonstreaming.yaml"
    done
  fi
  if [[ "${record_set}" == "gateway" || "${record_set}" == "all" ]]; then
    for scenario in "${scenarios[@]}"; do
      record_selectors "${scenario}" --gateway "${gateway_url}" "${gateway_model}" \
        "${BASE_DIR}/${scenario}-gateway-${gateway_model//[\/: ]/-}-nonstreaming.yaml"
    done
  fi
}

main "$@"
