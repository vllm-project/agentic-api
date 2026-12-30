#!/usr/bin/env bash
# Records what max_output_tokens bounds when a hosted tool call splits a response into inference rounds.
#
# OpenAI documents it as "an upper bound for the number of tokens that can be generated for a response". The model
# writes a list, calls an MCP tool once and writes the list again, so each round alone stays under the limit and both
# together pass it. Two legs, one cassette each, JSON only:
#
#   control  limit 4096: both lists arrive. Its usage gives the length of the whole answer (379 tokens in the recording).
#   limited  limit MAX_OUTPUT_TOKENS_LIMIT: above one list, below two.
#
# Usage from the repository root:
#
#   OPENAI_API_KEY=... bash crates/agentic-server-core/tests/cassettes/record_max_output_tokens_cassettes.sh
#   MAX_OUTPUT_TOKENS_RECORD_SET=gateway GATEWAY_URL=http://localhost:9000 GATEWAY_MODEL=Qwen/Qwen3.6-35B-A3B \
#     bash crates/agentic-server-core/tests/cassettes/record_max_output_tokens_cassettes.sh
#
# The gateway needs AGENTIC_MCP_ALLOWED_HOSTS=learn.microsoft.com.
set -euo pipefail

SCRIPTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BASE_DIR="${MAX_OUTPUT_TOKENS_DIR:-$SCRIPTS_DIR/max_output_tokens}"
RECORDER="${RECORDER_PYTHON:-python}"
RECORD_SET="${MAX_OUTPUT_TOKENS_RECORD_SET:-openai}"
LEGS="${MAX_OUTPUT_TOKENS_LEGS:-control limited}"
LIMIT="${MAX_OUTPUT_TOKENS_LIMIT:-303}"
PROXY_PORT="${PROXY_PORT:-7070}"
PROMPT='Do exactly this, in this order. (1) Write the numbers from 1 to 80, one per line. (2) Call microsoft_docs_search once, with the query "Azure Functions". (3) Write the numbers from 1 to 80 again, one per line. Write nothing else.'

case "$RECORD_SET" in
  openai) flag=--openai endpoint="${OPENAI_BASE_URL:-https://api.openai.com}" model="${OPENAI_MODEL:-gpt-5.6-sol}" label=openai-reference ;;
  gateway) flag=--gateway endpoint="${GATEWAY_URL:-http://localhost:9000}" model="${GATEWAY_MODEL:-Qwen/Qwen3.6-35B-A3B}" label=gateway ;;
  *) echo "ERROR: MAX_OUTPUT_TOKENS_RECORD_SET must be openai or gateway" >&2; exit 1 ;;
esac

mkdir -p "$BASE_DIR"
for leg in $LEGS; do
  limit=4096
  [[ "$leg" == limited ]] && limit="$LIMIT"
  output="$BASE_DIR/max-output-tokens-$leg-$label-$(printf '%s' "$model" | tr '/: ' '---')-nonstreaming.yaml"
  printf '%s\n' "$PROMPT" | "$RECORDER" "$SCRIPTS_DIR/record_cassette.py" \
    --mode responses --turns 1 --no-stream --model "$model" "$flag" "$endpoint" \
    --tools "$SCRIPTS_DIR/max_output_tokens/tools-mcp.json" --tool-choice auto \
    --max-output-tokens "$limit" --request-overrides '{"reasoning": {"effort": "low"}}' \
    --proxy-port "$PROXY_PORT" --output "$output"
  echo "recorded $leg (limit $limit) -> $output"
done
