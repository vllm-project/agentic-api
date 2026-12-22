//! Compaction before and after a single agent's inference rounds.
use super::AgentTurn;
use crate::executor::compaction::maybe_compact_context;
use crate::executor::error::ExecutorResult;
use crate::types::io::{OutputItem, ResponseUsage};
use crate::types::serving_policy::ServingLifecycleEvent;

impl AgentTurn<'_> {
    /// Compacts the turn's model input together with its final output once they pass the compaction threshold, as
    /// `OpenAI` does after answering, so the next turn starts from that summary. The compaction item is presented at
    /// `output_offset` as the turn's last output.
    pub(in crate::executor::engine) async fn compact_after_turn(
        &mut self,
        final_output: &[OutputItem],
        output_offset: usize,
    ) -> ExecutorResult<Option<(OutputItem, ResponseUsage)>> {
        // A compaction this round made is already the start of the model input.
        let answer = final_output
            .iter()
            .filter(|item| !matches!(item, OutputItem::Compaction(_)))
            .filter_map(OutputItem::to_input_item);
        self.pipeline.request.enriched_request.input.extend(answer);
        self.compact(output_offset).await
    }

    /// Compacts the model input once it passes the compaction threshold, and presents the compaction item at
    /// `output_offset` of the public output.
    pub(super) async fn compact(
        &mut self,
        output_offset: usize,
    ) -> ExecutorResult<Option<(OutputItem, ResponseUsage)>> {
        let Some((item, usage)) = maybe_compact_context(self.pipeline, self.exec_ctx).await? else {
            return Ok(None);
        };
        self.pipeline
            .request
            .observe_serving_lifecycle(ServingLifecycleEvent::ContextReplaced);
        let item = OutputItem::Compaction(item);
        self.pipeline
            .relay_mut()
            .present_compaction(&item, output_offset)
            .await?;
        Ok(Some((item, usage)))
    }
}
