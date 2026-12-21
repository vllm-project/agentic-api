//! Model preparation and lifetime, separate from per-request tool preparation.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;

use agentic_core::executor::error::{ExecutorError, ExecutorResult};
use agentic_core::executor::inference::direct::{DirectInferenceBackend, EventStream, GenerationControl};
use agentic_core::types::ServiceTier;
use agentic_core::types::model_capabilities::{InputModalities, ModelCapabilities};
use agentic_core::types::request_response::UpstreamRequest;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use http::StatusCode;
use tokio::sync::watch;
use vllm_chat::{ChatLlm, Error as ChatError, ErrorKind, LoadModelBackendsOptions, load_model_backends};
use vllm_engine_core_client::protocol::kv_hints::KvHintsEnvelope;
use vllm_engine_core_client::{EngineCoreClient, EngineCoreClientConfig};
use vllm_llm::EngineCoreLlm;
use vllm_text::TextLlm;

use crate::model_config::{ModelConfig, model_registry};
use crate::retention::RetentionUpdate;
use crate::{Result, events, prepare};

/// Shared tokenizer, renderer, output parsers, and engine client for one model.
pub struct VllmBackend {
    chat: Arc<ChatLlm>,
}

impl fmt::Debug for VllmBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VllmBackend")
            .field("model", &self.chat.served_model_name())
            .finish_non_exhaustive()
    }
}

impl VllmBackend {
    /// Load the model frontend once and connect directly to headless `EngineCore`.
    ///
    /// # Errors
    /// Returns the underlying frontend-loading or engine-handshake failure.
    pub async fn connect(engine: EngineCoreClientConfig, model: LoadModelBackendsOptions) -> Result<Self> {
        let model_id = engine.model_name.clone();
        Ok(Self::from_chat(connect_model(&model_id, engine, model).await?))
    }

    /// Prepare one model recipe and connect its frontend to the owned engine.
    ///
    /// # Errors
    /// Returns tokenizer, renderer, or engine-handshake failures.
    pub async fn connect_recipe(engine: EngineCoreClientConfig, recipe: &ModelConfig) -> Result<Self> {
        recipe.validate().map_err(backend_error)?;
        let chat = connect_model(&recipe.model, engine, recipe.frontend_options()).await?;
        Ok(Self::from_chat(chat))
    }

    #[must_use]
    pub fn model_name(&self) -> &str {
        self.chat.served_model_name()
    }

    #[must_use]
    pub fn max_model_len(&self) -> u32 {
        self.chat.text().llm().info().max_model_len
    }

    /// Intersect the configured model settings with this adapter's supported profile.
    /// The same result governs request admission and the gateway's model catalog.
    /// Operator restrictions on sampling and reasoning remain in force.
    #[must_use]
    pub fn model_capabilities(&self, configured: &ModelCapabilities) -> ModelCapabilities {
        let model = self.model_name();
        let mut supported = configured.for_model(model).cloned().unwrap_or_default();
        supported.input_modalities = Some(InputModalities::Text);
        supported.logprobs_supported = Some(false);
        supported.prompt_cache_options_supported = Some(false);
        supported.prompt_cache_retention_supported = Some(false);
        supported
            .service_tiers
            .get_or_insert_with(|| vec![ServiceTier::Auto, ServiceTier::Default])
            .retain(|tier| matches!(tier, ServiceTier::Auto | ServiceTier::Default));
        ModelCapabilities::new(BTreeMap::from([(model.to_owned(), supported)]))
    }

    /// Observe permanent frontend/engine failure through the shared vLLM lifecycle signal.
    #[must_use]
    pub fn subscribe_health(&self) -> watch::Receiver<bool> {
        self.chat.text().llm().subscribe_health()
    }

    /// Observe whether the engine currently accepts work, including pause/resume transitions.
    #[must_use]
    pub fn subscribe_readiness(&self) -> watch::Receiver<bool> {
        self.chat.text().llm().subscribe_readiness()
    }

    /// Use an application-configured frontend, including its parser selections.
    #[must_use]
    pub fn from_chat(chat: ChatLlm) -> Self {
        Self { chat: Arc::new(chat) }
    }

    /// Shut down the runtime after its executor contexts and generations are released.
    ///
    /// # Errors
    /// Returns an error while a generation holds the runtime, or if shutdown fails.
    pub async fn shutdown(self) -> Result<()> {
        let chat = Arc::try_unwrap(self.chat).map_err(|_| {
            ExecutorError::InvalidRequest("direct generations must finish before runtime shutdown".to_owned())
        })?;
        Ok(chat.shutdown().await.map_err(backend_error)?)
    }
}

async fn connect_model(
    model_id: &str,
    engine: EngineCoreClientConfig,
    model: LoadModelBackendsOptions,
) -> Result<ChatLlm> {
    let loaded = load_model_backends(model_id, model, &model_registry())
        .await
        .map_err(backend_error)?;
    let served_model_name = engine.model_name.clone();
    let client = EngineCoreClient::connect(engine).await.map_err(backend_error)?;
    let chat = ChatLlm::new(
        TextLlm::new(EngineCoreLlm::new(client), loaded.text_backend).with_served_model_name(served_model_name),
        loaded.chat_backend,
    );
    Ok(chat)
}

impl DirectInferenceBackend for VllmBackend {
    fn generate<'a>(
        &'a self,
        mut request: UpstreamRequest<'a>,
        control: GenerationControl,
    ) -> BoxFuture<'a, ExecutorResult<EventStream>> {
        Box::pin(async move {
            // The shared chat facade currently initializes TextRequest.kv_hints
            // to None. Its public preparation API lets us attach the typed
            // engine envelope without duplicating rendering or output parsing.
            let mut kv_hints = request
                .kv_hints
                .as_ref()
                .map(|hints| serde_json::to_value(hints).and_then(serde_json::from_value::<KvHintsEnvelope>))
                .transpose()
                .map_err(backend_error)?;
            let retention = RetentionUpdate::prepare(&mut request, kv_hints.as_mut(), &control.request_id)
                .map_err(|error| *error)?;
            let request = prepare::chat_request(
                request,
                &control.request_id,
                self.chat.served_model_name(),
                self.chat.text().request_processor().structured_outputs_backend(),
            )
            .map_err(|error| *error)?;
            let stream = tokio::select! {
                biased;
                () = control.cancellation.cancelled() => {
                    return Err(ExecutorError::StreamError("direct inference cancelled".to_owned()));
                }
                result = async {
                    let mut prepared = self.chat.request_processor()
                        .prepare(request, NonZeroU32::MIN, self.chat.text().request_processor()).await?;
                    prepared.text_request.kv_hints = kv_hints;
                    let output = prepared.output_processors.pop()
                        .expect("one output processor for one prepared sample");
                    let decoded = self.chat.text().generate(prepared.text_request).await?;
                    output.process(Box::pin(decoded.map_err(ChatError::from)))
                } => result.map_err(request_error)?,
            };
            Ok(events::convert(stream, control, Arc::clone(&self.chat), retention))
        })
    }
}

pub(crate) fn backend_error(error: impl std::error::Error + Send + Sync + 'static) -> ExecutorError {
    ExecutorError::DirectInference {
        status: StatusCode::BAD_GATEWAY,
        param: None,
        source: Box::new(error),
    }
}

fn request_error(error: ChatError) -> ExecutorError {
    let (status, param) = match error.kind() {
        ErrorKind::InvalidRequest { param } => (StatusCode::BAD_REQUEST, param),
        ErrorKind::Unprocessable => (StatusCode::UNPROCESSABLE_ENTITY, None),
        ErrorKind::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, None),
        ErrorKind::Internal => return backend_error(error),
    };
    ExecutorError::DirectInference {
        status,
        param,
        source: Box::new(error),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn native_admission_errors_preserve_client_status_and_hide_backend_details() {
        let invalid = request_error(
            vllm_text::Error::PromptTooLong {
                max_model_len: 128,
                prompt_len: 256,
            }
            .into(),
        );
        assert_eq!(invalid.http_status(), StatusCode::BAD_REQUEST);
        assert!(invalid.source().is_some());
        let body: serde_json::Value = serde_json::from_slice(&invalid.into_response_body()).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["param"], "input_tokens");
        assert!(body["error"]["message"].as_str().unwrap().contains("256"));

        for (error, expected) in [
            (
                vllm_text::Error::Llm(vllm_llm::Error::Unavailable {
                    message: "engine paused".into(),
                }),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                vllm_text::Error::Tokenizer("private backend details".into()),
                StatusCode::BAD_GATEWAY,
            ),
        ] {
            let error = request_error(error.into());
            assert_eq!(error.http_status(), expected);
            assert!(error.source().is_some());
            let body: serde_json::Value = serde_json::from_slice(&error.into_response_body()).unwrap();
            assert_eq!(body["error"]["type"], "upstream_error");
            assert_eq!(body["error"]["message"], "direct inference failed");
        }
    }
}
