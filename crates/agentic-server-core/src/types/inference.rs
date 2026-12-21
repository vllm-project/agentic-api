//! Identities for executor-owned inference work, independent of public response and agent IDs.

use std::fmt;

use uuid::Uuid;

/// One logical model invocation. A tool follow-up or a compaction starts a new operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct InferenceOperationId(Uuid);

/// One dispatch of an operation. An upstream failure does not imply that the model did no work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct InferenceAttemptId(Uuid);

/// Keep the two IDs together so an attempt always identifies its originating operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct InferenceAttempt {
    pub(crate) operation_id: InferenceOperationId,
    pub(crate) attempt_id: InferenceAttemptId,
}

impl InferenceOperationId {
    pub(crate) fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Reuse the operation for another dispatch, but reuse the entire pair when
    /// reporting the same attempt again.
    pub(crate) fn new_attempt(self) -> InferenceAttempt {
        InferenceAttempt {
            operation_id: self,
            attempt_id: InferenceAttemptId(Uuid::now_v7()),
        }
    }
}

impl fmt::Display for InferenceOperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for InferenceAttemptId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::InferenceOperationId;

    #[test]
    fn redispatch_keeps_the_operation_but_changes_the_attempt() {
        let operation = InferenceOperationId::new();
        let first = operation.new_attempt();
        let retry = operation.new_attempt();
        assert_eq!(first.operation_id, operation);
        assert_eq!(retry.operation_id, operation);
        assert_ne!(first.attempt_id, retry.attempt_id);
    }
}
