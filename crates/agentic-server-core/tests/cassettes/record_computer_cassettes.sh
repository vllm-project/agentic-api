#!/usr/bin/env bash
#
# Records computer-use conversations against OpenAI (the reference) and the
# gateway from the same scripted scenarios (computer/scenarios.py). No browser
# runs: the client's screenshots are fixed renders of computer/inputs/catalog.html
# chosen from the model's actual actions, so every request and response is live.
#
# Legs (one cassette each; HTTP legs are `--mode items`):
#   loop         stored task to a final answer: screenshot-first call, batched
#                actions, computer_call_output each round, previous_response_id;
#                then input_items with and without
#                include[]=computer_call_output.output.image_url and a retrieval.
#                JSON and SSE.
#   tool-choice  tool_choice {"type":"computer"}. JSON and SSE.
#   allowed-tools
#                tool_choice allowed_tools (mode required) with a computer
#                entry. JSON and SSE. The vLLM upstream does not honour an
#                allowed_tools selector even when it names the lowered
#                function, so record the gateway with
#                COMPUTER_SKIP_LEGS="allowed-tools item-reference".
#   replay       store:false replay of a forced call and its output. JSON.
#   item-reference
#                a stored forced call sent back by item_reference with its
#                output. JSON. The gateway does not accept item_reference input
#                for any item type (OpenAI-only evidence, like allowed-tools).
#   file-id      a screenshot uploaded to the Files API and returned by file_id,
#                then the turn's input_items. JSON.
#   errors       unknown call_id, non-screenshot output, empty screenshot, output
#                without a declared tool, replayed unknown action / legacy
#                `action` / empty `actions`, and computer_use_preview. JSON.
#   websocket    the loop over the WebSocket transport, driven by the shared
#                client-tool continuation path with the computer(actions=...)
#                callback.
#
# Usage, from this directory, with OPENAI_API_KEY loaded:
#   bash record_computer_cassettes.sh                      # OpenAI reference
#   COMPUTER_RECORD_SET=gateway GATEWAY_URL=http://127.0.0.1:9010 \
#     GATEWAY_MODEL=Qwen/Qwen3.6-35B-A3B-FP8 MAX_OUTPUT_TOKENS=16384 \
#     bash record_computer_cassettes.sh
# Switches: COMPUTER_RECORD_SET=openai|gateway|all, COMPUTER_LEGS (subset of the
# legs above), COMPUTER_SKIP_LEGS (legs a provider cannot run), COMPUTER_OUTPUT_DIR
# (where cassettes are written; inputs are always read from computer/), PYTHON.

set -euo pipefail

readonly SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
readonly INPUT_DIR="${SCRIPTS_DIR}/computer"
readonly BASE_DIR="${COMPUTER_OUTPUT_DIR:-${INPUT_DIR}}"
readonly PYTHON="${PYTHON:-python}"
readonly GATEWAY_URL="${GATEWAY_URL:-http://localhost:9000}"
readonly GATEWAY_MODEL="${GATEWAY_MODEL:-Qwen/Qwen3.6-35B-A3B-FP8}"
readonly OPENAI_MODEL="${OPENAI_MODEL:-gpt-6.2-sol}"
readonly MAX_OUTPUT_TOKENS="${MAX_OUTPUT_TOKENS:-4096}"
readonly RECORD_SET="${COMPUTER_RECORD_SET:-openai}"
readonly LEGS="${COMPUTER_LEGS:-loop tool-choice allowed-tools replay item-reference file-id errors websocket}"
readonly SKIP_LEGS="${COMPUTER_SKIP_LEGS:-}"
readonly AUTO_CONTINUATIONS=12

#######################################
# Prints a model name as a file-name slug.
#######################################
slug() {
  printf '%s\n' "$1" | tr '/: ' '---'
}

#######################################
# Whether a leg is selected and not skipped.
#######################################
wanted() {
  local leg="$1"
  [[ " ${LEGS} " == *" ${leg} "* && " ${SKIP_LEGS} " != *" ${leg} "* ]]
}

#######################################
# Records one scripted HTTP leg.
# Arguments:
#   endpoint flag (--openai|--gateway), endpoint, model, provider label,
#   leg, stream flag (--stream|--no-stream)
#######################################
record_items_leg() {
  local endpoint_flag="$1" endpoint="$2" model="$3" provider="$4" leg="$5" stream_flag="$6"
  local mode="nonstreaming" model_slug output
  [[ "${stream_flag}" == "--stream" ]] && mode="streaming"
  model_slug="$(slug "${model}")"
  output="${BASE_DIR}/computer-${provider}-${leg}-${model_slug}-${mode}.yaml"
  echo "Recording ${leg} (${mode}) against ${endpoint} with ${model}"
  "${PYTHON}" "${SCRIPTS_DIR}/record_cassette.py" \
    --mode items \
    --items-scenario "computer-${leg}" \
    --turns 1 \
    "${stream_flag}" \
    --model "${model}" \
    "${endpoint_flag}" "${endpoint}" \
    --max-output-tokens "${MAX_OUTPUT_TOKENS}" \
    --output "${output}"
}

#######################################
# Records the loop over WebSocket through the shared continuation path.
# Arguments:
#   endpoint flag, endpoint, model, provider label
#######################################
record_websocket_leg() {
  local endpoint_flag="$1" endpoint="$2" model="$3" provider="$4"
  local model_slug output
  model_slug="$(slug "${model}")"
  output="${BASE_DIR}/computer-${provider}-loop-${model_slug}-websocket.yaml"
  echo "Recording loop (websocket) against ${endpoint} with ${model}"
  "${PYTHON}" "${INPUT_DIR}/scenarios.py" \
    | "${PYTHON}" "${SCRIPTS_DIR}/record_cassette.py" \
        --mode responses \
        --transport websocket \
        --turns 1 \
        --auto-tool-continuations "${AUTO_CONTINUATIONS}" \
        --model "${model}" \
        "${endpoint_flag}" "${endpoint}" \
        --tools "${INPUT_DIR}/tools.json" \
        --tool-outputs "${INPUT_DIR}/scenarios.py" \
        --max-output-tokens "${MAX_OUTPUT_TOKENS}" \
        --output "${output}"
}

#######################################
# Records every selected leg for one provider.
# Arguments:
#   endpoint flag, endpoint, model, provider label
#######################################
record_provider() {
  local endpoint_flag="$1" endpoint="$2" model="$3" provider="$4" leg
  for leg in loop tool-choice allowed-tools; do
    if wanted "${leg}"; then
      record_items_leg "${endpoint_flag}" "${endpoint}" "${model}" "${provider}" "${leg}" --no-stream
      record_items_leg "${endpoint_flag}" "${endpoint}" "${model}" "${provider}" "${leg}" --stream
    fi
  done
  for leg in replay item-reference file-id errors; do
    if wanted "${leg}"; then
      record_items_leg "${endpoint_flag}" "${endpoint}" "${model}" "${provider}" "${leg}" --no-stream
    fi
  done
  if wanted websocket; then
    record_websocket_leg "${endpoint_flag}" "${endpoint}" "${model}" "${provider}"
  fi
}

main() {
  case "${RECORD_SET}" in
    openai | gateway | all) ;;
    *)
      echo "ERROR: COMPUTER_RECORD_SET must be openai, gateway, or all" >&2
      exit 1
      ;;
  esac
  mkdir --parents "${BASE_DIR}"
  if [[ "${RECORD_SET}" == "openai" || "${RECORD_SET}" == "all" ]]; then
    if [[ -z "${OPENAI_API_KEY:-}" ]]; then
      echo "ERROR: OPENAI_API_KEY must be set for COMPUTER_RECORD_SET=${RECORD_SET}" >&2
      exit 1
    fi
    record_provider --openai https://api.openai.com "${OPENAI_MODEL}" openai-reference
  fi
  if [[ "${RECORD_SET}" == "gateway" || "${RECORD_SET}" == "all" ]]; then
    record_provider --gateway "${GATEWAY_URL}" "${GATEWAY_MODEL}" gateway
  fi
  echo "Computer cassettes recorded in ${BASE_DIR}"
}

main "$@"
