#[allow(dead_code)]
mod common;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Extension, Json, Router, middleware};
use common::{test_config, test_state};
use futures::{SinkExt, StreamExt, stream};
use jsonwebtoken::jwk::{Jwk, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rand::rngs::OsRng;
use rsa::RsaPrivateKey;
use rsa::pkcs1::EncodeRsaPrivateKey;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message as TungsteniteMessage;

use agentic_core::executor::ExecutionContext;
use agentic_server::app::{ServerConfig, build_router_with_auth};
use agentic_server::auth::{AuthenticatedPrincipal, OidcAuthError, OidcAuthenticator, OidcConfig, require_oidc};

const TEST_AUDIENCE: &str = "agentic-api";

struct TestKey {
    private_key_der: Vec<u8>,
    jwk: Jwk,
}

impl TestKey {
    fn generate() -> Self {
        let private_key = RsaPrivateKey::new(&mut OsRng, 2048).expect("generate test RSA key");
        let private_key_der = private_key.to_pkcs1_der().expect("encode test RSA key");
        let private_key_der = private_key_der.as_bytes().to_vec();
        let encoding_key = EncodingKey::from_rsa_der(&private_key_der);
        let mut jwk = Jwk::from_encoding_key(&encoding_key, Algorithm::RS256).expect("test JWK");
        jwk.common.key_algorithm = Some(KeyAlgorithm::RS256);
        jwk.common.public_key_use = Some(PublicKeyUse::Signature);
        Self { private_key_der, jwk }
    }

    fn with_id(&self, kid: &str) -> (Vec<u8>, Value) {
        let mut jwk = self.jwk.clone();
        jwk.common.key_id = Some(kid.to_owned());
        (
            self.private_key_der.clone(),
            serde_json::to_value(jwk).expect("serialize test JWK"),
        )
    }
}

static TEST_KEYS: LazyLock<[TestKey; 2]> = LazyLock::new(|| [TestKey::generate(), TestKey::generate()]);

struct TestGateway {
    address: std::net::SocketAddr,
    handle: JoinHandle<()>,
}

impl Drop for TestGateway {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_gateway(authenticator: OidcAuthenticator, upstream_url: &str) -> TestGateway {
    let config = test_config(upstream_url);
    let router = build_router_with_auth(
        test_state(&config).await,
        &ServerConfig {
            cors_allowed_origins: Vec::new(),
            #[cfg(feature = "openapi")]
            enable_openapi_docs: false,
            rate_limit: None,
        },
        Some(authenticator),
    );
    spawn_router(router).await
}

async fn spawn_rate_limited_gateway(
    authenticator: OidcAuthenticator,
    upstream_url: &str,
    rate_limit: agentic_server::rate_limit::RateLimitConfig,
) -> TestGateway {
    let config = test_config(upstream_url);
    let router = build_router_with_auth(
        test_state(&config).await,
        &ServerConfig {
            cors_allowed_origins: Vec::new(),
            #[cfg(feature = "openapi")]
            enable_openapi_docs: false,
            rate_limit: Some(rate_limit),
        },
        Some(authenticator),
    );
    spawn_router(router).await
}

async fn spawn_router(router: Router) -> TestGateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind test server");
    let address = listener.local_addr().expect("gateway address");
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve gateway");
    });
    TestGateway { address, handle }
}

async fn discover_test_authenticator(issuer: &str) -> OidcAuthenticator {
    OidcAuthenticator::discover(OidcConfig::new(issuer, TEST_AUDIENCE).expect("OIDC config"))
        .await
        .expect("OIDC discovery")
}

fn test_key() -> (Vec<u8>, Value) {
    test_key_with_id("test-key")
}

fn test_key_with_id(kid: &str) -> (Vec<u8>, Value) {
    TEST_KEYS[0].with_id(kid)
}

fn alternate_test_key_with_id(kid: &str) -> (Vec<u8>, Value) {
    TEST_KEYS[1].with_id(kid)
}

async fn spawn_rotating_oidc_provider() -> (String, Vec<u8>, Vec<u8>, std::sync::Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind rotating OIDC provider");
    let issuer = format!("http://{}", listener.local_addr().expect("OIDC provider address"));
    let discovery_issuer = issuer.clone();
    let discovery_jwks_uri = format!("{issuer}/jwks");
    let (old_private_key, old_jwk) = test_key_with_id("old-key");
    let (new_private_key, new_jwk) = alternate_test_key_with_id("new-key");
    let jwks_requests = std::sync::Arc::new(AtomicUsize::new(0));
    let observed_jwks_requests = std::sync::Arc::clone(&jwks_requests);

    let provider = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let issuer = discovery_issuer.clone();
                let jwks_uri = discovery_jwks_uri.clone();
                async move { Json(json!({"issuer": issuer, "jwks_uri": jwks_uri})) }
            }),
        )
        .route(
            "/jwks",
            get(move || {
                let old_jwk = old_jwk.clone();
                let new_jwk = new_jwk.clone();
                let observed_jwks_requests = std::sync::Arc::clone(&observed_jwks_requests);
                async move {
                    let request = observed_jwks_requests.fetch_add(1, Ordering::Relaxed);
                    let (cache_control, jwk) = if request == 0 {
                        ("max-age=0", old_jwk)
                    } else {
                        ("max-age=0", new_jwk)
                    };
                    (
                        [(reqwest::header::CACHE_CONTROL, cache_control)],
                        Json(json!({"keys": [jwk]})),
                    )
                }
            }),
        );
    let handle = tokio::spawn(async move {
        axum::serve(listener, provider)
            .await
            .expect("serve rotating OIDC provider");
    });

    (issuer, old_private_key, new_private_key, jwks_requests, handle)
}

async fn spawn_failing_refresh_provider() -> (String, Vec<u8>, std::sync::Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind failing OIDC provider");
    let issuer = format!("http://{}", listener.local_addr().expect("OIDC provider address"));
    let discovery_issuer = issuer.clone();
    let discovery_jwks_uri = format!("{issuer}/jwks");
    let (private_key, jwk) = test_key();
    let jwks_requests = std::sync::Arc::new(AtomicUsize::new(0));
    let observed_jwks_requests = std::sync::Arc::clone(&jwks_requests);

    let provider = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let issuer = discovery_issuer.clone();
                let jwks_uri = discovery_jwks_uri.clone();
                async move { Json(json!({"issuer": issuer, "jwks_uri": jwks_uri})) }
            }),
        )
        .route(
            "/jwks",
            get(move || {
                let jwk = jwk.clone();
                let observed_jwks_requests = std::sync::Arc::clone(&observed_jwks_requests);
                async move {
                    if observed_jwks_requests.fetch_add(1, Ordering::Relaxed) == 0 {
                        (
                            [(reqwest::header::CACHE_CONTROL, "max-age=0")],
                            Json(json!({"keys": [jwk]})),
                        )
                            .into_response()
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    }
                }
            }),
        );
    let handle = tokio::spawn(async move {
        axum::serve(listener, provider)
            .await
            .expect("serve failing OIDC provider");
    });

    (issuer, private_key, jwks_requests, handle)
}

async fn spawn_metadata_provider(build_body: impl FnOnce(&str) -> String) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind metadata provider");
    let issuer = format!("http://{}", listener.local_addr().expect("metadata provider address"));
    let body = std::sync::Arc::new(build_body(&issuer));
    let provider = Router::new().route(
        "/.well-known/openid-configuration",
        get(move || {
            let body = std::sync::Arc::clone(&body);
            async move { ([(reqwest::header::CONTENT_TYPE, "application/json")], body.to_string()) }
        }),
    );
    let handle = tokio::spawn(async move {
        axum::serve(listener, provider).await.expect("serve metadata provider");
    });
    (issuer, handle)
}

async fn spawn_chunked_metadata_provider() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind metadata provider");
    let issuer = format!("http://{}", listener.local_addr().expect("metadata provider address"));
    let provider = Router::new().route(
        "/.well-known/openid-configuration",
        get(|| async {
            let chunks = stream::iter([
                Ok::<_, std::convert::Infallible>(Bytes::from(vec![b' '; 768 * 1024])),
                Ok(Bytes::from(vec![b' '; 768 * 1024])),
            ]);
            Response::builder()
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(Body::from_stream(chunks))
                .expect("chunked metadata response")
        }),
    );
    let handle = tokio::spawn(async move {
        axum::serve(listener, provider).await.expect("serve metadata provider");
    });
    (issuer, handle)
}

async fn spawn_oidc_provider() -> (
    String,
    Vec<u8>,
    Vec<u8>,
    std::sync::Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    spawn_oidc_provider_with_algorithm(KeyAlgorithm::RS256).await
}

async fn spawn_oidc_provider_with_algorithm(
    key_algorithm: KeyAlgorithm,
) -> (
    String,
    Vec<u8>,
    Vec<u8>,
    std::sync::Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind OIDC provider");
    let issuer = format!("http://{}", listener.local_addr().expect("OIDC provider address"));
    let discovery_issuer = issuer.clone();
    let discovery_jwks_uri = format!("{issuer}/jwks");
    let (private_key_der, mut jwk) = test_key();
    jwk["alg"] = Value::String(
        match key_algorithm {
            KeyAlgorithm::RS256 => "RS256",
            KeyAlgorithm::RS512 => "RS512",
            _ => panic!("test provider only supports RS256 and RS512 metadata"),
        }
        .to_owned(),
    );
    let public_jwk = serde_json::to_vec(&jwk).expect("serialize public test JWK");
    let jwks_requests = std::sync::Arc::new(AtomicUsize::new(0));
    let observed_jwks_requests = std::sync::Arc::clone(&jwks_requests);

    let provider = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let issuer = discovery_issuer.clone();
                let jwks_uri = discovery_jwks_uri.clone();
                async move {
                    Json(json!({
                        "issuer": issuer,
                        "jwks_uri": jwks_uri
                    }))
                }
            }),
        )
        .route(
            "/jwks",
            get(move || {
                let jwk = jwk.clone();
                let observed_jwks_requests = std::sync::Arc::clone(&observed_jwks_requests);
                async move {
                    observed_jwks_requests.fetch_add(1, Ordering::Relaxed);
                    Json(json!({
                        "keys": [jwk]
                    }))
                }
            }),
        );
    let handle = tokio::spawn(async move {
        axum::serve(listener, provider).await.expect("serve OIDC provider");
    });

    (issuer, private_key_der, public_jwk, jwks_requests, handle)
}

fn identity_token(issuer: &str, audience: &str, expires_at: u64, kid: &str, private_key_der: &[u8]) -> String {
    #[derive(Serialize)]
    struct Claims<'a> {
        iss: &'a str,
        sub: &'a str,
        aud: &'a str,
        exp: u64,
    }

    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_owned());
    encode(
        &header,
        &Claims {
            iss: issuer,
            sub: "github-user-123",
            aud: audience,
            exp: expires_at,
        },
        &EncodingKey::from_rsa_der(private_key_der),
    )
    .expect("encode test identity token")
}

fn identity_token_with_audiences(
    issuer: &str,
    audiences: &[&str],
    authorized_party: Option<&str>,
    private_key_der: &[u8],
) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".to_owned());
    encode(
        &header,
        &json!({
            "iss": issuer,
            "sub": "github-user-123",
            "aud": audiences,
            "azp": authorized_party,
            "exp": jsonwebtoken::get_current_timestamp() + 300
        }),
        &EncodingKey::from_rsa_der(private_key_der),
    )
    .expect("encode multi-audience identity token")
}

fn identity_token_with_authorized_party(
    issuer: &str,
    audience: &str,
    authorized_party: &str,
    private_key_der: &[u8],
) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".to_owned());
    encode(
        &header,
        &json!({
            "iss": issuer,
            "sub": "github-user-123",
            "aud": audience,
            "azp": authorized_party,
            "exp": jsonwebtoken::get_current_timestamp() + 300
        }),
        &EncodingKey::from_rsa_der(private_key_der),
    )
    .expect("encode identity token with authorized party")
}

fn custom_identity_token(header: &Header, claims: &Value, private_key_der: &[u8]) -> String {
    encode(header, claims, &EncodingKey::from_rsa_der(private_key_der)).expect("encode custom identity token")
}

/// A verified principal that differs from the default test identity only by subject.
fn other_principal_token(issuer: &str, private_key_der: &[u8]) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".to_owned());
    custom_identity_token(
        &header,
        &json!({
            "iss": issuer,
            "sub": "github-user-456",
            "aud": TEST_AUDIENCE,
            "exp": jsonwebtoken::get_current_timestamp() + 300
        }),
        private_key_der,
    )
}

fn hmac_identity_token(issuer: &str, audience: &str, secret: &[u8]) -> String {
    #[derive(Serialize)]
    struct Claims<'a> {
        iss: &'a str,
        sub: &'a str,
        aud: &'a str,
        exp: u64,
    }

    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some("test-key".to_owned());
    encode(
        &header,
        &Claims {
            iss: issuer,
            sub: "github-user-123",
            aud: audience,
            exp: jsonwebtoken::get_current_timestamp() + 300,
        },
        &EncodingKey::from_secret(secret),
    )
    .expect("encode test HMAC identity token")
}

async fn spawn_models_upstream() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Option<HeaderMap>>>,
    tokio::task::JoinHandle<()>,
) {
    let observed_headers = std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_headers = std::sync::Arc::clone(&observed_headers);
    let upstream = Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let captured_headers = std::sync::Arc::clone(&captured_headers);
            async move {
                *captured_headers.lock().expect("capture headers") = Some(headers);
                Json(json!({"object": "list", "data": []}))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
    let address = listener.local_addr().expect("upstream address");
    let handle = tokio::spawn(async move {
        axum::serve(listener, upstream).await.expect("serve upstream");
    });
    (format!("http://{address}"), observed_headers, handle)
}

async fn spawn_anthropic_upstream() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Option<HeaderMap>>>,
    tokio::task::JoinHandle<()>,
) {
    let observed_headers = std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_headers = std::sync::Arc::clone(&observed_headers);
    let upstream = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap| {
            let captured_headers = std::sync::Arc::clone(&captured_headers);
            async move {
                *captured_headers.lock().expect("capture headers") = Some(headers);
                Json(json!({
                    "id": "msg_test",
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": "test-model",
                    "stop_reason": "end_turn",
                    "stop_sequence": null,
                    "usage": {"input_tokens": 0, "output_tokens": 0}
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
    let address = listener.local_addr().expect("upstream address");
    let handle = tokio::spawn(async move {
        axum::serve(listener, upstream).await.expect("serve upstream");
    });
    (format!("http://{address}"), observed_headers, handle)
}

#[tokio::test]
async fn configured_oidc_rejects_missing_bearer_before_upstream() {
    let (issuer, _private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;

    let response = reqwest::get(format!("http://{}/v1/models", gateway.address))
        .await
        .expect("request gateway");

    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body = response.json::<Value>().await.expect("JSON error body");
    assert_eq!(body["error"]["code"], "missing_bearer_token");

    let health = reqwest::get(format!("http://{}/health", gateway.address))
        .await
        .expect("request health");
    assert_eq!(health.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn configured_oidc_rejects_invalid_bearer_before_upstream() {
    let (issuer, _private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;

    let response = reqwest::Client::new()
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth("not-a-jwt")
        .send()
        .await
        .expect("request gateway");

    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body = response.json::<Value>().await.expect("JSON error body");
    assert_eq!(body["error"]["code"], "invalid_token");

    let messages_response = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gateway.address))
        .bearer_auth("not-a-jwt")
        .send()
        .await
        .expect("request Messages API");
    assert_eq!(messages_response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let messages_body = messages_response.json::<Value>().await.expect("JSON error body");
    assert_eq!(messages_body["type"], "error");
    assert_eq!(messages_body["error"]["type"], "authentication_error");
}

#[tokio::test]
async fn configured_oidc_rejects_hmac_tokens_signed_with_public_key_material() {
    let (issuer, _private_key, public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;

    let response = reqwest::Client::new()
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(hmac_identity_token(&issuer, "agentic-api", &public_jwk))
        .send()
        .await
        .expect("request gateway");

    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let body = response.json::<Value>().await.expect("JSON error body");
    assert_eq!(body["error"]["code"], "invalid_token");
}

#[tokio::test]
async fn configured_oidc_rejects_token_and_jwk_algorithm_mismatch() {
    let (issuer, private_key, _public_jwk, _jwks_requests, _provider) =
        spawn_oidc_provider_with_algorithm(KeyAlgorithm::RS512).await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;

    let response = reqwest::Client::new()
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(identity_token(
            &issuer,
            TEST_AUDIENCE,
            jsonwebtoken::get_current_timestamp() + 300,
            "test-key",
            &private_key,
        ))
        .send()
        .await
        .expect("algorithm-mismatch request");

    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn configured_oidc_accepts_valid_identity_and_uses_service_upstream_credential() {
    let (issuer, private_key_der, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let (upstream_url, observed_headers, _upstream) = spawn_models_upstream().await;
    let gateway = spawn_gateway(authenticator, &upstream_url).await;
    let identity_token = identity_token(
        &issuer,
        "agentic-api",
        jsonwebtoken::get_current_timestamp() + 300,
        "test-key",
        &private_key_der,
    );
    let mut identity_headers = HeaderMap::new();
    identity_headers.append("x-api-key", HeaderValue::from_static("distinct-upstream-key"));

    let response = reqwest::Client::new()
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(&identity_token)
        .headers(identity_headers)
        .send()
        .await
        .expect("request gateway");

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let headers = observed_headers
        .lock()
        .expect("read captured headers")
        .clone()
        .expect("upstream request");
    assert_eq!(
        headers
            .get(reqwest::header::AUTHORIZATION)
            .expect("service credential")
            .to_str()
            .expect("valid authorization"),
        "Bearer test-key"
    );
    assert!(
        headers.get("x-api-key").is_none(),
        "caller-supplied OpenAI API key must not reach the upstream"
    );
}

#[tokio::test]
async fn rate_limits_key_oidc_callers_by_subject_not_token() {
    let (issuer, private_key_der, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let (upstream_url, _observed_headers, _upstream) = spawn_models_upstream().await;
    let one_per_minute =
        agentic_server::rate_limit::RateLimitConfig::new(std::num::NonZeroU32::MIN, None).expect("valid rate limit");
    let gateway = spawn_rate_limited_gateway(authenticator, &upstream_url, one_per_minute).await;
    let now = jsonwebtoken::get_current_timestamp();
    let token = |subject: &str, expires_in: u64| {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test-key".to_owned());
        custom_identity_token(
            &header,
            &json!({"iss": issuer, "sub": subject, "aud": "agentic-api", "exp": now + expires_in}),
            &private_key_der,
        )
    };
    let status = |token: String| {
        let url = format!("http://{}/v1/models", gateway.address);
        async move {
            reqwest::Client::new()
                .get(url)
                .bearer_auth(token)
                .send()
                .await
                .expect("request gateway")
                .status()
        }
    };

    assert_eq!(status(token("alice", 300)).await, reqwest::StatusCode::OK);
    assert_eq!(
        status(token("alice", 301)).await,
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "a different token for the same subject shares its bucket"
    );
    assert_eq!(
        status(token("bob", 300)).await,
        reqwest::StatusCode::OK,
        "another subject has its own bucket"
    );
}

#[tokio::test]
async fn configured_oidc_preserves_distinct_anthropic_upstream_credential() {
    let (issuer, private_key_der, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let (upstream_url, observed_headers, _upstream) = spawn_anthropic_upstream().await;
    let gateway = spawn_gateway(authenticator, &upstream_url).await;
    let identity_token = identity_token(
        &issuer,
        TEST_AUDIENCE,
        jsonwebtoken::get_current_timestamp() + 300,
        "test-key",
        &private_key_der,
    );

    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gateway.address))
        .bearer_auth(identity_token)
        .header("x-api-key", "distinct-upstream-key")
        .json(&json!({"model": "test-model", "max_tokens": 1, "messages": []}))
        .send()
        .await
        .expect("request gateway");

    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let headers = observed_headers
        .lock()
        .expect("read captured headers")
        .clone()
        .expect("upstream request");
    assert_eq!(
        headers.get("x-api-key"),
        Some(&HeaderValue::from_static("distinct-upstream-key"))
    );
    assert!(headers.get(reqwest::header::AUTHORIZATION).is_none());
}

#[tokio::test]
async fn messages_session_id_is_scoped_to_the_authenticated_principal() {
    use agentic_core::types::session_id::{ScopedSessionId, SessionTenant};

    let (issuer, private_key_der, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let (upstream_url, observed_headers, _upstream) = spawn_anthropic_upstream().await;
    let gateway = spawn_gateway(authenticator, &upstream_url).await;
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".to_owned());
    let expires_at = jsonwebtoken::get_current_timestamp() + 300;

    let mut forwarded = Vec::new();
    for subject in ["user-a", "user-b", "user-a"] {
        let token = custom_identity_token(
            &header,
            &json!({"iss": issuer, "sub": subject, "aud": TEST_AUDIENCE, "exp": expires_at}),
            &private_key_der,
        );
        let response = reqwest::Client::new()
            .post(format!("http://{}/v1/messages", gateway.address))
            .bearer_auth(token)
            .header("x-claude-code-session-id", "shared-client-session")
            .header("x-session-id", "shared-client-session")
            .json(&json!({"model": "test-model", "max_tokens": 1, "messages": []}))
            .send()
            .await
            .expect("request gateway");
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{subject}");
        let headers = observed_headers
            .lock()
            .expect("read captured headers")
            .take()
            .expect("upstream request");
        assert_eq!(
            headers.get("x-claude-code-session-id"),
            Some(&HeaderValue::from_static("shared-client-session"))
        );
        let values: Vec<_> = headers.get_all("x-session-id").iter().cloned().collect();
        assert_eq!(values.len(), 1, "{subject}: exactly one forwarded session id");
        forwarded.push(values[0].clone());
    }

    let user_a = ScopedSessionId::new(
        SessionTenant::Principal {
            issuer: &issuer,
            subject: "user-a",
        },
        "shared-client-session",
    );
    assert_eq!(forwarded[0], user_a.as_str());
    assert_eq!(forwarded[0], forwarded[2], "the same principal keeps its session");
    assert_ne!(forwarded[0], forwarded[1], "principals never share a session");
    assert_ne!(
        forwarded[0],
        ScopedSessionId::new(SessionTenant::Default, "shared-client-session").as_str(),
        "a principal's session is not the default tenant's"
    );
}

#[tokio::test]
async fn configured_oidc_rejects_wrong_issuer_audience_and_expired_tokens() {
    let (issuer, private_key_der, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;
    let now = jsonwebtoken::get_current_timestamp();
    let invalid_claims = [
        ("https://other-issuer.example", "agentic-api", now + 300),
        (issuer.as_str(), "other-audience", now + 300),
        (issuer.as_str(), "agentic-api", now - 120),
    ];

    for (token_issuer, audience, expires_at) in invalid_claims {
        let response = reqwest::Client::new()
            .get(format!("http://{}/v1/models", gateway.address))
            .bearer_auth(identity_token(
                token_issuer,
                audience,
                expires_at,
                "test-key",
                &private_key_der,
            ))
            .send()
            .await
            .expect("request gateway");

        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body = response.json::<Value>().await.expect("JSON error body");
        assert_eq!(body["error"]["code"], "invalid_token");
    }
}

#[tokio::test]
async fn configured_oidc_rejects_missing_claims_empty_subject_future_nbf_and_bad_signature() {
    let (issuer, private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let (other_private_key, _) = alternate_test_key_with_id("test-key");
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;
    let now = jsonwebtoken::get_current_timestamp();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".to_owned());
    let valid_claims = json!({
        "iss": issuer,
        "sub": "github-user-123",
        "aud": "agentic-api",
        "exp": now + 300
    });
    let mut missing_kid_header = Header::new(Algorithm::RS256);
    missing_kid_header.kid = None;
    let cases = [
        custom_identity_token(&missing_kid_header, &valid_claims, &private_key),
        custom_identity_token(
            &header,
            &json!({"iss": issuer, "sub": "", "aud": "agentic-api", "exp": now + 300}),
            &private_key,
        ),
        custom_identity_token(
            &header,
            &json!({
                "iss": issuer,
                "sub": "github-user-123",
                "aud": "agentic-api",
                "exp": now + 300,
                "nbf": now + 300
            }),
            &private_key,
        ),
        custom_identity_token(
            &header,
            &json!({"iss": issuer, "sub": "github-user-123", "aud": "agentic-api"}),
            &private_key,
        ),
        custom_identity_token(&header, &valid_claims, &other_private_key),
    ];

    for token in cases {
        let response = reqwest::Client::new()
            .get(format!("http://{}/v1/models", gateway.address))
            .bearer_auth(token)
            .send()
            .await
            .expect("invalid token request");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn unknown_key_ids_do_not_refresh_jwks_during_cooldown() {
    let (issuer, private_key_der, _public_jwk, jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    assert_eq!(jwks_requests.load(Ordering::Relaxed), 1);
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;
    let expires_at = jsonwebtoken::get_current_timestamp() + 300;

    for kid in ["unknown-key-1", "unknown-key-2"] {
        let response = reqwest::Client::new()
            .get(format!("http://{}/v1/models", gateway.address))
            .bearer_auth(identity_token(
                &issuer,
                "agentic-api",
                expires_at,
                kid,
                &private_key_der,
            ))
            .send()
            .await
            .expect("request gateway");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    assert_eq!(jwks_requests.load(Ordering::Relaxed), 1);
}

#[test]
fn oidc_configuration_enforces_secure_endpoints_and_nonempty_audience() {
    for issuer in ["https://issuer.example", "http://127.0.0.1:8080", "http://[::1]:8080"] {
        OidcConfig::new(issuer, "agentic-api").expect("accepted issuer");
    }

    for issuer in [
        "http://localhost:8080",
        "http://192.0.2.1:8080",
        "https://issuer.example?tenant=one",
        "https://issuer.example#fragment",
    ] {
        assert!(
            OidcConfig::new(issuer, "agentic-api").is_err(),
            "{issuer} must be rejected"
        );
    }
    assert!(OidcConfig::new("https://issuer.example", " \t").is_err());
}

#[tokio::test]
async fn discovery_rejects_mismatched_issuer_insecure_jwks_and_oversized_metadata() {
    let (issuer, _provider) = spawn_metadata_provider(|_| {
        json!({
            "issuer": "https://other-issuer.example",
            "jwks_uri": "https://other-issuer.example/jwks"
        })
        .to_string()
    })
    .await;
    assert!(matches!(
        OidcAuthenticator::discover(OidcConfig::new(&issuer, TEST_AUDIENCE).expect("OIDC config")).await,
        Err(OidcAuthError::IssuerMismatch { .. })
    ));

    let (issuer, _provider) = spawn_metadata_provider(|issuer| {
        json!({
            "issuer": issuer,
            "jwks_uri": "http://192.0.2.1/jwks"
        })
        .to_string()
    })
    .await;
    assert!(matches!(
        OidcAuthenticator::discover(OidcConfig::new(&issuer, TEST_AUDIENCE).expect("OIDC config")).await,
        Err(OidcAuthError::InsecureJwksUri)
    ));

    let (issuer, _provider) = spawn_metadata_provider(|_| " ".repeat(1024 * 1024 + 1)).await;
    assert!(matches!(
        OidcAuthenticator::discover(OidcConfig::new(&issuer, TEST_AUDIENCE).expect("OIDC config")).await,
        Err(OidcAuthError::ProviderResponseTooLarge)
    ));

    let (issuer, _provider) = spawn_chunked_metadata_provider().await;
    assert!(matches!(
        OidcAuthenticator::discover(OidcConfig::new(&issuer, TEST_AUDIENCE).expect("OIDC config")).await,
        Err(OidcAuthError::ProviderResponseTooLarge)
    ));
}

#[tokio::test]
async fn zero_ttl_rotated_jwks_is_coalesced_and_revokes_the_old_key() {
    let (issuer, old_private_key, new_private_key, jwks_requests, _provider) = spawn_rotating_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    assert_eq!(jwks_requests.load(Ordering::Relaxed), 1);
    let (upstream_url, _observed_headers, _upstream) = spawn_models_upstream().await;
    let gateway = spawn_gateway(authenticator, &upstream_url).await;
    let expires_at = jsonwebtoken::get_current_timestamp() + 300;
    let new_token = identity_token(&issuer, "agentic-api", expires_at, "new-key", &new_private_key);
    let client = reqwest::Client::new();

    let first = client
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(&new_token)
        .send();
    let second = client
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(&new_token)
        .send();
    let (first, second) = tokio::join!(first, second);
    assert_eq!(
        first.expect("first rotated-key request").status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        second.expect("second rotated-key request").status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(jwks_requests.load(Ordering::Relaxed), 2);

    let cached = client
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(&new_token)
        .send()
        .await
        .expect("cached rotated-key request");
    assert_eq!(cached.status(), reqwest::StatusCode::OK);
    assert_eq!(jwks_requests.load(Ordering::Relaxed), 2);

    let revoked = client
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(identity_token(
            &issuer,
            "agentic-api",
            expires_at,
            "old-key",
            &old_private_key,
        ))
        .send()
        .await
        .expect("revoked-key request");
    assert_eq!(revoked.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn jwks_refresh_failure_returns_protocol_specific_service_errors() {
    let (issuer, private_key, jwks_requests, _provider) = spawn_failing_refresh_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;
    let token = identity_token(
        &issuer,
        "agentic-api",
        jsonwebtoken::get_current_timestamp() + 300,
        "test-key",
        &private_key,
    );
    let client = reqwest::Client::new();

    let openai_response = client
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(&token)
        .send();
    let anthropic_response = client
        .post(format!("http://{}/v1/messages", gateway.address))
        .bearer_auth(&token)
        .send();
    let (response, anthropic_response) = tokio::join!(openai_response, anthropic_response);
    let response = response.expect("OpenAI-style dependency failure");
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get(reqwest::header::WWW_AUTHENTICATE).is_none());
    let body = response.json::<Value>().await.expect("OpenAI service error");
    assert_eq!(body["error"]["code"], "authentication_service_unavailable");

    let response = anthropic_response.expect("Anthropic-style dependency failure");
    assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body = response.json::<Value>().await.expect("Anthropic service error");
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(jwks_requests.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn tokens_require_only_trusted_audiences_and_matching_authorized_party() {
    let (issuer, private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let (upstream_url, _observed_headers, _upstream) = spawn_models_upstream().await;
    let gateway = spawn_gateway(authenticator, &upstream_url).await;

    for (audiences, authorized_party, expected_status) in [
        (&["agentic-api"][..], None, reqwest::StatusCode::OK),
        (&["agentic-api"][..], Some("agentic-api"), reqwest::StatusCode::OK),
        (
            &["agentic-api"][..],
            Some("other-client"),
            reqwest::StatusCode::UNAUTHORIZED,
        ),
        (
            &["agentic-api", "other-client"][..],
            Some("agentic-api"),
            reqwest::StatusCode::UNAUTHORIZED,
        ),
        (
            &["agentic-api", "other-client"][..],
            None,
            reqwest::StatusCode::UNAUTHORIZED,
        ),
    ] {
        let response = reqwest::Client::new()
            .get(format!("http://{}/v1/models", gateway.address))
            .bearer_auth(identity_token_with_audiences(
                &issuer,
                audiences,
                authorized_party,
                &private_key,
            ))
            .send()
            .await
            .expect("multi-audience request");
        assert_eq!(response.status(), expected_status);
    }

    let scalar_audience_with_conflicting_party = reqwest::Client::new()
        .get(format!("http://{}/v1/models", gateway.address))
        .bearer_auth(identity_token_with_authorized_party(
            &issuer,
            TEST_AUDIENCE,
            "other-client",
            &private_key,
        ))
        .send()
        .await
        .expect("scalar-audience request");
    assert_eq!(
        scalar_audience_with_conflicting_party.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn authenticated_principal_is_inserted_and_identity_header_is_removed() {
    let (issuer, private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let router = Router::new()
        .route(
            "/v1/principal",
            get(
                |Extension(principal): Extension<AuthenticatedPrincipal>, headers: HeaderMap| async move {
                    Json(json!({
                        "issuer": principal.issuer(),
                        "subject": principal.subject(),
                        "authorization_present": headers.contains_key(reqwest::header::AUTHORIZATION)
                    }))
                },
            ),
        )
        .route_layer(middleware::from_fn_with_state(authenticator, require_oidc));
    let gateway = spawn_router(router).await;

    let response = reqwest::Client::new()
        .get(format!("http://{}/v1/principal", gateway.address))
        .bearer_auth(identity_token(
            &issuer,
            "agentic-api",
            jsonwebtoken::get_current_timestamp() + 300,
            "test-key",
            &private_key,
        ))
        .send()
        .await
        .expect("principal request");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let body = response.json::<Value>().await.expect("principal JSON");
    assert_eq!(body["issuer"], issuer);
    assert_eq!(body["subject"], "github-user-123");
    assert_eq!(body["authorization_present"], false);
}

#[tokio::test]
async fn history_stores_are_scoped_to_the_authenticated_principal() {
    let (issuer, key, _, _, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let mut config = test_config("http://127.0.0.1:9");
    config.db_url = Some("sqlite://?mode=memory".into());
    let mut state = test_state(&config).await;
    state.exec_ctx = std::sync::Arc::new(ExecutionContext::from_config(&config).await.unwrap());
    let gateway = spawn_router(build_router_with_auth(
        state,
        &ServerConfig::from_env(),
        Some(authenticator),
    ))
    .await;
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".to_owned());
    let expires = jsonwebtoken::get_current_timestamp() + 300;
    let [owner, other] = ["owner", "other"].map(|subject| {
        custom_identity_token(
            &header,
            &json!({"iss": issuer, "sub": subject, "aud": TEST_AUDIENCE, "exp": expires}),
            &key,
        )
    });
    let client = reqwest::Client::new();
    let stores = format!("http://{}/v1/agents/history_stores", gateway.address);
    let created: Value = client
        .post(&stores)
        .bearer_auth(&owner)
        .json(&json!({"name": "private"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let path = format!("{stores}/{}", created["id"].as_str().unwrap());
    let list: Value = client
        .get(&stores)
        .bearer_auth(&other)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["data"], json!([]));
    for (request, status) in [
        (client.get(&path), StatusCode::NOT_FOUND),
        (client.get(format!("{path}/sessions")), StatusCode::NOT_FOUND),
        (
            client.post(&path).json(&json!({"name": "changed"})),
            StatusCode::NOT_FOUND,
        ),
        (client.delete(&path), StatusCode::NOT_FOUND),
        (
            client
                .post(format!("http://{}/v1/agents/sessions", gateway.address))
                .json(&json!({
                    "agent":{"model":"test-model","tools":[{"type":"history","store_id":created["id"]}]},
                    "input":"Read history."
                })),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = request.bearer_auth(&other).send().await.unwrap();
        assert_eq!(response.status(), status, "{}", response.url());
    }
    let after: Value = client
        .get(&path)
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after, created);
}

#[tokio::test]
async fn every_v1_route_rejects_missing_credentials() {
    let (issuer, _private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;
    let client = reqwest::Client::new();

    for path in [
        "/v1/agents/history_stores",
        "/v1/agents/memory_stores",
        "/v1/audio/transcriptions",
        "/v1/audio/translations",
        "/v1/chat/completions",
        "/v1/completions",
        "/v1/conversations",
        "/v1/embeddings",
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1/responses",
        "/v1/responses/compact",
    ] {
        let response = client
            .post(format!("http://{}{path}", gateway.address))
            .send()
            .await
            .expect("protected POST");
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED, "{path}");
    }
    for path in ["/v1/models", "/v1/models/org/model"] {
        let models = client
            .get(format!("http://{}{path}", gateway.address))
            .send()
            .await
            .expect("protected models request");
        assert_eq!(models.status(), reqwest::StatusCode::UNAUTHORIZED, "{path}");
    }
    let retrieved = client
        .get(format!("http://{}/v1/responses/resp_private", gateway.address))
        .send()
        .await
        .expect("protected response retrieval");
    assert_eq!(retrieved.status(), reqwest::StatusCode::UNAUTHORIZED);

    let websocket_error = tokio_tungstenite::connect_async(format!("ws://{}/v1/responses", gateway.address))
        .await
        .expect_err("missing bearer must reject WebSocket upgrade");
    match websocket_error {
        tokio_tungstenite::tungstenite::Error::Http(response) => {
            assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        }
        error => panic!("unexpected WebSocket error: {error}"),
    }

    let ready = client
        .get(format!("http://{}/ready", gateway.address))
        .send()
        .await
        .expect("public readiness request");
    assert_ne!(ready.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn authenticated_websocket_rechecks_queued_named_lane_after_identity_expiry() {
    assert_queued_request_rejected_after_expiry(Some("queued-lane")).await;
}

#[tokio::test]
async fn authenticated_websocket_rechecks_queued_default_lane_after_identity_expiry() {
    assert_queued_request_rejected_after_expiry(None).await;
}

async fn assert_queued_request_rejected_after_expiry(stream_id: Option<&str>) {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    let (issuer, private_key, _, _, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream = spawn_router(Router::new().route(
        "/v1/responses",
        post({
            let arrived = Arc::clone(&arrived);
            let release = Arc::clone(&release);
            let calls = Arc::clone(&calls);
            move |_body: Bytes| {
                let arrived = Arc::clone(&arrived);
                let release = Arc::clone(&release);
                let calls = Arc::clone(&calls);
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        arrived.notify_one();
                        release.notified().await;
                    }
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": {"message": "upstream unavailable"}})),
                    )
                }
            }
        }),
    ))
    .await;
    let gateway = spawn_gateway(authenticator, &format!("http://{}", upstream.address)).await;
    // Exercise expiry including the configured 60-second clock skew.
    let expires_at = jsonwebtoken::get_current_timestamp().saturating_sub(55);
    let token = identity_token(&issuer, TEST_AUDIENCE, expires_at, "test-key", &private_key);
    let mut request = format!("ws://{}/v1/responses", gateway.address)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        reqwest::header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let mut payload = json!({"type": "response.create", "model": "test-model", "input": "hello"});
    if let Some(stream_id) = stream_id {
        payload["stream_id"] = json!(stream_id);
    }
    ws.send(TungsteniteMessage::Text(payload.to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), arrived.notified())
        .await
        .expect("first request reached inference");
    ws.send(TungsteniteMessage::Text(payload.to_string().into()))
        .await
        .unwrap();
    ws.send(TungsteniteMessage::Ping(vec![1].into())).await.unwrap();
    // The pong proves the server read the second request while the first is gated.
    let pong = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(pong, TungsteniteMessage::Pong(_)));
    assert!(
        jsonwebtoken::get_current_timestamp() <= expires_at + 60,
        "requests must queue before expiry"
    );
    while jsonwebtoken::get_current_timestamp() <= expires_at + 60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    release.notify_one();
    let mut events = Vec::new();
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        events.push(serde_json::from_str::<Value>(&frame.into_text().unwrap()).unwrap());
    }
    assert_eq!(events[0]["status"], 503);
    assert_eq!(
        events[1]["code"], "invalid_token",
        "queued work must be rejected at dispatch"
    );
    assert_eq!(events[1].get("stream_id").and_then(Value::as_str), stream_id);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "expired queued work must never reach inference"
    );
}

#[tokio::test]
async fn authenticated_websocket_rejects_requests_after_identity_expiry() {
    let (issuer, private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;
    let expires_at = jsonwebtoken::get_current_timestamp().saturating_sub(50);
    let token = identity_token(&issuer, TEST_AUDIENCE, expires_at, "test-key", &private_key);
    let mut request = format!("ws://{}/v1/responses", gateway.address)
        .into_client_request()
        .expect("WebSocket request");
    request.headers_mut().insert(
        reqwest::header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("identity header"),
    );
    let (mut websocket, _response) = tokio_tungstenite::connect_async(request)
        .await
        .expect("authenticated WebSocket upgrade");

    while jsonwebtoken::get_current_timestamp() <= expires_at.saturating_add(60) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    websocket
        .send(TungsteniteMessage::Text(
            json!({
                "type": "response.create",
                "stream_id": "expired-lane",
                "response": {"input": "must not run"}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send post-expiry request");
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), websocket.next())
        .await
        .expect("expiry event must arrive promptly")
        .expect("expiry event")
        .expect("valid expiry frame")
        .into_text()
        .expect("text expiry frame");
    assert_eq!(
        serde_json::from_str::<Value>(&event).expect("expiry event JSON"),
        json!({
            "type": "error",
            "code": "invalid_token",
            "message": "OIDC bearer token expired",
            "param": null,
            "sequence_number": 0,
            "stream_id": "expired-lane"
        })
    );
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), websocket.next())
            .await
            .expect("WebSocket must close promptly after expiry"),
        Some(Ok(TungsteniteMessage::Close(_))) | None
    ));
}

#[tokio::test]
async fn anthropic_authentication_errors_include_matching_request_id() {
    let (issuer, _private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let gateway = spawn_gateway(authenticator, "http://127.0.0.1:9").await;

    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gateway.address))
        .send()
        .await
        .expect("missing-credential Anthropic request");
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let request_id = response
        .headers()
        .get("request-id")
        .expect("Anthropic request-id header")
        .to_str()
        .expect("request ID must be ASCII")
        .to_owned();
    let body = response.json::<Value>().await.expect("Anthropic authentication error");

    assert!(request_id.starts_with("req_"));
    assert_eq!(body["request_id"], request_id);
    assert_eq!(body["error"]["type"], "authentication_error");
}

/// An OIDC gateway whose storage holds one response owned by the default test principal.
struct StoredOidcGateway {
    gateway: TestGateway,
    issuer: String,
    private_key: Vec<u8>,
    exec: std::sync::Arc<agentic_core::executor::ExecutionContext>,
    expected: Value,
}

#[derive(Clone, Copy)]
enum StoredResponseOwner {
    Principal,
    DefaultTenant,
}

async fn gateway_with_a_stored_response() -> StoredOidcGateway {
    gateway_with_stored_response(StoredResponseOwner::Principal).await
}

async fn gateway_with_stored_response(owner: StoredResponseOwner) -> StoredOidcGateway {
    let (issuer, private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let mut config = test_config("http://127.0.0.1:9");
    config.db_url = Some("sqlite://?mode=memory".into());
    let exec = std::sync::Arc::new(
        agentic_core::executor::ExecutionContext::from_config(&config)
            .await
            .unwrap(),
    );
    let snapshot = json!({
        "id": "resp_private", "object": "response", "created_at": 123,
        "model": "test-model", "status": "completed", "output": []
    });
    let payload: agentic_core::types::request_response::ResponsePayload = serde_json::from_value(snapshot).unwrap();
    let expected = serde_json::to_value(&payload).unwrap();
    let store = agentic_core::storage::ResponseStore::new(std::sync::Arc::new(exec.storage_pool().unwrap().clone()));
    let tenant = match owner {
        StoredResponseOwner::Principal => agentic_core::types::tenant::principal_tenant_id(&issuer, "github-user-123"),
        StoredResponseOwner::DefaultTenant => agentic_core::types::tenant::DEFAULT_TENANT_ID.to_owned(),
    };
    store
        .persist(
            &tenant,
            "resp_private",
            None,
            Vec::new(),
            Some(&payload),
            &agentic_core::storage::ResponseMetadata::default(),
        )
        .await
        .unwrap();
    let mut state = test_state(&config).await;
    state.exec_ctx = std::sync::Arc::clone(&exec);
    let gateway = spawn_router(build_router_with_auth(
        state,
        &ServerConfig::from_env(),
        Some(authenticator),
    ))
    .await;
    StoredOidcGateway {
        gateway,
        issuer,
        private_key,
        exec,
        expected,
    }
}

impl StoredOidcGateway {
    fn owner_token(&self) -> String {
        identity_token(
            &self.issuer,
            TEST_AUDIENCE,
            jsonwebtoken::get_current_timestamp() + 300,
            "test-key",
            &self.private_key,
        )
    }

    async fn close(self) {
        let Self { gateway, exec, .. } = self;
        drop(gateway);
        exec.storage_pool().unwrap().close().await;
    }
}

/// An OIDC gateway whose storage starts empty and whose upstream returns a completed response.
struct ConversationOidcGateway {
    gateway: TestGateway,
    issuer: String,
    private_key: Vec<u8>,
    exec: std::sync::Arc<agentic_core::executor::ExecutionContext>,
    upstream_calls: std::sync::Arc<AtomicUsize>,
}

async fn gateway_with_responses_upstream() -> ConversationOidcGateway {
    let upstream_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let captured_calls = std::sync::Arc::clone(&upstream_calls);
    let upstream = Router::new().route(
        "/v1/responses",
        post(move |Json(_request): Json<Value>| {
            let captured_calls = std::sync::Arc::clone(&captured_calls);
            async move {
                captured_calls.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id": "resp_upstream",
                    "object": "response",
                    "created_at": 123,
                    "model": "test-model",
                    "status": "completed",
                    "output": [{
                        "id": "msg_answer",
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": "hello"}]
                    }],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upstream");
    let address = listener.local_addr().expect("upstream address");
    tokio::spawn(async move { axum::serve(listener, upstream).await.expect("serve upstream") });

    let (issuer, private_key, _public_jwk, _jwks_requests, _provider) = spawn_oidc_provider().await;
    let authenticator = discover_test_authenticator(&issuer).await;
    let mut config = test_config(&format!("http://{address}"));
    config.db_url = Some("sqlite://?mode=memory".into());
    let exec = std::sync::Arc::new(
        agentic_core::executor::ExecutionContext::from_config(&config)
            .await
            .unwrap(),
    );
    let mut state = test_state(&config).await;
    state.exec_ctx = std::sync::Arc::clone(&exec);
    let gateway = spawn_router(build_router_with_auth(
        state,
        &ServerConfig::from_env(),
        Some(authenticator),
    ))
    .await;
    ConversationOidcGateway {
        gateway,
        issuer,
        private_key,
        exec,
        upstream_calls,
    }
}

impl ConversationOidcGateway {
    fn owner_token(&self) -> String {
        identity_token(
            &self.issuer,
            TEST_AUDIENCE,
            jsonwebtoken::get_current_timestamp() + 300,
            "test-key",
            &self.private_key,
        )
    }

    async fn close(self) {
        let Self { gateway, exec, .. } = self;
        drop(gateway);
        exec.storage_pool().unwrap().close().await;
    }
}

#[tokio::test]
async fn conversation_backed_response_is_owned_by_its_oidc_creator() {
    let fixture = gateway_with_responses_upstream().await;
    let client = reqwest::Client::new();
    let base = format!("http://{}", fixture.gateway.address);
    let owner = fixture.owner_token();
    let other = other_principal_token(&fixture.issuer, &fixture.private_key);

    let response = client
        .post(format!("{base}/v1/conversations"))
        .bearer_auth(&owner)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let conversation: Value = response.json().await.unwrap();
    let conversation_id = conversation["id"].as_str().expect("conversation id").to_owned();

    let response = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(&owner)
        .json(&json!({
            "model": "test-model",
            "input": "hello",
            "conversation": conversation_id,
            "store": true,
            "stream": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let created: Value = response.json().await.unwrap();
    let response_id = created["id"].as_str().expect("response id").to_owned();
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 1);

    let response = client
        .get(format!("{base}/v1/responses/{response_id}"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stored: Value = response.json().await.unwrap();
    assert_eq!(stored["id"], response_id);

    let response = client
        .get(format!("{base}/v1/conversations/{conversation_id}"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = client
        .get(format!("{base}/v1/conversations/{conversation_id}/items"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let items: Value = response.json().await.unwrap();
    assert!(!items["data"].as_array().expect("item data").is_empty());

    for (method, path) in [
        (reqwest::Method::GET, format!("/v1/conversations/{conversation_id}")),
        (
            reqwest::Method::GET,
            format!("/v1/conversations/{conversation_id}/items"),
        ),
        (reqwest::Method::DELETE, format!("/v1/conversations/{conversation_id}")),
        (reqwest::Method::GET, format!("/v1/responses/{response_id}")),
    ] {
        let response = client
            .request(method.clone(), format!("{base}{path}"))
            .bearer_auth(&other)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
    let response = client
        .post(format!("{base}/v1/conversations/{conversation_id}"))
        .bearer_auth(&other)
        .json(&json!({"metadata": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(&other)
        .json(&json!({
            "model": "test-model",
            "input": "cross tenant",
            "conversation": conversation_id,
            "store": true,
            "stream": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 1);
    fixture.close().await;
}

#[tokio::test]
async fn retrieval_uses_oidc_instead_of_the_configured_upstream_key() {
    let fixture = gateway_with_a_stored_response().await;
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/responses/resp_private", fixture.gateway.address);
    for token in ["test-key", "invalid-oidc-token"] {
        let response = client.get(&url).bearer_auth(token).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = client
        .get(&url)
        .bearer_auth(fixture.owner_token())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap(), fixture.expected);
    // Another authenticated principal does not own the stored response and cannot see it exists.
    let response = client
        .get(&url)
        .bearer_auth(other_principal_token(&fixture.issuer, &fixture.private_key))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    fixture.close().await;
}

#[tokio::test]
async fn pre_upgrade_response_is_recovered_by_operator_reassignment() {
    let fixture = gateway_with_stored_response(StoredResponseOwner::DefaultTenant).await;
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/responses/resp_private", fixture.gateway.address);
    let owner = fixture.owner_token();
    let continuation = |id: &str| {
        client
            .post(format!("http://{}/v1/responses", fixture.gateway.address))
            .bearer_auth(&owner)
            .json(&json!({"model": "test-model", "input": "continue", "previous_response_id": id}))
    };

    // Migration 0015 assigns rows written before tenant scoping to the default tenant, so the OIDC principal
    // receives not-found and cannot continue its own pre-upgrade response.
    let response = client.get(&url).bearer_auth(&owner).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = continuation("resp_private").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let tenant = agentic_core::types::tenant::principal_tenant_id(&fixture.issuer, "github-user-123");
    let store =
        agentic_core::storage::ResponseStore::new(std::sync::Arc::new(fixture.exec.storage_pool().unwrap().clone()));
    let moved = store
        .reassign_legacy_responses(&tenant, &["resp_private".to_owned()])
        .await
        .unwrap();
    assert_eq!(moved, vec!["resp_private".to_owned()]);

    let response = client.get(&url).bearer_auth(&owner).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().await.unwrap(), fixture.expected);
    // Continuation now reaches the (unreachable) upstream instead of failing storage lookup.
    let response = continuation("resp_private").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    // Reassignment does not expose the response to another principal.
    let response = client
        .get(&url)
        .bearer_auth(other_principal_token(&fixture.issuer, &fixture.private_key))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    fixture.close().await;
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn pre_upgrade_conversation_is_recovered_by_operator_reassignment() {
    let fixture = gateway_with_responses_upstream().await;
    let pool = std::sync::Arc::new(fixture.exec.storage_pool().unwrap().clone());
    let conversations = agentic_core::storage::ConversationStore::new(std::sync::Arc::clone(&pool));
    let conversation = conversations
        .create(
            "default_tenant",
            &agentic_core::types::conversations::ConversationMetadata::new(),
            &[],
        )
        .await
        .unwrap();
    let conversation_id = conversation.conversation_id.clone();
    let checkpoint = conversations
        .rehydrate("default_tenant", &conversation_id)
        .await
        .unwrap()
        .checkpoint;
    let snapshot: agentic_core::types::request_response::ResponsePayload = serde_json::from_value(json!({
        "id": "resp_legacy_turn", "object": "response", "created_at": 123,
        "model": "test-model", "status": "completed", "output": []
    }))
    .unwrap();
    let legacy_item: agentic_core::types::io::InOutItem = serde_json::from_value(json!({
        "type": "message", "role": "user", "content": "written before scoping"
    }))
    .unwrap();
    conversations
        .persist(
            "default_tenant",
            &conversation_id,
            &checkpoint,
            "resp_legacy_turn",
            vec![legacy_item],
            Some(&snapshot),
            &agentic_core::storage::ResponseMetadata::default(),
        )
        .await
        .unwrap();

    let client = reqwest::Client::new();
    let base = format!("http://{}", fixture.gateway.address);
    let owner = fixture.owner_token();
    let other = other_principal_token(&fixture.issuer, &fixture.private_key);
    let continuation = |token: &str| {
        client
            .post(format!("{base}/v1/responses"))
            .bearer_auth(token)
            .json(&json!({
                "model": "test-model",
                "input": "continue",
                "conversation": conversation_id,
                "store": true,
                "stream": false
            }))
    };
    let paths = [
        format!("/v1/conversations/{conversation_id}"),
        format!("/v1/conversations/{conversation_id}/items"),
        "/v1/responses/resp_legacy_turn".to_owned(),
    ];

    // The pre-upgrade conversation sits under default_tenant, so the owner sees not-found and cannot continue it.
    for path in &paths {
        let response = client
            .get(format!("{base}{path}"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let response = continuation(&owner).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 0);

    let tenant = agentic_core::types::tenant::principal_tenant_id(&fixture.issuer, "github-user-123");
    let moved = conversations
        .reassign_legacy_conversations(&tenant, std::slice::from_ref(&conversation_id))
        .await
        .unwrap();
    assert_eq!(moved.conversations, vec![conversation_id.clone()]);
    assert_eq!(moved.responses, vec!["resp_legacy_turn".to_owned()]);

    for path in &paths {
        let response = client
            .get(format!("{base}{path}"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
    let response = continuation(&owner).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 1);

    // Recovery does not expose the conversation, its items, or its turns to another principal.
    for path in &paths {
        let response = client
            .get(format!("{base}{path}"))
            .bearer_auth(&other)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let response = continuation(&other).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(fixture.upstream_calls.load(Ordering::SeqCst), 1);
    fixture.close().await;
}

#[tokio::test]
async fn cross_principal_requests_fail_before_inference_and_mutation() {
    let fixture = gateway_with_a_stored_response().await;
    let client = reqwest::Client::new();
    let base = format!("http://{}", fixture.gateway.address);
    let other = other_principal_token(&fixture.issuer, &fixture.private_key);

    // Continuation is refused before the unreachable upstream is contacted (a reached upstream would answer 502),
    // and another tenant's ID is indistinguishable from an unknown one.
    let continue_from = |id: &str| {
        client
            .post(format!("{base}/v1/responses"))
            .bearer_auth(&other)
            .json(&json!({"model": "test-model", "input": "continue", "previous_response_id": id}))
    };
    let cross = continue_from("resp_private").send().await.unwrap();
    let unknown = continue_from("resp_unknown").send().await.unwrap();
    assert_eq!(cross.status(), unknown.status());
    assert_eq!(cross.status(), StatusCode::BAD_REQUEST);

    // Item listing and deletion answer as they do for an unknown ID.
    for (method, path) in [
        (reqwest::Method::GET, "/v1/responses/resp_private?stream=true"),
        (reqwest::Method::GET, "/v1/responses/resp_private/input_items"),
        (reqwest::Method::DELETE, "/v1/responses/resp_private"),
    ] {
        let response = client
            .request(method.clone(), format!("{base}{path}"))
            .bearer_auth(&other)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
    // Cancel does not disclose another tenant's response either.
    let cancel = |id: &str| {
        client
            .post(format!("{base}/v1/responses/{id}/cancel"))
            .bearer_auth(&other)
    };
    let cross = cancel("resp_private").send().await.unwrap();
    let unknown = cancel("resp_unknown").send().await.unwrap();
    assert_eq!(cross.status(), unknown.status());

    // The refused delete left the owner's response in place.
    let response = client
        .get(format!("{base}/v1/responses/resp_private"))
        .bearer_auth(fixture.owner_token())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    fixture.close().await;
}

#[tokio::test]
async fn websocket_continuation_does_not_reach_another_principals_response() {
    use std::time::Duration;

    let fixture = gateway_with_a_stored_response().await;
    let other = other_principal_token(&fixture.issuer, &fixture.private_key);
    let mut request = format!("ws://{}/v1/responses", fixture.gateway.address)
        .into_client_request()
        .expect("WebSocket request");
    request.headers_mut().insert(
        reqwest::header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {other}")).expect("identity header"),
    );
    let (mut websocket, _response) = tokio_tungstenite::connect_async(request)
        .await
        .expect("authenticated WebSocket upgrade");
    websocket
        .send(TungsteniteMessage::Text(
            json!({
                "type": "response.create", "stream_id": "cross-tenant", "model": "test-model",
                "input": "continue", "previous_response_id": "resp_private"
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("send cross-tenant continuation");
    let event = tokio::time::timeout(Duration::from_secs(2), websocket.next())
        .await
        .expect("refusal must arrive promptly")
        .expect("refusal frame")
        .expect("valid refusal frame")
        .into_text()
        .expect("text refusal frame");
    let event: Value = serde_json::from_str(&event).expect("refusal JSON");
    assert_eq!(event["type"], "error");
    assert_eq!(event["error"]["code"], "previous_response_not_found");
    assert_eq!(event["stream_id"], "cross-tenant");
    fixture.close().await;
}
