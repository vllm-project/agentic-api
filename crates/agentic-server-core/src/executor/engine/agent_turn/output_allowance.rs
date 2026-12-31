//! A response's `max_output_tokens`, shared by the inference rounds of its built-in tool loop.
//!
//! The Responses API bounds the tokens generated for a response, not for one inference call. Every round after a
//! built-in tool call may therefore generate only what the earlier rounds left.

use super::RoundDecision;
use crate::executor::request::RequestContext;
use crate::types::io::ResponseUsage;
use crate::types::request_response::RequestPayload;

/// Output tokens the response may still generate; `None` when the request sets no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OutputAllowance(Option<u32>);

impl OutputAllowance {
    /// The client's limit. Agents of a multi-agent run keep it per call: how `OpenAI` shares it between them is not
    /// recorded.
    pub(super) fn of(request: &RequestContext) -> Self {
        let multi_agent = request.enriched_request.multi_agent_enabled();
        Self(request.original_request.max_output_tokens.filter(|_| !multi_agent))
    }

    /// Asks the next inference round for no more than what is left.
    pub(super) fn apply(self, request: &mut RequestPayload) {
        if self.0.is_some() {
            request.max_output_tokens = self.0;
        }
    }

    /// Deducts what a round's upstream response reported. An upstream that reports no usage leaves the limit as it is.
    pub(super) fn spend(&mut self, usage: Option<&ResponseUsage>) {
        if let (Some(left), Some(usage)) = (&mut self.0, usage) {
            *left = left.saturating_sub(u32::try_from(usage.output_tokens.max(0)).unwrap_or(u32::MAX));
        }
    }

    /// Ends the response where another round would have no tokens left to generate.
    pub(super) fn decide(self, decision: RoundDecision) -> RoundDecision {
        match decision {
            RoundDecision::Continue if self.0 == Some(0) => RoundDecision::Incomplete("max_output_tokens".to_owned()),
            decision => decision,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(output_tokens: i64) -> ResponseUsage {
        ResponseUsage {
            output_tokens,
            ..Default::default()
        }
    }

    #[test]
    fn rounds_share_the_limit_and_never_go_below_zero() {
        let mut allowance = OutputAllowance(Some(100));
        allowance.spend(Some(&usage(60)));
        assert_eq!(allowance, OutputAllowance(Some(40)));
        allowance.spend(None);
        assert_eq!(allowance, OutputAllowance(Some(40)), "missing usage deducts nothing");
        allowance.spend(Some(&usage(i64::MAX)));
        assert_eq!(allowance, OutputAllowance(Some(0)));
    }

    #[test]
    fn a_response_without_a_limit_has_nothing_to_spend() {
        let mut allowance = OutputAllowance(None);
        allowance.spend(Some(&usage(i64::MAX)));
        assert_eq!(allowance, OutputAllowance(None));
    }
}
