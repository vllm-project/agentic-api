//! Opt-in local Swarm API alpha HTTP prototype. Requires explicit startup.
mod store;

use std::{collections::HashMap, env, net::SocketAddr, sync::Arc, time::SystemTimeError};

use agentic_core::types::swarm_alpha::{Broadcast, ClaimQuery, Complete, EventQuery, SendMessage};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use store::Store;
use tokio::net::TcpListener;

const BASE: &str = "/v1alpha1/swarms/{swarm}";

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("access denied")]
    Denied,
    #[error("resource not found")]
    Missing,
    #[error("request conflicts with mailbox state")]
    Conflict,
    #[error("invalid request")]
    Invalid,
    #[error("mailbox or review history is at capacity")]
    Full,
    #[error("mailbox clock unavailable")]
    Clock(#[from] SystemTimeError),
    #[error("mailbox storage unavailable")]
    Storage(#[from] sqlx::Error),
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Denied => StatusCode::FORBIDDEN,
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Conflict => StatusCode::CONFLICT,
            Self::Invalid => StatusCode::BAD_REQUEST,
            Self::Full => StatusCode::TOO_MANY_REQUESTS,
            Self::Storage(ref source) => {
                tracing::error!(%source, "mailbox storage operation failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Clock(ref source) => {
                tracing::error!(%source, "mailbox timestamp unavailable");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, self.to_string()).into_response()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    swarm: String,
    reviewer_token: String,
    agents: Vec<AgentConfiguration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentConfiguration {
    id: String,
    attempt_id: String,
    generation: i64,
    token: String,
}

struct Identity {
    agent: String,
    attempt: String,
    generation: i64,
}

struct Service {
    swarm: String,
    reviewer: [u8; 32],
    workers: HashMap<[u8; 32], Identity>,
    store: Store,
}

fn token_digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_token(token: &str) -> bool {
    token.len() >= 32 && token.len() <= 256 && token.bytes().all(|b| b.is_ascii_graphic())
}

fn content_valid(content: &str) -> bool {
    !content.trim().is_empty() && content.len() <= 4096
}

impl Service {
    async fn new(configuration: Configuration, database: &str) -> anyhow::Result<Self> {
        use std::collections::HashSet;

        anyhow::ensure!(valid_id(&configuration.swarm), "invalid swarm ID");
        anyhow::ensure!(valid_token(&configuration.reviewer_token), "invalid reviewer token");
        let reviewer = token_digest(&configuration.reviewer_token);
        let mut workers = HashMap::new();
        let mut names = HashSet::new();
        anyhow::ensure!(
            (2..=64).contains(&configuration.agents.len()),
            "expected between 2 and 64 agents"
        );
        for agent in configuration.agents {
            anyhow::ensure!(
                valid_id(&agent.id) && valid_id(&agent.attempt_id),
                "invalid agent identity"
            );
            anyhow::ensure!(valid_token(&agent.token), "invalid worker token");
            anyhow::ensure!(agent.generation > 0, "worker generation must be positive");
            let token = token_digest(&agent.token);
            anyhow::ensure!(reviewer != token && !workers.contains_key(&token), "duplicate token");
            anyhow::ensure!(names.insert(agent.id.clone()), "duplicate agent ID");
            workers.insert(
                token,
                Identity {
                    agent: agent.id,
                    attempt: agent.attempt_id,
                    generation: agent.generation,
                },
            );
        }
        let store = Store::open(database, &configuration.swarm, workers.values()).await?;
        Ok(Self {
            swarm: configuration.swarm,
            reviewer,
            workers,
            store,
        })
    }

    fn caller(&self, swarm: &str, headers: &HeaderMap) -> Result<[u8; 32], Error> {
        if swarm != self.swarm {
            return Err(Error::Missing);
        }
        headers
            .get(AUTHORIZATION)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.strip_prefix("Bearer "))
            .filter(|token| valid_token(token))
            .map(token_digest)
            .ok_or(Error::Denied)
    }

    fn worker(&self, swarm: &str, headers: &HeaderMap) -> Result<&Identity, Error> {
        self.workers.get(&self.caller(swarm, headers)?).ok_or(Error::Denied)
    }

    fn reviewer(&self, swarm: &str, headers: &HeaderMap) -> Result<(), Error> {
        (self.caller(swarm, headers)? == self.reviewer)
            .then_some(())
            .ok_or(Error::Denied)
    }
}

fn idempotency_key(headers: &HeaderMap) -> Result<&str, Error> {
    headers
        .get("Idempotency-Key")
        .and_then(|header| header.to_str().ok())
        .filter(|key| valid_id(key))
        .ok_or(Error::Invalid)
}

async fn send(
    State(service): State<Arc<Service>>,
    Path(swarm): Path<String>,
    headers: HeaderMap,
    Json(input): Json<SendMessage>,
) -> Result<Response, Error> {
    let worker = service.worker(&swarm, &headers)?;
    if !content_valid(&input.content) || !service.workers.values().any(|agent| agent.agent == input.recipient) {
        return Err(Error::Invalid);
    }
    let (message, created) = service.store.send(worker, idempotency_key(&headers)?, &input).await?;
    let status = if created { StatusCode::CREATED } else { StatusCode::OK };
    Ok((status, Json(message)).into_response())
}

async fn broadcast(
    State(service): State<Arc<Service>>,
    Path(swarm): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Broadcast>,
) -> Result<Response, Error> {
    let worker = service.worker(&swarm, &headers)?;
    if !content_valid(&input.content) {
        return Err(Error::Invalid);
    }
    let (receipt, created) = service
        .store
        .broadcast(worker, idempotency_key(&headers)?, &input)
        .await?;
    let status = if created { StatusCode::CREATED } else { StatusCode::OK };
    Ok((status, Json(receipt)).into_response())
}

async fn inspect_broadcast(
    State(service): State<Arc<Service>>,
    Path((swarm, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    service.reviewer(&swarm, &headers)?;
    Ok(Json(service.store.inspect_broadcast(&id).await?).into_response())
}

async fn claim(
    State(service): State<Arc<Service>>,
    Path(swarm): Path<String>,
    headers: HeaderMap,
    Query(query): Query<ClaimQuery>,
) -> Result<Response, Error> {
    let worker = service.worker(&swarm, &headers)?;
    let delivery = service
        .store
        .claim(worker, query.expected_broadcast_id.as_deref())
        .await?;
    Ok(match delivery {
        Some(delivery) => Json(delivery).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

async fn complete(
    State(service): State<Arc<Service>>,
    Path((swarm, id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(input): Json<Complete>,
) -> Result<Response, Error> {
    let worker = service.worker(&swarm, &headers)?;
    if !valid_id(&input.receipt) || input.reply.as_deref().is_some_and(|reply| !content_valid(reply)) {
        return Err(Error::Invalid);
    }
    Ok(Json(
        service
            .store
            .complete(worker, &id, idempotency_key(&headers)?, &input)
            .await?,
    )
    .into_response())
}

async fn events(
    State(service): State<Arc<Service>>,
    Path(swarm): Path<String>,
    headers: HeaderMap,
    Query(query): Query<EventQuery>,
) -> Result<Response, Error> {
    service.reviewer(&swarm, &headers)?;
    if query.after < 0 {
        return Err(Error::Invalid);
    }
    Ok(Json(service.store.events(query.after).await?).into_response())
}

async fn message(
    State(service): State<Arc<Service>>,
    Path((swarm, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    service.reviewer(&swarm, &headers)?;
    Ok(Json(service.store.message(&id).await?).into_response())
}

fn router(service: Service) -> Router {
    Router::new()
        .route(&format!("{BASE}/messages"), post(send))
        .route(&format!("{BASE}/broadcasts"), post(broadcast))
        .route(&format!("{BASE}/broadcasts/{{id}}"), get(inspect_broadcast))
        .route(&format!("{BASE}/deliveries/claim"), post(claim))
        .route(&format!("{BASE}/messages/{{id}}/complete"), post(complete))
        .route(&format!("{BASE}/messages/{{id}}"), get(message))
        .route(&format!("{BASE}/events"), get(events))
        .layer(DefaultBodyLimit::max(32 * 1024))
        .with_state(Arc::new(service))
}

async fn serve(addr: SocketAddr, configuration: Configuration, database: &str) -> anyhow::Result<()> {
    // Acquire the listener before opening the store, which may advance worker generations.
    let listener = TcpListener::bind(addr).await?;
    let service = Service::new(configuration, database).await?;
    axum::serve(listener, router(service)).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_writer(std::io::stderr)
        .init();
    let path = env::var("SWARM_ALPHA_CONFIG")?;
    let database = env::var("SWARM_ALPHA_DATABASE")?;
    let addr: SocketAddr = env::var("SWARM_ALPHA_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8089".into())
        .parse()?;
    anyhow::ensure!(addr.ip().is_loopback(), "alpha example can only bind loopback");
    let configuration = serde_json::from_slice(&tokio::fs::read(path).await?)?;
    serve(addr, configuration, &database).await
}

#[cfg(test)]
mod tests;
