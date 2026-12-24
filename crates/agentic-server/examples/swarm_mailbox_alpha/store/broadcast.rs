use agentic_core::types::swarm_alpha::{Broadcast, BroadcastReceipt, BroadcastRecipient};
use sqlx::{FromRow, Sqlite, Transaction};
use uuid::Uuid;

use super::{Store, assert_current_attempt, check_capacity, enqueue};
use crate::{Error, Identity};

#[derive(FromRow)]
struct StoredRecipient {
    recipient: String,
    message_id: String,
}

async fn receipt(tx: &mut Transaction<'_, Sqlite>, id: String, author: String) -> Result<BroadcastReceipt, Error> {
    let recipients = sqlx::query_as::<_, StoredRecipient>(
        "SELECT recipient, message_id FROM mailbox_broadcast_recipients WHERE broadcast_id = ? ORDER BY recipient",
    )
    .bind(&id)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(|row| BroadcastRecipient {
        recipient: row.recipient,
        message_id: row.message_id,
    })
    .collect();
    Ok(BroadcastReceipt { id, author, recipients })
}

impl Store {
    pub async fn broadcast(
        &self,
        worker: &Identity,
        key: &str,
        input: &Broadcast,
    ) -> Result<(BroadcastReceipt, bool), Error> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        assert_current_attempt(&mut tx, worker).await?;

        let existing: Option<(String, String)> =
            sqlx::query_as("SELECT id, content FROM mailbox_broadcasts WHERE author = ? AND send_key = ?")
                .bind(&worker.agent)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((id, content)) = existing {
            if content != input.content {
                return Err(Error::Conflict);
            }
            let existing = receipt(&mut tx, id, worker.agent.clone()).await?;
            tx.commit().await?;
            return Ok((existing, false));
        }

        let peers: Vec<String> = sqlx::query_scalar("SELECT id FROM mailbox_agents WHERE id != ? ORDER BY id")
            .bind(&worker.agent)
            .fetch_all(&mut *tx)
            .await?;
        let added = i64::try_from(peers.len()).map_err(|_| Error::Full)?;
        check_capacity(&mut tx, added).await?;
        let id = Uuid::now_v7().to_string();
        sqlx::query("INSERT INTO mailbox_broadcasts (id, author, send_key, content) VALUES (?, ?, ?, ?)")
            .bind(&id)
            .bind(&worker.agent)
            .bind(key)
            .bind(&input.content)
            .execute(&mut *tx)
            .await?;
        let mut recipients = Vec::with_capacity(peers.len());
        for recipient in peers {
            let message = enqueue(&mut tx, worker, &recipient, &input.content, None, None).await?;
            sqlx::query(
                "INSERT INTO mailbox_broadcast_recipients (broadcast_id, recipient, message_id) VALUES (?, ?, ?)",
            )
            .bind(&id)
            .bind(&recipient)
            .bind(&message.id)
            .execute(&mut *tx)
            .await?;
            recipients.push(BroadcastRecipient {
                recipient,
                message_id: message.id,
            });
        }
        tx.commit().await?;
        Ok((
            BroadcastReceipt {
                id,
                author: worker.agent.clone(),
                recipients,
            },
            true,
        ))
    }

    pub async fn inspect_broadcast(&self, id: &str) -> Result<BroadcastReceipt, Error> {
        let mut tx = self.0.begin().await?;
        let author = sqlx::query_scalar("SELECT author FROM mailbox_broadcasts WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Error::Missing)?;
        let item = receipt(&mut tx, id.to_owned(), author).await?;
        tx.commit().await?;
        Ok(item)
    }
}
