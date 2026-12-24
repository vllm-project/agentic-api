//! Turn-level `usage` accounting for the Messages gateway tool loops.
//!
//! Each gateway round is one upstream `/v1/messages` inference with its own
//! `usage`, but the client sees one logical message. Reporting only the final
//! round would drop the tokens spent by every hidden tool round, so both loops
//! fold each round's counters into these totals and write them into the
//! terminal `usage` object: the returned message's `usage` (JSON) or the final
//! `message_delta.usage` (SSE), which Anthropic defines as cumulative.
//!
//! A round's counters are the last values it reported. For SSE that is
//! `message_start.usage` overlaid by each `message_delta.usage`, so a repeated
//! cumulative delta never double-counts and an upstream whose deltas carry only
//! `output_tokens` still contributes its `input_tokens`. Only the documented
//! integer counters are summed. A counter absent from every round stays absent —
//! a missing value is never reported as zero — and every other `usage` field
//! passes through from the final round untouched. A single-round turn is
//! returned exactly as the upstream sent it, while a final round that omits
//! `usage` after hidden rounds still reports those rounds' counters.
//!
//! `usage.server_tool_use` counts the server tool uses of the turn: those the
//! upstream reported in any round plus the native server tool calls the gateway
//! ran for the client.

use serde_json::{Map, Value};

use super::telemetry::{Api, metrics::ExecutorMetrics};

/// Numeric fields overlaid from upstream snapshots. The original envelope owns all extension fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MessagesUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    web_search_requests: Option<u64>,
    web_fetch_requests: Option<u64>,
}

type Fields<'a, const N: usize> = [(&'static str, &'a mut Option<u64>); N];

impl MessagesUsage {
    fn tokens(&mut self) -> Fields<'_, 4> {
        [
            ("input_tokens", &mut self.input_tokens),
            ("output_tokens", &mut self.output_tokens),
            ("cache_creation_input_tokens", &mut self.cache_creation_input_tokens),
            ("cache_read_input_tokens", &mut self.cache_read_input_tokens),
        ]
    }

    fn server_tools(&mut self) -> Fields<'_, 2> {
        [
            ("web_search_requests", &mut self.web_search_requests),
            ("web_fetch_requests", &mut self.web_fetch_requests),
        ]
    }

    fn observe(&mut self, usage: Option<&Value>) {
        let Some(usage) = usage.and_then(Value::as_object) else {
            return;
        };
        overlay(self.tokens(), usage);
        if let Some(server) = usage.get("server_tool_use").and_then(Value::as_object) {
            overlay(self.server_tools(), server);
        }
    }

    fn add(&mut self, mut other: Self) {
        add(self.tokens(), other.tokens());
        add(self.server_tools(), other.server_tools());
    }

    /// Write only observed counters without disturbing the upstream field order or extensions.
    fn write(mut self, carrier: &mut Value) {
        if self == Self::default() {
            return;
        }
        let Some(fields) = carrier.as_object_mut() else { return };
        let usage = fields.entry("usage").or_insert(Value::Null);
        if usage.is_null() {
            *usage = Value::Object(Map::new());
        }
        let Some(usage) = usage.as_object_mut() else { return };
        insert(self.tokens(), usage);
        if self.web_search_requests.is_some() || self.web_fetch_requests.is_some() {
            let server = usage.entry("server_tool_use").or_insert(Value::Null);
            if !server.is_object() {
                *server = Value::Object(Map::new());
            }
            if let Some(server) = server.as_object_mut() {
                insert(self.server_tools(), server);
            }
        }
    }
}

fn overlay<const N: usize>(fields: Fields<'_, N>, object: &Map<String, Value>) {
    for (name, current) in fields {
        if let Some(value) = object.get(name).and_then(Value::as_u64) {
            *current = Some(value);
        }
    }
}

fn add<const N: usize>(totals: Fields<'_, N>, round: Fields<'_, N>) {
    for ((_, total), (_, value)) in totals.into_iter().zip(round) {
        if let Some(value) = *value {
            *total = Some(total.unwrap_or(0).saturating_add(value));
        }
    }
}

fn insert<const N: usize>(fields: Fields<'_, N>, object: &mut Map<String, Value>) {
    for (name, value) in fields {
        if let Some(value) = *value {
            object.insert(name.to_owned(), Value::from(value));
        }
    }
}

/// Fallback responses are delivered but cannot seed another thread turn.
pub(super) fn has_fallback(usage: Option<&Value>) -> bool {
    usage
        .and_then(|usage| usage["iterations"].as_array())
        .is_some_and(|iterations| {
            iterations
                .iter()
                .any(|iteration| iteration["type"] == "fallback_message")
        })
}

/// Server tool uses the gateway performed for the client, reported in
/// `usage.server_tool_use`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ServerToolUses {
    pub(super) web_search_requests: u64,
    pub(super) web_fetch_requests: u64,
}

/// Saturating per-counter totals across the rounds committed so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MessagesUsageTotals {
    /// Totals of every committed round.
    committed: MessagesUsage,
    /// Rounds committed so far.
    rounds: usize,
    /// The counters the current round reported most recently.
    round: MessagesUsage,
    /// Native server tool calls the gateway ran for the client.
    gateway: ServerToolUses,
}

impl MessagesUsageTotals {
    /// Overlay one `usage` object onto the current round. Anything that is not a
    /// JSON object, and any counter that is not a non-negative integer, is
    /// ignored rather than guessed at.
    pub(super) fn observe(&mut self, usage: Option<&Value>) {
        self.round.observe(usage);
    }

    /// Count the server tool uses of native calls the gateway ran.
    pub(super) fn add_server_tool_uses(&mut self, uses: ServerToolUses) {
        self.gateway.web_search_requests = self
            .gateway
            .web_search_requests
            .saturating_add(uses.web_search_requests);
        self.gateway.web_fetch_requests = self.gateway.web_fetch_requests.saturating_add(uses.web_fetch_requests);
    }

    /// The current round's prompt and completion token counts, for metrics.
    /// The prompt count includes cache reads and writes, which Anthropic
    /// reports apart from `input_tokens`; a count no counter reported is `None`.
    pub(super) fn record_metrics(&self, metrics: &ExecutorMetrics) {
        let prompt = [
            self.round.input_tokens,
            self.round.cache_creation_input_tokens,
            self.round.cache_read_input_tokens,
        ]
        .into_iter()
        .flatten()
        .reduce(u64::saturating_add);
        metrics.record_token_usage(Api::Messages, prompt, self.round.output_tokens);
    }

    /// Add the current round to the totals and start the next one.
    pub(super) fn commit(&mut self) {
        self.committed.add(std::mem::take(&mut self.round));
        self.rounds += 1;
    }

    /// Record one completed round from its final `usage` object.
    pub(super) fn record(&mut self, usage: Option<&Value>) {
        self.observe(usage);
        self.commit();
    }

    /// Fold the final round in and, when earlier rounds were hidden, rewrite the
    /// carrier's `usage` as the turn total. The carrier is the returned message
    /// (JSON) or the terminal `message_delta` event (SSE). A single round passes
    /// through untouched. A final round whose `usage` is missing or `null` gets
    /// one built from the hidden rounds' counters, so a turn's cost is never
    /// dropped; any other unrecognised `usage` shape is left as it is.
    pub(super) fn finish(&mut self, carrier: &mut Value) {
        self.record(carrier.get("usage"));
        if self.rounds >= 2 {
            self.combined_totals().write(carrier);
        }
    }

    /// Report the usage observed so far on an error path, without fabricating a
    /// terminal round. The failing round's own `usage` (if any) is overlaid onto
    /// the current round, but nothing is committed: the counters written to the
    /// carrier are the saturating totals of the committed rounds plus that
    /// current round. The error envelope itself marks the turn as incomplete, so
    /// no extra wire field is needed to signal that these totals are partial.
    /// A counter absent everywhere stays absent; nothing is invented.
    pub(super) fn finish_partial(&mut self, carrier: &mut Value) {
        self.observe(carrier.get("usage"));
        self.combined_totals().write(carrier);
    }

    fn combined_totals(&self) -> MessagesUsage {
        let mut totals = self.committed;
        totals.add(self.round);
        totals.add(MessagesUsage {
            web_search_requests: (self.gateway.web_search_requests > 0).then_some(self.gateway.web_search_requests),
            web_fetch_requests: (self.gateway.web_fetch_requests > 0).then_some(self.gateway.web_fetch_requests),
            ..MessagesUsage::default()
        });
        totals
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn recorded(rounds: &[Value]) -> MessagesUsageTotals {
        let mut totals = MessagesUsageTotals::default();
        for usage in rounds {
            totals.record(Some(usage));
        }
        totals
    }

    #[test]
    fn sums_each_counter_reported_by_any_round() {
        let mut message = json!({"usage": {
            "input_tokens": 20, "output_tokens": 6, "service_tier": "standard", "cache_creation_input_tokens": 7
        }});
        recorded(&[json!({"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 128})])
            .finish(&mut message);
        let usage = &message["usage"];
        assert_eq!(
            *usage,
            json!({
                "input_tokens": 30, "output_tokens": 10, "service_tier": "standard",
                "cache_creation_input_tokens": 7, "cache_read_input_tokens": 128
            })
        );
        assert_eq!(
            usage.as_object().unwrap().keys().collect::<Vec<_>>(),
            [
                "input_tokens",
                "output_tokens",
                "service_tier",
                "cache_creation_input_tokens",
                "cache_read_input_tokens"
            ],
            "the final round's field order is kept; new counters follow"
        );
    }

    #[test]
    fn a_single_round_is_unchanged() {
        let original = json!({"usage": {"output_tokens": 15, "server_tool_use": {"web_search_requests": 1}}});
        let mut message = original.clone();
        let mut totals = MessagesUsageTotals::default();
        totals.observe(Some(&json!({"input_tokens": 25, "output_tokens": 1})));
        totals.finish(&mut message);
        assert_eq!(message, original);
        let mut bare = json!({"type": "message"});
        MessagesUsageTotals::default().finish(&mut bare);
        assert_eq!(
            bare,
            json!({"type": "message"}),
            "no usage is invented for a single round"
        );
    }

    #[test]
    fn a_missing_or_null_final_usage_is_built_from_the_hidden_rounds() {
        for final_round in [json!({"type": "message"}), json!({"type": "message", "usage": null})] {
            let mut message = final_round;
            recorded(&[json!({"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 128})])
                .finish(&mut message);
            assert_eq!(
                message,
                json!({"type": "message", "usage": {
                    "input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 128
                }})
            );
        }
        let mut message = json!({"type": "message"});
        recorded(&[json!({})]).finish(&mut message);
        assert_eq!(
            message,
            json!({"type": "message"}),
            "no counters anywhere: nothing to report"
        );
    }

    #[test]
    fn message_start_supplies_counters_the_deltas_omit() {
        let mut totals = MessagesUsageTotals::default();
        totals.observe(Some(&json!({"input_tokens": 25, "output_tokens": 1})));
        totals.observe(Some(&json!({"output_tokens": 3})));
        totals.observe(Some(&json!({"output_tokens": 15})));
        totals.commit();
        totals.observe(Some(&json!({"input_tokens": 40, "output_tokens": 1})));
        let mut delta = json!({"usage": {"output_tokens": 9}});
        totals.finish(&mut delta);
        assert_eq!(
            delta["usage"],
            json!({"output_tokens": 24, "input_tokens": 65}),
            "cumulative deltas count once"
        );
    }

    #[test]
    fn missing_counters_are_never_reported_as_zero() {
        let mut message = json!({"usage": {"output_tokens": 3}});
        recorded(&[json!({"output_tokens": 9}), json!({})]).finish(&mut message);
        assert_eq!(message["usage"], json!({"output_tokens": 12}));
    }

    #[test]
    fn ignores_values_that_are_not_counters() {
        let mut message = json!({"usage": {"input_tokens": 2, "output_tokens": "many"}});
        recorded(&[
            json!({"input_tokens": -4, "output_tokens": 1.5}),
            json!(["input_tokens", 7]),
            Value::Null,
            json!({"input_tokens": 3}),
        ])
        .finish(&mut message);
        assert_eq!(message["usage"], json!({"input_tokens": 5, "output_tokens": "many"}));
    }

    #[test]
    fn totals_saturate_instead_of_overflowing() {
        let mut message = json!({"usage": {"input_tokens": 1}});
        recorded(&[json!({"input_tokens": u64::MAX})]).finish(&mut message);
        assert_eq!(message["usage"]["input_tokens"], json!(u64::MAX));
    }

    #[test]
    fn server_tool_use_counts_upstream_reports_and_gateway_calls() {
        let mut totals = recorded(&[
            json!({"input_tokens": 1, "server_tool_use": {"web_search_requests": 0}}),
            json!({"input_tokens": 1, "server_tool_use": {"web_search_requests": 2, "web_fetch_requests": 1}}),
        ]);
        totals.add_server_tool_uses(ServerToolUses {
            web_search_requests: 3,
            web_fetch_requests: 0,
        });
        totals.add_server_tool_uses(ServerToolUses {
            web_search_requests: 1,
            web_fetch_requests: 2,
        });
        let mut message =
            json!({"usage": {"input_tokens": 1, "server_tool_use": {"web_search_requests": 0, "other": "kept"}}});
        totals.finish(&mut message);
        assert_eq!(
            message["usage"],
            json!({"input_tokens": 3, "server_tool_use": {
                "web_search_requests": 6, "other": "kept", "web_fetch_requests": 3
            }})
        );

        // Gateway calls alone create the object; an unused counter stays absent.
        let mut totals = recorded(&[json!({"output_tokens": 1})]);
        totals.add_server_tool_uses(ServerToolUses {
            web_search_requests: 0,
            web_fetch_requests: 1,
        });
        let mut message = json!({"usage": {"output_tokens": 2}});
        totals.finish(&mut message);
        assert_eq!(
            message["usage"],
            json!({"output_tokens": 3, "server_tool_use": {"web_fetch_requests": 1}})
        );

        // No server tool use anywhere: nothing is added.
        let mut message = json!({"usage": {"output_tokens": 2}});
        recorded(&[json!({"output_tokens": 1})]).finish(&mut message);
        assert_eq!(message["usage"], json!({"output_tokens": 3}));
    }

    #[test]
    fn an_unrecognised_final_usage_shape_is_left_alone() {
        let mut message = json!({"usage": "opaque"});
        recorded(&[json!({"input_tokens": 10})]).finish(&mut message);
        assert_eq!(message, json!({"usage": "opaque"}));
        let mut event = json!("not an object");
        recorded(&[json!({"input_tokens": 10})]).finish(&mut event);
        assert_eq!(event, json!("not an object"));
    }

    #[test]
    fn partial_usage_reports_committed_rounds_without_fabricating_a_terminal_round() {
        let mut totals = recorded(&[json!({"input_tokens": 10, "output_tokens": 4})]);
        // A failing round whose own usage is absent: only the committed round
        // contributes, and nothing is committed by the partial report.
        let mut error = json!({"type": "error", "error": {"type": "overloaded_error"}});
        totals.finish_partial(&mut error);
        assert_eq!(error["usage"], json!({"input_tokens": 10, "output_tokens": 4}));
        assert_eq!(error["type"], "error", "the error envelope is preserved");
        // The partial report did not consume the current round.
        let mut final_message = json!({"usage": {"input_tokens": 2, "output_tokens": 1}});
        totals.finish(&mut final_message);
        assert_eq!(
            final_message["usage"],
            json!({"input_tokens": 12, "output_tokens": 5}),
            "committed rounds are still counted once after a partial report"
        );
    }

    #[test]
    fn partial_usage_folds_in_the_failing_rounds_own_usage() {
        let mut totals = recorded(&[json!({"input_tokens": 10, "output_tokens": 4})]);
        let mut error = json!({
            "type": "error",
            "usage": {"input_tokens": 3, "output_tokens": 1, "cache_read_input_tokens": 5}
        });
        totals.finish_partial(&mut error);
        assert_eq!(
            error["usage"],
            json!({"input_tokens": 13, "output_tokens": 5, "cache_read_input_tokens": 5})
        );
    }

    #[test]
    fn partial_usage_includes_gateway_server_tool_calls() {
        let mut totals = recorded(&[json!({"input_tokens": 10})]);
        totals.add_server_tool_uses(ServerToolUses {
            web_search_requests: 2,
            web_fetch_requests: 1,
        });
        let mut error = json!({"type": "error"});
        totals.finish_partial(&mut error);
        assert_eq!(
            error["usage"],
            json!({"input_tokens": 10, "server_tool_use": {
                "web_search_requests": 2, "web_fetch_requests": 1
            }})
        );
    }

    #[test]
    fn partial_usage_invents_nothing_when_no_round_reported_a_counter() {
        let mut error = json!({"type": "error", "error": {"type": "overloaded_error"}});
        MessagesUsageTotals::default().finish_partial(&mut error);
        assert_eq!(
            error,
            json!({"type": "error", "error": {"type": "overloaded_error"}}),
            "no counters anywhere: the error body is left untouched"
        );
    }
}
