//! Exact cosine, BM25, and normalized reciprocal-rank fusion over a bounded corpus.

use std::collections::{HashMap, HashSet, hash_map::Entry};

use serde::Deserialize;

use crate::{
    storage::file_search::{ChunkOrigin, RetrievedChunk},
    types::file_search::{FileAttributes, SearchContent, SearchMode, SearchRequest, SearchResult},
};

/// An internal result plus the indexed attachment revision used to score it.
#[derive(Debug)]
pub struct RankedSearchResult {
    pub result: SearchResult,
    pub origins: Vec<RankedOrigin>,
}

/// Score contributed by one attachment for a deduplicated passage.
#[derive(Debug)]
pub struct RankedOrigin {
    pub origin: ChunkOrigin,
    pub score: f64,
}

struct ChunkMatches {
    best_index: usize,
    best_score: f64,
    origins: Vec<RankedOrigin>,
}

fn keep_best_origin(origins: &mut Vec<RankedOrigin>, origin: &ChunkOrigin, score: f64) {
    if let Some(prior) = origins
        .iter_mut()
        .find(|prior| prior.origin.store_id == origin.store_id && prior.origin.generation == origin.generation)
    {
        if score > prior.score {
            prior.origin.chunk_index = origin.chunk_index;
            prior.score = score;
        }
    } else {
        origins.push(RankedOrigin {
            origin: origin.clone(),
            score,
        });
    }
}

pub(super) fn rank(
    chunks: Vec<RetrievedChunk>,
    queries: &[String],
    query_embeddings: &[Vec<f64>],
    mode: SearchMode,
    request: &SearchRequest,
) -> Vec<RankedSearchResult> {
    let chunks: Vec<_> = chunks
        .into_iter()
        .filter(|chunk| {
            request
                .filters
                .as_ref()
                .is_none_or(|filter| filter.matches(&chunk.chunk.attributes))
        })
        .collect();
    let mut best = HashMap::<(&str, &str), ChunkMatches>::new();
    let threshold = request
        .ranking_options
        .as_ref()
        .and_then(|options| options.score_threshold)
        .unwrap_or(0.0);
    let model_candidates = request.uses_model_ranker();
    for (query_index, query) in queries.iter().enumerate() {
        let scores = query_scores(
            &chunks,
            query,
            query_embeddings.get(query_index).map(Vec::as_slice),
            mode,
            request,
        );
        for (index, score) in scores.into_iter().enumerate() {
            if !model_candidates && (score <= 0.0 || score < threshold) {
                continue;
            }
            let chunk = &chunks[index].chunk;
            let key = (chunk.file_id.as_str(), chunk.text.as_str());
            let matched = best.entry(key).or_insert_with(|| ChunkMatches {
                best_index: index,
                best_score: score,
                origins: Vec::new(),
            });
            if score > matched.best_score {
                matched.best_index = index;
                matched.best_score = score;
            }
            keep_best_origin(&mut matched.origins, &chunks[index].origin, score);
        }
    }
    let mut matches: Vec<_> = best.into_values().collect();
    matches.sort_by(|left, right| {
        let left_chunk = &chunks[left.best_index].chunk;
        let right_chunk = &chunks[right.best_index].chunk;
        right
            .best_score
            .total_cmp(&left.best_score)
            .then_with(|| left_chunk.file_id.cmp(&right_chunk.file_id))
            .then_with(|| left_chunk.chunk_index.cmp(&right_chunk.chunk_index))
    });
    matches.truncate(request.max_num_results.unwrap_or(10));
    matches
        .into_iter()
        .map(|matched| {
            let chunk = &chunks[matched.best_index].chunk;
            RankedSearchResult {
                origins: matched.origins,
                result: SearchResult {
                    file_id: chunk.file_id.clone(),
                    filename: chunk.filename.clone(),
                    score: matched.best_score,
                    attributes: chunk.attributes.clone(),
                    content: vec![SearchContent {
                        type_: "text".into(),
                        text: chunk.text.clone(),
                    }],
                },
            }
        })
        .collect()
}

fn query_scores(
    chunks: &[RetrievedChunk],
    query: &str,
    query_embedding: Option<&[f64]>,
    mode: SearchMode,
    request: &SearchRequest,
) -> Vec<f64> {
    let keyword = || bm25(chunks, query);
    let semantic = || {
        chunks
            .iter()
            .map(|chunk| {
                chunk
                    .chunk
                    .embedding
                    .as_ref()
                    .zip(query_embedding)
                    .map_or(0.0, |(embedding, query)| cosine(embedding, query))
            })
            .collect::<Vec<_>>()
    };
    match mode {
        SearchMode::Keyword => keyword(),
        SearchMode::Semantic => semantic(),
        SearchMode::Hybrid => {
            let weights = request
                .ranking_options
                .as_ref()
                .and_then(|options| options.hybrid_search.as_ref());
            fuse(
                &semantic(),
                &keyword(),
                weights.and_then(|weights| weights.embedding_weight).unwrap_or(1.0),
                weights.and_then(|weights| weights.text_weight).unwrap_or(1.0),
            )
        }
    }
}

/// Native vector search only needs display fields. Ignoring the serialized
/// embedding avoids retaining it for every candidate and query.
#[derive(Deserialize)]
pub(super) struct SemanticCandidate {
    pub(super) file_id: String,
    filename: String,
    chunk_index: usize,
    pub(super) text: String,
    attributes: FileAttributes,
}

pub(super) struct ScoredSemanticCandidate {
    pub(super) source: RankedOrigin,
    pub(super) chunk: SemanticCandidate,
}

struct SemanticMatches {
    best_chunk: SemanticCandidate,
    best_score: f64,
    origins: Vec<RankedOrigin>,
}

/// Keeps one best-scoring result per file and text as native queries complete.
#[derive(Default)]
pub(super) struct SemanticCandidateAccumulator {
    best: HashMap<(String, String), SemanticMatches>,
}

impl SemanticCandidateAccumulator {
    pub(super) fn extend(&mut self, candidates: Vec<ScoredSemanticCandidate>, request: &SearchRequest) {
        let threshold = request
            .ranking_options
            .as_ref()
            .and_then(|options| options.score_threshold)
            .unwrap_or(0.0);
        let model_candidates = request.uses_model_ranker();
        for ScoredSemanticCandidate { source, chunk } in candidates {
            let score = source.score;
            if (!model_candidates && (score <= 0.0 || score < threshold))
                || !request
                    .filters
                    .as_ref()
                    .is_none_or(|filter| filter.matches(&chunk.attributes))
            {
                continue;
            }
            let key = (chunk.file_id.clone(), chunk.text.clone());
            match self.best.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(SemanticMatches {
                        best_chunk: chunk,
                        best_score: score,
                        origins: vec![source],
                    });
                }
                Entry::Occupied(mut entry) => {
                    let matched = entry.get_mut();
                    if score > matched.best_score {
                        matched.best_chunk = chunk;
                        matched.best_score = score;
                    }
                    keep_best_origin(&mut matched.origins, &source.origin, score);
                }
            }
        }
    }

    pub(super) fn finish(self, request: &SearchRequest) -> Vec<RankedSearchResult> {
        let mut matches: Vec<_> = self.best.into_values().collect();
        matches.sort_by(|left, right| {
            right
                .best_score
                .total_cmp(&left.best_score)
                .then_with(|| left.best_chunk.file_id.cmp(&right.best_chunk.file_id))
                .then_with(|| left.best_chunk.chunk_index.cmp(&right.best_chunk.chunk_index))
        });
        matches.truncate(request.max_num_results.unwrap_or(10));
        matches
            .into_iter()
            .map(
                |SemanticMatches {
                     best_chunk: chunk,
                     best_score: score,
                     origins,
                 }| RankedSearchResult {
                    origins,
                    result: SearchResult {
                        file_id: chunk.file_id,
                        filename: chunk.filename,
                        score,
                        attributes: chunk.attributes,
                        content: vec![SearchContent {
                            type_: "text".into(),
                            text: chunk.text,
                        }],
                    },
                },
            )
            .collect()
    }
}

fn cosine(left: &[f64], right: &[f64]) -> f64 {
    if left.len() != right.len() {
        return 0.0;
    }
    // Scale before accumulating norms so finite provider vectors cannot overflow
    // or underflow cosine similarity solely because of their magnitude.
    let left_scale = left.iter().map(|value| value.abs()).fold(0.0_f64, f64::max);
    let right_scale = right.iter().map(|value| value.abs()).fold(0.0_f64, f64::max);
    if left_scale == 0.0 || right_scale == 0.0 {
        return 0.0;
    }
    let mut dot = 0.0;
    let mut left_norm = 0.0;
    let mut right_norm = 0.0;
    for (left, right) in left.iter().zip(right) {
        let left = left / left_scale;
        let right = right / right_scale;
        dot += left * right;
        left_norm += left * left;
        right_norm += right * right;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        return 0.0;
    }
    (dot / (left_norm.sqrt() * right_norm.sqrt())).clamp(0.0, 1.0)
}

fn terms(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

#[allow(
    clippy::cast_precision_loss,
    reason = "corpus and query sizes are bounded far below f64 integer precision"
)]
fn bm25(chunks: &[RetrievedChunk], query: &str) -> Vec<f64> {
    if chunks.is_empty() {
        return Vec::new();
    }
    let query: HashSet<String> = terms(query).map(str::to_lowercase).collect();
    let mut document_frequencies: HashMap<String, usize> = HashMap::new();
    let mut documents = Vec::with_capacity(chunks.len());
    let mut total_length = 0usize;
    for chunk in chunks {
        let mut frequencies = HashMap::<String, usize>::new();
        let mut length = 0usize;
        // Only query terms are retained; corpus vocabulary cannot amplify memory usage.
        for term in terms(&chunk.chunk.text) {
            length += 1;
            let term = term.to_lowercase();
            if query.contains(&term) {
                *frequencies.entry(term).or_default() += 1;
            }
        }
        total_length += length;
        for term in frequencies.keys() {
            *document_frequencies.entry(term.clone()).or_default() += 1;
        }
        documents.push((length, frequencies));
    }
    let average = (total_length as f64 / chunks.len() as f64).max(1.0);
    documents
        .into_iter()
        .map(|(length, frequencies)| {
            let score: f64 = frequencies
                .iter()
                .map(|(term, frequency)| {
                    let df = *document_frequencies.get(term).unwrap_or(&0) as f64;
                    let idf = (1.0 + (chunks.len() as f64 - df + 0.5) / (df + 0.5)).ln();
                    let frequency = *frequency as f64;
                    idf * frequency * 2.2 / (frequency + 1.2 * (0.25 + 0.75 * length as f64 / average))
                })
                .sum();
            score / (1.0 + score)
        })
        .collect()
}

#[allow(clippy::cast_precision_loss, reason = "at most 10000 chunks are ranked")]
fn fuse(semantic: &[f64], keyword: &[f64], embedding_weight: f64, text_weight: f64) -> Vec<f64> {
    let mut scores = vec![0.0; semantic.len()];
    for (input, weight) in [(semantic, embedding_weight), (keyword, text_weight)] {
        let mut ranked: Vec<_> = input
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, score)| *score > 0.0)
            .collect();
        ranked.sort_by(|(left, left_score), (right, right_score)| {
            right_score.total_cmp(left_score).then_with(|| left.cmp(right))
        });
        for (rank, (index, _)) in ranked.into_iter().enumerate() {
            scores[index] += (weight / (embedding_weight + text_weight)) * 61.0 / (61.0 + rank as f64);
        }
    }
    scores
}

#[cfg(test)]
mod tests {
    use super::{
        ChunkOrigin, RankedOrigin, ScoredSemanticCandidate, SemanticCandidate, SemanticCandidateAccumulator, cosine,
    };
    use crate::types::file_search::SearchRequest;

    #[test]
    fn cosine_is_stable_for_finite_vectors_of_extreme_magnitude() {
        for scale in [1e-300, 1.0, 1e300] {
            assert!((cosine(&[scale, 0.0], &[scale, 0.0]) - 1.0).abs() < f64::EPSILON);
            assert!(cosine(&[scale, 0.0], &[0.0, scale]).abs() < f64::EPSILON);
        }
    }

    #[test]
    fn native_candidates_drop_embeddings_and_keep_the_best_duplicate() {
        let data = serde_json::json!({
            "file_id": "file_1",
            "filename": "reef.txt",
            "chunk_index": 0,
            "text": "coral reef",
            "embedding": vec![1.0; 4096],
            "attributes": {}
        });
        let first: SemanticCandidate = serde_json::from_value(data.clone()).unwrap();
        let second: SemanticCandidate = serde_json::from_value(data).unwrap();
        let request = SearchRequest::default();
        let mut candidates = SemanticCandidateAccumulator::default();
        let origin = ChunkOrigin {
            store_id: "vs_1".into(),
            file_id: "file_1".into(),
            chunk_index: 0,
            generation: "first".into(),
        };
        candidates.extend(
            vec![ScoredSemanticCandidate {
                source: RankedOrigin {
                    origin: origin.clone(),
                    score: 0.4,
                },
                chunk: first,
            }],
            &request,
        );
        let second_origin = ChunkOrigin {
            store_id: "vs_2".into(),
            ..origin
        };
        candidates.extend(
            vec![ScoredSemanticCandidate {
                source: RankedOrigin {
                    origin: second_origin.clone(),
                    score: 0.9,
                },
                chunk: second,
            }],
            &request,
        );
        assert_eq!(candidates.best.len(), 1);
        let results = candidates.finish(&request);
        assert_eq!(results.len(), 1);
        assert!((results[0].result.score - 0.9).abs() < f64::EPSILON);
        assert_eq!(results[0].result.content[0].text, "coral reef");
        assert_eq!(results[0].origins.len(), 2);
        assert_eq!(results[0].origins[1].origin, second_origin);
    }
}
