//! SQLite serializes writers. An IMMEDIATE transaction ensures increasing
//! event positions reflect commit visibility, never just ID allocation order.
mod broadcast;

use std::{
    collections::HashMap,
    time::{SystemTime, UNIX_EPOCH},
};

use agentic_core::types::swarm_alpha::{
    Complete, Completed, Delivery, Event, EventKind, EventPage, Message, SendMessage,
};
use sqlx::{FromRow, Sqlite, SqlitePool, Transaction, sqlite::SqlitePoolOptions};
use uuid::Uuid;

use crate::{Error, Identity};

const LEASE_SECONDS: i64 = 30;
pub(crate) const MAX_PENDING_MESSAGES: i64 = 4096;
const PAGE_SIZE: i64 = 100;
const MESSAGE: &str = "id, author, recipient, content, reply_to AS reply_to_message_id,
    (SELECT broadcast_id FROM mailbox_broadcast_recipients WHERE message_id = mailbox_messages.id) AS broadcast_id";

pub struct Store(SqlitePool);

#[derive(FromRow)]
struct MailRow {
    id: String,
    author: String,
    recipient: String,
    content: String,
    reply_to_message_id: Option<String>,
    broadcast_id: Option<String>,
}

impl From<MailRow> for Message {
    fn from(row: MailRow) -> Self {
        Self {
            id: row.id,
            author: row.author,
            recipient: row.recipient,
            content: row.content,
            reply_to_message_id: row.reply_to_message_id,
            broadcast_id: row.broadcast_id,
        }
    }
}

#[derive(FromRow)]
struct DeliveryRow {
    #[sqlx(flatten)]
    message: MailRow,
    receipt: Option<String>,
    attempt: Option<String>,
    delivery_generation: Option<i64>,
    lease_until: Option<i64>,
    settled: bool,
    complete_key: Option<String>,
    completion_reply: Option<String>,
    reply_id: Option<String>,
}

#[derive(FromRow)]
struct EventRow {
    id: i64,
    kind: String,
    message_id: String,
    agent_id: String,
    attempt_id: String,
    broadcast_id: Option<String>,
}

fn timestamp() -> Result<i64, Error> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH)?;
    i64::try_from(elapsed.as_secs()).map_err(|_| Error::Invalid)
}

const fn event_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::MessageQueued => "message_queued",
        EventKind::DeliveryClaimed => "delivery_claimed",
        EventKind::DeliveryCompleted => "delivery_completed",
    }
}

fn parse_event(name: &str) -> Result<EventKind, Error> {
    match name {
        "message_queued" => Ok(EventKind::MessageQueued),
        "delivery_claimed" => Ok(EventKind::DeliveryClaimed),
        "delivery_completed" => Ok(EventKind::DeliveryCompleted),
        _ => Err(Error::Storage(sqlx::Error::Protocol("unknown mailbox event".into()))),
    }
}

async fn assert_current_attempt(tx: &mut Transaction<'_, Sqlite>, worker: &Identity) -> Result<(), Error> {
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mailbox_agents WHERE id = ? AND attempt_id = ? AND generation = ?)",
    )
    .bind(&worker.agent)
    .bind(&worker.attempt)
    .bind(worker.generation)
    .fetch_one(&mut **tx)
    .await?;
    if !current {
        return Err(Error::Conflict);
    }
    Ok(())
}

async fn event(tx: &mut Transaction<'_, Sqlite>, worker: &Identity, kind: EventKind, id: &str) -> Result<(), Error> {
    sqlx::query("INSERT INTO mailbox_events (kind, message_id, agent_id, attempt_id) VALUES (?, ?, ?, ?)")
        .bind(event_name(kind))
        .bind(id)
        .bind(&worker.agent)
        .bind(&worker.attempt)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn check_capacity(tx: &mut Transaction<'_, Sqlite>, added: i64) -> Result<(), Error> {
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mailbox_messages WHERE settled = 0")
        .fetch_one(&mut **tx)
        .await?;
    if added > MAX_PENDING_MESSAGES.saturating_sub(pending) {
        return Err(Error::Full);
    }
    Ok(())
}

async fn enqueue(
    tx: &mut Transaction<'_, Sqlite>,
    worker: &Identity,
    recipient: &str,
    content: &str,
    reply_to: Option<&str>,
    key: Option<&str>,
) -> Result<Message, Error> {
    let id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO mailbox_messages (id, author, recipient, content, reply_to, send_key) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&worker.agent)
    .bind(recipient)
    .bind(content)
    .bind(reply_to)
    .bind(key)
    .execute(&mut **tx)
    .await?;
    event(tx, worker, EventKind::MessageQueued, &id).await?;
    Ok(Message {
        id,
        author: worker.agent.clone(),
        recipient: recipient.to_owned(),
        content: content.to_owned(),
        reply_to_message_id: reply_to.map(str::to_owned),
        broadcast_id: None,
    })
}

// A token can only reopen its original identity. The unique constraints also
// prevent a new token from taking over an existing generation or attempt.
async fn register_credential(
    tx: &mut Transaction<'_, Sqlite>,
    digest: &[u8; 32],
    worker: Option<&Identity>,
) -> anyhow::Result<()> {
    let agent = worker.map(|w| w.agent.as_str());
    let attempt = worker.map(|w| w.attempt.as_str());
    let generation = worker.map(|w| w.generation);
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mailbox_credentials
         WHERE token_digest = ? AND agent_id IS ? AND attempt_id IS ? AND generation IS ?)",
    )
    .bind(digest.as_slice())
    .bind(agent)
    .bind(attempt)
    .bind(generation)
    .fetch_one(&mut **tx)
    .await?;
    if !known {
        let inserted = sqlx::query(
            "INSERT INTO mailbox_credentials (token_digest, agent_id, attempt_id, generation)
             VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(digest.as_slice())
        .bind(agent)
        .bind(attempt)
        .bind(generation)
        .execute(&mut **tx)
        .await?;
        if inserted.rows_affected() == 0 {
            anyhow::ensure!(worker.is_some(), "reviewer token was previously assigned to a worker");
            anyhow::bail!("worker replacement requires a fresh token, a fresh attempt ID and a higher generation");
        }
    }
    Ok(())
}

impl Store {
    pub async fn open(
        database: &str,
        swarm: &str,
        reviewer: &[u8; 32],
        workers: &HashMap<[u8; 32], Identity>,
    ) -> anyhow::Result<Self> {
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
        use std::{str::FromStr, time::Duration};

        let options = SqliteConnectOptions::from_str(database)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::raw_sql(include_str!("schema.sql")).execute(&mut *tx).await?;
        let scope: Option<String> = sqlx::query_scalar("SELECT swarm FROM mailbox_scope")
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(recorded) = scope {
            anyhow::ensure!(recorded == swarm, "database is bound to a different swarm");
        } else {
            sqlx::query("INSERT INTO mailbox_scope (swarm) VALUES (?)")
                .bind(swarm)
                .execute(&mut *tx)
                .await?;
        }
        let existing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mailbox_agents")
            .fetch_one(&mut *tx)
            .await?;
        // Older alpha databases did not record which tokens owned their attempts.
        let unbound: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM mailbox_agents a WHERE NOT EXISTS (
                SELECT 1 FROM mailbox_credentials c WHERE c.agent_id = a.id
                AND c.generation = a.generation AND c.attempt_id = a.attempt_id))",
        )
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(!unbound, "missing worker credential history, use a new alpha database");
        register_credential(&mut tx, reviewer, None).await?;
        let configured = i64::try_from(workers.len())?;
        for (digest, worker) in workers {
            let inserted = sqlx::query(
                "INSERT INTO mailbox_agents (id, attempt_id, generation) VALUES (?, ?, ?)
                 ON CONFLICT(id) DO UPDATE SET attempt_id = excluded.attempt_id, generation = excluded.generation
                 WHERE excluded.generation > generation OR
                       (excluded.generation = generation AND excluded.attempt_id = attempt_id)",
            )
            .bind(&worker.agent)
            .bind(&worker.attempt)
            .bind(worker.generation)
            .execute(&mut *tx)
            .await?;
            anyhow::ensure!(inserted.rows_affected() == 1, "worker attempt configuration is stale");
            register_credential(&mut tx, digest, Some(worker)).await?;
        }
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mailbox_agents")
            .fetch_one(&mut *tx)
            .await?;
        anyhow::ensure!(
            total == configured && (existing == 0 || existing == configured),
            "cannot change the alpha swarm membership in an existing database"
        );
        tx.commit().await?;
        Ok(Self(pool))
    }

    pub async fn send(&self, worker: &Identity, key: &str, input: &SendMessage) -> Result<(Message, bool), Error> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        assert_current_attempt(&mut tx, worker).await?;
        let existing = sqlx::query_as::<_, MailRow>(&format!(
            "SELECT {MESSAGE} FROM mailbox_messages WHERE author = ? AND send_key = ?"
        ))
        .bind(&worker.agent)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            if row.recipient != input.recipient || row.content != input.content {
                return Err(Error::Conflict);
            }
            // No row or event is added on replay.
            tx.commit().await?;
            return Ok((row.into(), false));
        }
        check_capacity(&mut tx, 1).await?;
        let message = enqueue(&mut tx, worker, &input.recipient, &input.content, None, Some(key)).await?;
        tx.commit().await?;
        Ok((message, true))
    }

    pub async fn claim(
        &self,
        worker: &Identity,
        expected_broadcast_id: Option<&str>,
    ) -> Result<Option<Delivery>, Error> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        assert_current_attempt(&mut tx, worker).await?;
        let row = sqlx::query_as::<_, DeliveryRow>(&format!(
            "SELECT {MESSAGE}, receipt, attempt, delivery_generation, lease_until, settled, complete_key, completion_reply, reply_id
             FROM mailbox_messages WHERE recipient = ? AND settled = 0 ORDER BY sequence LIMIT 1"
        ))
        .bind(&worker.agent)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        // Test the head before returning or issuing any lease. Never skip an older task.
        if expected_broadcast_id.is_some() && row.message.broadcast_id.as_deref() != expected_broadcast_id {
            return Err(Error::Conflict);
        }
        let now = timestamp()?;
        if let (Some(receipt), Some(attempt), Some(until)) = (&row.receipt, &row.attempt, row.lease_until)
            && attempt == &worker.attempt
            && row.delivery_generation == Some(worker.generation)
            && until > now
        {
            tx.commit().await?;
            return Ok(Some(Delivery {
                message: row.message.into(),
                receipt: receipt.clone(),
                expires_at_unix_seconds: until,
            }));
        }
        let receipt = Uuid::now_v7().to_string();
        let until = now.saturating_add(LEASE_SECONDS);
        sqlx::query("UPDATE mailbox_messages SET receipt = ?, attempt = ?, delivery_generation = ?, lease_until = ? WHERE id = ?")
            .bind(&receipt)
            .bind(&worker.attempt)
            .bind(worker.generation)
            .bind(until)
            .bind(&row.message.id)
            .execute(&mut *tx)
            .await?;
        event(&mut tx, worker, EventKind::DeliveryClaimed, &row.message.id).await?;
        tx.commit().await?;
        Ok(Some(Delivery {
            message: row.message.into(),
            receipt,
            expires_at_unix_seconds: until,
        }))
    }

    pub async fn complete(&self, worker: &Identity, id: &str, key: &str, input: &Complete) -> Result<Completed, Error> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        assert_current_attempt(&mut tx, worker).await?;
        let row = sqlx::query_as::<_, DeliveryRow>(&format!(
            "SELECT {MESSAGE}, receipt, attempt, delivery_generation, lease_until, settled, complete_key, completion_reply, reply_id
             FROM mailbox_messages WHERE id = ? AND recipient = ?"
        ))
        .bind(id)
        .bind(&worker.agent)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Missing)?;
        if row.receipt.as_deref() != Some(&input.receipt) {
            return Err(Error::Conflict);
        }
        // The current recipient may recover a committed result across replacement.
        if row.settled {
            if row.complete_key.as_deref() != Some(key) || row.completion_reply != input.reply {
                return Err(Error::Conflict);
            }
            return Ok(Completed {
                message_id: id.to_owned(),
                reply_message_id: row.reply_id,
            });
        }
        // Expiry permits reclaim. Only a new claim (which changes the receipt
        // under this same write lock) or worker replacement fences pending work.
        if row.attempt.as_deref() != Some(&worker.attempt) || row.delivery_generation != Some(worker.generation) {
            return Err(Error::Conflict);
        }
        // The replacement reply is net-zero for the pending limit; do both in this transaction.
        sqlx::query("UPDATE mailbox_messages SET settled = 1 WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let reply_id = match input.reply.as_deref() {
            Some(content) => Some(
                enqueue(&mut tx, worker, &row.message.author, content, Some(id), None)
                    .await?
                    .id,
            ),
            None => None,
        };
        sqlx::query("UPDATE mailbox_messages SET complete_key = ?, completion_reply = ?, reply_id = ? WHERE id = ?")
            .bind(key)
            .bind(&input.reply)
            .bind(&reply_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        event(&mut tx, worker, EventKind::DeliveryCompleted, id).await?;
        tx.commit().await?;
        Ok(Completed {
            message_id: id.to_owned(),
            reply_message_id: reply_id,
        })
    }

    pub async fn events(&self, after: i64) -> Result<EventPage, Error> {
        let rows = sqlx::query_as::<_, EventRow>(
            "SELECT id, kind, message_id, agent_id, attempt_id,
                (SELECT broadcast_id FROM mailbox_broadcast_recipients WHERE message_id = mailbox_events.message_id) AS broadcast_id
             FROM mailbox_events WHERE id > ? ORDER BY id LIMIT ?",
        )
        .bind(after)
        .bind(PAGE_SIZE)
        .fetch_all(&self.0)
        .await?;
        let next_cursor = rows.last().map_or(after, |row| row.id);
        let data = rows
            .into_iter()
            .map(|row| {
                Ok(Event {
                    id: row.id,
                    kind: parse_event(&row.kind)?,
                    message_id: row.message_id,
                    agent_id: row.agent_id,
                    attempt_id: row.attempt_id,
                    broadcast_id: row.broadcast_id,
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(EventPage { data, next_cursor })
    }

    pub async fn message(&self, id: &str) -> Result<Message, Error> {
        let row = sqlx::query_as::<_, MailRow>(&format!("SELECT {MESSAGE} FROM mailbox_messages WHERE id = ?"))
            .bind(id)
            .fetch_optional(&self.0)
            .await?
            .ok_or(Error::Missing)?;
        Ok(row.into())
    }
}
