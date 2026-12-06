//! Database-clock leases and generation-fenced attachment publication.

use super::super::{lifecycle, lock_source, publish_attachment};
use super::{AttachmentGeneration, BatchFileOptions, ClaimOutcome, ClaimToken, ClaimedFileJob, JobId, terminal};
use crate::storage::{
    DbTransaction,
    backend::database_now,
    file_search::{FileSearchStorage, PreparedAttachment, serialize_chunks},
};
use crate::types::file_search::{AttachmentStatus, FileSearchError, VectorStoreFileError, VectorStoreFileObject};

#[derive(sqlx::FromRow)]
pub(crate) struct ClaimCandidate {
    id: String,
    store_id: String,
}

#[derive(sqlx::FromRow)]
struct Job {
    id: String,
    store_id: String,
    generation: String,
    options: String,
    identity: String,
}

impl FileSearchStorage {
    pub(crate) async fn claim_candidates(
        &self,
        per_batch: usize,
        scan: usize,
    ) -> Result<Vec<ClaimCandidate>, FileSearchError> {
        let mut connection = self.db_pool().acquire().await?;
        let now = database_now(&mut connection).await?;
        // Skip saturated batches before taking the bounded window. Recheck the limit
        // under the store lock because other workers may claim jobs after this read.
        Ok(sqlx::query_as(
            "SELECT job.id,job.store_id FROM file_search_jobs job \
             WHERE (job.state='queued' OR (job.state='running' AND job.lease_until<=$1)) \
             AND (SELECT COUNT(*) FROM file_search_jobs active \
                  WHERE active.batch_id=job.batch_id AND active.state='running' AND active.lease_until>$1)<$2 \
             ORDER BY job.created_at,job.id LIMIT $3",
        )
        .bind(now)
        .bind(i64::try_from(per_batch).unwrap_or(32))
        .bind(i64::try_from(scan).unwrap_or(1000))
        .fetch_all(&mut *connection)
        .await?)
    }

    pub(crate) async fn claim_from(
        &self,
        lease: i64,
        per_batch: usize,
        candidates: Vec<ClaimCandidate>,
    ) -> Result<Option<ClaimedFileJob>, FileSearchError> {
        let per_batch = i64::try_from(per_batch).unwrap_or(32);
        for ClaimCandidate { id, store_id: store } in candidates {
            let mut tx = self.db_pool().begin().await?;
            if !lifecycle::lock_store(&mut tx, &store).await? {
                continue;
            }
            sqlx::query("UPDATE file_search_jobs SET id=id WHERE id=$1")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            let now = database_now(&mut tx).await?;
            let token = uuid::Uuid::now_v7().to_string();
            let updated=sqlx::query("UPDATE file_search_jobs SET state='running',claim_token=$2,lease_until=$3,updated_at=$4,attempts=attempts+1 WHERE id=$1 AND (state='queued' OR (state='running' AND lease_until<=$4)) AND (SELECT COUNT(*) FROM file_search_jobs j WHERE j.batch_id=file_search_jobs.batch_id AND j.state='running' AND j.lease_until>$4)<$5")
                .bind(&id).bind(&token).bind(now+lease).bind(now).bind(per_batch).execute(&mut *tx).await?.rows_affected();
            if updated == 0 {
                continue;
            }
            let row: Job =
                sqlx::query_as("SELECT id,store_id,generation,options,identity FROM file_search_jobs WHERE id=$1")
                    .bind(&id)
                    .fetch_one(&mut *tx)
                    .await?;
            let options: BatchFileOptions = serde_json::from_str(&row.options)?;
            let job = ClaimedFileJob {
                id: JobId(row.id),
                token: ClaimToken(token),
                generation: AttachmentGeneration(row.generation),
                store_id: row.store_id,
                options: options.request,
                contextual_identity: options.contextual_identity,
                identity: row.identity,
            };
            // Missing generations/expired parents become durable cancellation, never publication.
            if !live(&mut tx, &job, now).await? {
                let data: String = sqlx::query_scalar("SELECT snapshot FROM file_search_jobs WHERE id=$1")
                    .bind(&id)
                    .fetch_one(&mut *tx)
                    .await?;
                let mut object: VectorStoreFileObject = serde_json::from_str(&data)?;
                object.status = AttachmentStatus::Cancelled;
                terminal(&mut tx, &id, &job.generation.0, &object, "cancelled", now).await?;
                tx.commit().await?;
                continue;
            }
            tx.commit().await?;
            return Ok(Some(job));
        }
        Ok(None)
    }

    #[cfg(test)]
    pub(crate) async fn claim_next(
        &self,
        lease: i64,
        per_batch: usize,
        scan: usize,
    ) -> Result<Option<ClaimedFileJob>, FileSearchError> {
        let candidates = self.claim_candidates(per_batch, scan).await?;
        self.claim_from(lease, per_batch, candidates).await
    }

    pub(crate) async fn renew_claim(&self, job: &ClaimedFileJob, lease: i64) -> Result<ClaimOutcome, FileSearchError> {
        let mut tx = self.db_pool().begin().await?;
        if !lifecycle::lock_store(&mut tx, &job.store_id).await? {
            return Ok(ClaimOutcome::LostClaim);
        }
        sqlx::query("UPDATE file_search_jobs SET id=id WHERE id=$1")
            .bind(&job.id.0)
            .execute(&mut *tx)
            .await?;
        let now = database_now(&mut tx).await?;
        if !live(&mut tx, job, now).await? {
            return Ok(ClaimOutcome::LostClaim);
        }
        let n=sqlx::query("UPDATE file_search_jobs SET lease_until=$3,updated_at=$4 WHERE id=$1 AND claim_token=$2 AND state='running' AND lease_until>$4").bind(&job.id.0).bind(&job.token.0).bind(now+lease).bind(now).execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        #[cfg(test)]
        if let Some(hooks) = self.batch_test_hooks.get() {
            hooks.renewal_started.notify_one();
            tokio::time::sleep(hooks.renewal_delay).await;
        }
        Ok(if n == 1 {
            ClaimOutcome::Applied
        } else {
            ClaimOutcome::LostClaim
        })
    }

    pub(crate) async fn release_claim(&self, job: &ClaimedFileJob) -> Result<(), FileSearchError> {
        // A conditional single statement is sufficient: it does not write attachments or terminal state.
        sqlx::query("UPDATE file_search_jobs SET state='queued',claim_token=NULL,lease_until=NULL WHERE id=$1 AND claim_token=$2 AND state='running'").bind(&job.id.0).bind(&job.token.0).execute(self.db_pool()).await?;
        Ok(())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "keeps claim validation and shared publication in one transaction"
    )]
    pub(crate) async fn finish_claim(
        &self,
        job: &ClaimedFileJob,
        result: Result<PreparedAttachment, VectorStoreFileError>,
    ) -> Result<ClaimOutcome, FileSearchError> {
        let mut encoded = if let Ok(prepared) = &result {
            Some(serialize_chunks(&prepared.chunks).await?)
        } else {
            None
        };
        let mut tx = self.db_pool().begin().await?;
        lock_source(&mut tx, &job.options.file_id).await?;
        if !lifecycle::lock_store(&mut tx, &job.store_id).await? {
            return Ok(ClaimOutcome::LostClaim);
        }
        sqlx::query("UPDATE file_search_jobs SET id=id WHERE id=$1")
            .bind(&job.id.0)
            .execute(&mut *tx)
            .await?;
        let now = database_now(&mut tx).await?;
        if !live(&mut tx, job, now).await? {
            return Ok(ClaimOutcome::LostClaim);
        }
        let data:Option<String>=sqlx::query_scalar("SELECT snapshot FROM file_search_jobs WHERE id=$1 AND claim_token=$2 AND state='running' AND lease_until>$3").bind(&job.id.0).bind(&job.token.0).bind(now).fetch_optional(&mut *tx).await?;
        let Some(data) = data else {
            return Ok(ClaimOutcome::LostClaim);
        };
        let mut object: VectorStoreFileObject = serde_json::from_str(&data)?;
        match result {
            Ok(mut prepared) => {
                prepared.object.created_at = object.created_at;
                let current: String =
                    sqlx::query_scalar("SELECT data FROM file_search_attachments WHERE store_id=$1 AND file_id=$2")
                        .bind(&job.store_id)
                        .bind(&job.options.file_id)
                        .fetch_one(&mut *tx)
                        .await?;
                let current: VectorStoreFileObject = serde_json::from_str(&current)?;
                if prepared.object.attributes != current.attributes {
                    prepared.object.attributes = current.attributes;
                    for chunk in &mut prepared.chunks {
                        chunk.attributes.clone_from(&prepared.object.attributes);
                    }
                    encoded = Some(serialize_chunks(&prepared.chunks).await?);
                }
                // Remove only our pending generation, then reuse the one atomic chunk writer.
                sqlx::query("DELETE FROM file_search_attachments WHERE store_id=$1 AND file_id=$2 AND generation=$3")
                    .bind(&job.store_id)
                    .bind(&job.options.file_id)
                    .bind(&job.generation.0)
                    .execute(&mut *tx)
                    .await?;
                let (chunks, bytes) =
                    encoded.ok_or_else(|| FileSearchError::Unavailable("Missing prepared chunks".into()))?;
                publish_attachment(&mut tx, &job.store_id, &job.identity, &prepared, &chunks, bytes).await?;
                sqlx::query("UPDATE file_search_attachments SET generation=$3 WHERE store_id=$1 AND file_id=$2")
                    .bind(&job.store_id)
                    .bind(&job.options.file_id)
                    .bind(&job.generation.0)
                    .execute(&mut *tx)
                    .await?;
                object = prepared.object;
            }
            Err(error) => {
                object.status = AttachmentStatus::Failed;
                object.last_error = Some(error);
            }
        }
        let now = database_now(&mut tx).await?;
        let valid: Option<String> = sqlx::query_scalar(
            "SELECT id FROM file_search_jobs WHERE id=$1 AND claim_token=$2 AND state='running' AND lease_until>$3",
        )
        .bind(&job.id.0)
        .bind(&job.token.0)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        if valid.is_none() {
            return Ok(ClaimOutcome::LostClaim);
        }
        lifecycle::require_live_store(&mut tx, &job.store_id, now).await?;
        let source: Option<String> = sqlx::query_scalar(
            "SELECT id FROM file_search_files WHERE id=$1 AND (expires_at IS NULL OR expires_at>$2)",
        )
        .bind(&job.options.file_id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        if source.is_none() {
            return Ok(ClaimOutcome::LostClaim);
        }
        terminal(
            &mut tx,
            &job.id.0,
            &job.generation.0,
            &object,
            object.status.as_str(),
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(ClaimOutcome::Applied)
    }
}

async fn live(tx: &mut DbTransaction<'_>, job: &ClaimedFileJob, now: i64) -> Result<bool, FileSearchError> {
    let found:Option<String>=sqlx::query_scalar("SELECT a.file_id FROM file_search_attachments a JOIN file_search_files f ON f.id=a.file_id JOIN file_search_stores s ON s.id=a.store_id JOIN file_search_jobs j ON j.id=$4 JOIN file_search_batches b ON b.id=j.batch_id WHERE a.store_id=$1 AND a.file_id=$2 AND a.generation=$3 AND a.status='in_progress' AND b.cancelled=0 AND s.lifecycle_status!='expired' AND (s.expires_at IS NULL OR s.expires_at>$5) AND (f.expires_at IS NULL OR f.expires_at>$5)").bind(&job.store_id).bind(&job.options.file_id).bind(&job.generation.0).bind(&job.id.0).bind(now).fetch_optional(&mut **tx).await?;
    Ok(found.is_some())
}
