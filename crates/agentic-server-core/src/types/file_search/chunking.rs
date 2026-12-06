//! File attachment chunking declarations and validation.

use serde::{Deserialize, Serialize};

use super::{FileSearchError, invalid};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum ChunkingStrategy {
    #[default]
    Auto,
    Contextual {
        contextual: ContextualChunking,
    },
    Static {
        #[serde(rename = "static")]
        config: StaticChunking,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ContextualChunking {
    pub model_id: Option<String>,
    pub max_chunk_size_tokens: usize,
    pub chunk_overlap_tokens: usize,
    pub timeout_seconds: Option<u64>,
    pub max_concurrency: Option<usize>,
    pub context_prompt: String,
}
impl Default for ContextualChunking {
    fn default() -> Self {
        Self {
            model_id: None,
            max_chunk_size_tokens: 700,
            chunk_overlap_tokens: 400,
            timeout_seconds: None,
            max_concurrency: None,
            context_prompt: concat!(
                "<document>\n{{WHOLE_DOCUMENT}}\n</document>\n",
                "Here is the chunk we want to situate within the whole document\n",
                "<chunk>\n{{CHUNK_CONTENT}}\n</chunk>\n",
                "Please give a short succinct description to situate this chunk of text within the ",
                "overall document for the purposes of improving search retrieval of the chunk. ",
                "Answer only with the succinct description and nothing else."
            )
            .into(),
        }
    }
}

impl ContextualChunking {
    /// # Errors
    /// Rejects unsupported bounds and malformed context templates.
    pub fn validate(&self) -> Result<(), FileSearchError> {
        if !(100..=4096).contains(&self.max_chunk_size_tokens)
            || self.chunk_overlap_tokens >= self.max_chunk_size_tokens
            || self.timeout_seconds.is_some_and(|n| !(1..=600).contains(&n))
            || self.max_concurrency.is_some_and(|n| !(1..=32).contains(&n))
            || self
                .model_id
                .as_ref()
                .is_some_and(|model| model.trim().is_empty() || model.len() > 385)
            || self.context_prompt.len() > 16384
        {
            return invalid("invalid contextual chunk size, overlap, model, timeout, or concurrency");
        }
        if self.context_prompt.matches("{{WHOLE_DOCUMENT}}").count() != 1
            || self.context_prompt.matches("{{CHUNK_CONTENT}}").count() != 1
        {
            return invalid("context_prompt requires each document and chunk placeholder exactly once");
        }
        match (
            self.context_prompt.find("{{WHOLE_DOCUMENT}}"),
            self.context_prompt.find("{{CHUNK_CONTENT}}"),
        ) {
            (Some(document), Some(chunk)) if document < chunk => Ok(()),
            _ => invalid("context_prompt requires {{WHOLE_DOCUMENT}} before {{CHUNK_CONTENT}}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct StaticChunking {
    pub max_chunk_size_tokens: usize,
    pub chunk_overlap_tokens: usize,
}

impl Default for StaticChunking {
    fn default() -> Self {
        Self {
            max_chunk_size_tokens: 800,
            chunk_overlap_tokens: 400,
        }
    }
}
