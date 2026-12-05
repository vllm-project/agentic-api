//! Shared ranked retrieval for vector store search and the Responses file search tool.

use std::sync::Arc;

use super::FileSearchService;
use crate::tool::file_search::RankedSearchResult;
use crate::types::{
    file_search::{
        FileSearchError, SearchFilter, SearchMode, SearchQuery, SearchRequest, SearchResponse, SearchResult, invalid,
    },
    vector_stores::Ranker,
};

impl FileSearchService {
    /// Retrieves and globally ranks deduplicated chunks across selected vector stores.
    ///
    /// # Errors
    /// Returns validation, configuration, provider, resource-limit, or storage errors.
    pub async fn search(
        &self,
        store_ids: &[String],
        request: &SearchRequest,
    ) -> Result<SearchResponse, FileSearchError> {
        request.validate()?;
        if store_ids.is_empty() || store_ids.len() > 16 || store_ids.iter().any(|id| id.is_empty() || id.len() > 128) {
            return invalid("search requires 1 to 16 vector store IDs of at most 128 bytes each");
        }
        let permit = self.permit()?;
        let retrieval = &self.vector_stores.chunk_retrieval_params;
        let mode = self.search_mode(request)?;
        let dimensions = self.search_dimensions(store_ids, mode).await?;
        let has_chunks = if mode == SearchMode::Keyword {
            false
        } else {
            self.storage.has_chunks(store_ids).await?
        };
        let options = request.ranking_options.as_ref();
        let ranker = match options.and_then(|options| options.ranker) {
            Some(Ranker::Auto) | None => retrieval.default_reranker_strategy,
            Some(ranker) => ranker,
        };
        let model = options.and_then(|options| options.model.as_deref());
        if ranker.uses_model() {
            self.vector_stores
                .resolve(model, self.vector_stores.default_reranker_model.as_ref())?;
        } else if model.is_some() {
            return invalid("model selector requires a model ranker");
        }
        let queries = match &request.query {
            SearchQuery::Text(query) => std::slice::from_ref(query),
            SearchQuery::Texts(queries) => queries,
        };
        let queries = if request.rewrite_query {
            self.models.rewrite(queries).await?
        } else {
            queries.to_vec()
        };
        let vectors = if has_chunks {
            let embeddings = self
                .embeddings
                .as_ref()
                .ok_or_else(|| FileSearchError::Unavailable("Embeddings are not configured".into()))?;
            embeddings.embed(&queries, dimensions).await?
        } else {
            Vec::new()
        };
        let storage = Arc::clone(&self.storage);
        let worker_store_ids = store_ids.to_vec();
        let worker_queries = queries.clone();
        let mut worker_request = request.clone();
        let limit = request.max_num_results.unwrap_or(10);
        if ranker.uses_model() {
            worker_request.max_num_results = Some(limit * retrieval.chunk_multiplier);
            let options = worker_request.ranking_options.get_or_insert_with(Default::default);
            options.score_threshold = None;
            options.ranker = Some(ranker);
        }
        let worker_permit = permit.clone();
        let mut data = tokio::spawn(async move {
            let _permit = worker_permit;
            storage
                .search(
                    &worker_store_ids,
                    &worker_queries,
                    &vectors,
                    dimensions,
                    mode,
                    &worker_request,
                )
                .await
        })
        .await??;
        if ranker.uses_model() {
            data = self.models.rerank(&queries, data, model).await?;
            let threshold = options.and_then(|options| options.score_threshold).unwrap_or(0.0);
            data.retain(|candidate| candidate.result.score >= threshold);
        }
        self.storage.refresh_activity(store_ids).await?;
        let mut data = self
            .visible_ranked_results(data, request.filters.as_ref(), ranker)
            .await?;
        data.truncate(limit);
        Ok(SearchResponse {
            object: "vector_store.search_results.page".into(),
            search_query: queries,
            data,
            has_more: false,
            next_page: None,
        })
    }

    async fn visible_ranked_results(
        &self,
        candidates: Vec<RankedSearchResult>,
        filter: Option<&SearchFilter>,
        ranker: Ranker,
    ) -> Result<Vec<SearchResult>, FileSearchError> {
        let origins: Vec<_> = candidates
            .iter()
            .flat_map(|candidate| &candidate.origins)
            .map(|source| &source.origin)
            .collect();
        let visible = self.storage.visible_chunk_origins(&origins, filter).await?;
        let mut results: Vec<_> = candidates
            .into_iter()
            .filter_map(|mut candidate| {
                let (source, attributes) = candidate
                    .origins
                    .iter()
                    .filter_map(|source| visible.get(&source.origin).map(|attributes| (source, attributes)))
                    .min_by(|(left, _), (right, _)| right.score.total_cmp(&left.score))?;
                if !ranker.uses_model() {
                    candidate.result.score = source.score;
                }
                candidate.result.attributes.clone_from(attributes);
                Some(candidate.result)
            })
            .collect();
        if !ranker.uses_model() {
            results.sort_by(|left, right| right.score.total_cmp(&left.score));
        }
        Ok(results)
    }
    fn search_mode(&self, request: &SearchRequest) -> Result<SearchMode, FileSearchError> {
        let mode = request
            .search_mode
            .or(self.vector_stores.chunk_retrieval_params.default_search_mode)
            .unwrap_or(if self.embeddings.is_some() {
                SearchMode::Hybrid
            } else {
                SearchMode::Keyword
            });
        if mode != SearchMode::Keyword && self.embeddings.is_none() {
            return Err(FileSearchError::Unavailable(
                "Semantic and hybrid search require configured embeddings; use keyword search".into(),
            ));
        }
        if mode != SearchMode::Hybrid
            && request
                .ranking_options
                .as_ref()
                .is_some_and(|options| options.hybrid_search.is_some())
        {
            return invalid("hybrid_search weights require hybrid search mode");
        }
        Ok(mode)
    }

    async fn search_dimensions(
        &self,
        store_ids: &[String],
        mode: SearchMode,
    ) -> Result<Option<usize>, FileSearchError> {
        let mut dimensions = None;
        for id in store_ids {
            let store = self.storage.store(id).await?;
            self.compatible_index(&store)?;
            if mode != SearchMode::Keyword {
                self.compatible(&store)?;
                if store.embedding_dimensions != 0 {
                    let dimension =
                        usize::try_from(store.embedding_dimensions).map_err(|_| FileSearchError::ProviderProtocol)?;
                    if dimensions.is_some_and(|expected| expected != dimension) {
                        return Err(FileSearchError::Conflict(
                            "Selected vector stores have incompatible embedding dimensions".into(),
                        ));
                    }
                    dimensions = Some(dimension);
                }
            }
        }
        Ok(dimensions)
    }
}
