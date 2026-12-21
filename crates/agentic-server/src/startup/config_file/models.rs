//! File configuration and startup validation for explicit model capabilities.

use std::path::Path;

use agentic_core::error::Error;
use agentic_core::types::ServiceTier;
use agentic_core::types::model_capabilities::{InputModalities, ModelOverride, SupportedReasoningLevels};
use agentic_core::types::request_response::ServingHintsBackend;
use agentic_core::types::serving_policy::ServingHintPolicy;
use serde::{Deserialize, Serialize};

/// Per-model overrides for capabilities the gateway cannot infer from upstream metadata.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModelFileConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_hint_policy: Option<ServingHintPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<InputModalities>,
    /// Explicit reasoning levels shared by the catalog and Responses admission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_reasoning_levels: Option<SupportedReasoningLevels>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampling_supported: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logprobs_supported: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tiers: Option<Vec<ServiceTier>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options_supported: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_retention_supported: Option<bool>,
    /// Opt-in upstream priority for Responses rounds that offer tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_request_priority: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result_priority: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_request_priority: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_hints_backend: Option<ServingHintsBackend>,
}

impl ModelFileConfig {
    pub(super) fn is_empty(&self) -> bool {
        self.serving_hint_policy.is_none()
            && self.input_modalities.is_none()
            && self.supported_reasoning_levels.is_none()
            && self.sampling_supported.is_none()
            && self.logprobs_supported.is_none()
            && self.service_tiers.is_none()
            && self.prompt_cache_options_supported.is_none()
            && self.prompt_cache_retention_supported.is_none()
            && self.tool_request_priority.is_none()
            && self.tool_result_priority.is_none()
            && self.default_request_priority.is_none()
            && self.serving_hints_backend.is_none()
    }

    pub(super) fn validate(&self, path: &Path, model_id: &str) -> Result<(), Error> {
        if model_id.trim().is_empty() {
            return Err(Error::Config(format!(
                "configuration file {} contains an empty model ID",
                path.display()
            )));
        }
        if self.is_empty() {
            return Err(Error::Config(format!(
                "configuration file {} contains no settings for model {model_id:?}; set input_modalities, supported_reasoning_levels, or a Responses capability",
                path.display()
            )));
        }
        if self.serving_hint_policy == Some(ServingHintPolicy::HistoryOnly)
            && !matches!(
                self.serving_hints_backend,
                Some(ServingHintsBackend::VllmKvHints | ServingHintsBackend::Dynamo)
            )
        {
            return Err(Error::Config(format!(
                "configuration file {}: model {model_id:?} requires serving_hints_backend = 'vllm_kv_hints' or 'dynamo' for per-tool history",
                path.display()
            )));
        }
        if let Some(tiers) = &self.service_tiers {
            if tiers.is_empty() {
                return Err(Error::Config(format!(
                    "configuration file {}: model {model_id:?} service_tiers must list at least one tier",
                    path.display()
                )));
            }
            for (index, tier) in tiers.iter().enumerate() {
                if tiers[..index].contains(tier) {
                    return Err(Error::Config(format!(
                        "configuration file {}: model {model_id:?} service_tiers lists {tier:?} more than once",
                        path.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

impl From<&ModelFileConfig> for ModelOverride {
    fn from(model: &ModelFileConfig) -> Self {
        Self {
            serving_hint_policy: model.serving_hint_policy,
            input_modalities: model.input_modalities,
            supported_reasoning_levels: model.supported_reasoning_levels.clone(),
            sampling_supported: model.sampling_supported,
            logprobs_supported: model.logprobs_supported,
            service_tiers: model.service_tiers.clone(),
            prompt_cache_options_supported: model.prompt_cache_options_supported,
            prompt_cache_retention_supported: model.prompt_cache_retention_supported,
            tool_request_priority: model.tool_request_priority,
            tool_result_priority: model.tool_result_priority,
            default_request_priority: model.default_request_priority,
            serving_hints_backend: model.serving_hints_backend,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serving_policy_is_explicit_and_round_trips() {
        for policy in ["baseline", "lifecycle", "history_only"] {
            let source = format!("serving_hint_policy = {policy:?}\nserving_hints_backend = 'vllm_kv_hints'");
            let model: ModelFileConfig = toml::from_str(&source).unwrap();
            model.validate(Path::new("agentic.toml"), "test").unwrap();
            let restored: ModelFileConfig = toml::from_str(&toml::to_string(&model).unwrap()).unwrap();
            assert_eq!(
                ModelOverride::from(&restored).serving_hint_policy,
                model.serving_hint_policy
            );
        }
        assert!(toml::from_str::<ModelFileConfig>("serving_hint_policy = 'unknown'").is_err());
        let dynamo =
            toml::from_str::<ModelFileConfig>("serving_hint_policy = 'history_only'\nserving_hints_backend = 'dynamo'")
                .unwrap();
        dynamo.validate(Path::new("agentic.toml"), "test").unwrap();
        for suffix in ["", "\nserving_hints_backend = 'vllm'"] {
            let source = format!("serving_hint_policy = 'history_only'{suffix}");
            let model = toml::from_str::<ModelFileConfig>(&source).unwrap();
            assert!(model.validate(Path::new("agentic.toml"), "test").is_err());
        }
        assert!(ModelFileConfig::default().serving_hint_policy.is_none());
    }

    #[test]
    fn tool_priority_alone_is_a_valid_model_configuration() {
        let model: ModelFileConfig = toml::from_str("tool_request_priority = 80").unwrap();
        model.validate(Path::new("agentic.toml"), "test").unwrap();
        assert_eq!(ModelOverride::from(&model).tool_request_priority, Some(80));
        assert!(toml::to_string(&model).unwrap().contains("tool_request_priority = 80"));
    }

    #[test]
    fn serving_backend_is_explicit_and_round_trips() {
        for backend in ["vllm", "vllm_kv_hints", "dynamo"] {
            let source = format!(
                "serving_hints_backend = {backend:?}\ntool_request_priority = 80\ntool_result_priority = 90\ndefault_request_priority = 20"
            );
            let model: ModelFileConfig = toml::from_str(&source).unwrap();
            model.validate(Path::new("agentic.toml"), "test").unwrap();
            assert_eq!(
                ModelOverride::from(&model).serving_hints_backend,
                model.serving_hints_backend
            );
            let serialized = toml::to_string(&model).unwrap();
            let restored: ModelFileConfig = toml::from_str(&serialized).unwrap();
            assert_eq!(restored.serving_hints_backend, model.serving_hints_backend);
            assert_eq!(ModelOverride::from(&restored).tool_result_priority, Some(90));
            assert_eq!(ModelOverride::from(&restored).default_request_priority, Some(20));
        }
        assert!(toml::from_str::<ModelFileConfig>("serving_hints_backend = 'guess'").is_err());
    }
}
