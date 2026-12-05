//! Exact cosine, BM25, and normalized reciprocal-rank fusion over a bounded corpus.

use std::collections::{HashMap, HashSet, hash_map::Entry};

use serde::Deserialize;

use crate::{
    storage::file_search::StoredChunk,
    types::file_search::{FileAttributes, SearchContent, SearchMode, SearchRequest, SearchResult},
};

pub(super) fn rank(
    chunks: Vec<StoredChunk>,
    queries: &[String],
    query_embeddings: &[Vec<f64>],
    mode: SearchMode,
    request: &SearchRequest,
) -> Vec<SearchResult> {
    let chunks: Vec<_> = chunks
        .into_iter()
        .filter(|chunk| {
            request
                .filters
                .as_ref()
                .is_none_or(|filter| filter.matches(&chunk.attributes))
        })
        .collect();
    let mut best: HashMap<(&str, &str), (usize, f64)> = HashMap::new();
    let threshold = request
        .ranking_options
        .as_ref()
        .and_then(|options| options.score_threshold)
        .unwrap_or(0.0);
    let model_candidates = request.uses_model_ranker();
    for (query_index, query) in queries.iter().enumerate() {
        let keyword = if mode == SearchMode::Semantic {
            vec![0.0; chunks.len()]
        } else {
            bm25(&chunks, query)
        };
        let semantic: Vec<f64> = if mode == SearchMode::Keyword {
            vec![0.0; chunks.len()]
        } else {
            chunks
                .iter()
                .map(|chunk| {
                    chunk
                        .embedding
                        .as_ref()
                        .map_or(0.0, |embedding| cosine(embedding, &query_embeddings[query_index]))
                })
                .collect()
        };
        let scores = match mode {
            SearchMode::Keyword => keyword,
            SearchMode::Semantic => semantic,
            SearchMode::Hybrid => {
                let weights = request
                    .ranking_options
                    .as_ref()
                    .and_then(|options| options.hybrid_search.as_ref());
                fuse(
                    &semantic,
                    &keyword,
                    weights.and_then(|weights| weights.embedding_weight).unwrap_or(1.0),
                    weights.and_then(|weights| weights.text_weight).unwrap_or(1.0),
                )
            }
        };
        for (index, score) in scores.into_iter().enumerate() {
            if !model_candidates && (score <= 0.0 || score < threshold) {
                continue;
            }
            let key = (chunks[index].file_id.as_str(), chunks[index].text.as_str());
            let entry = best.entry(key).or_insert((index, score));
            if score > entry.1 {
                *entry = (index, score);
            }
        }
    }
    let mut matches: Vec<_> = best.into_values().collect();
    matches.sort_by(|(left, left_score), (right, right_score)| {
        right_score
            .total_cmp(left_score)
            .then_with(|| chunks[*left].file_id.cmp(&chunks[*right].file_id))
            .then_with(|| chunks[*left].chunk_index.cmp(&chunks[*right].chunk_index))
    });
    matches.truncate(request.max_num_results.unwrap_or(10));
    matches
        .into_iter()
        .map(|(index, score)| {
            let chunk = &chunks[index];
            SearchResult {
                file_id: chunk.file_id.clone(),
                filename: chunk.filename.clone(),
                score,
                attributes: chunk.attributes.clone(),
                content: vec![SearchContent {
                    type_: "text".into(),
                    text: chunk.text.clone(),
                }],
            }
        })
        .collect()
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

/// Keeps one best-scoring result per file and text as native queries complete.
#[derive(Default)]
pub(super) struct SemanticCandidateAccumulator {
    best: HashMap<(String, String), (SemanticCandidate, f64)>,
}

impl SemanticCandidateAccumulator {
    pub(super) fn extend(&mut self, candidates: Vec<(SemanticCandidate, f64)>, request: &SearchRequest) {
        let threshold = request
            .ranking_options
            .as_ref()
            .and_then(|options| options.score_threshold)
            .unwrap_or(0.0);
        let model_candidates = request.uses_model_ranker();
        for (chunk, score) in candidates {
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
                    entry.insert((chunk, score));
                }
                Entry::Occupied(mut entry) => {
                    if score > entry.get().1 {
                        entry.insert((chunk, score));
                    }
                }
            }
        }
    }

    pub(super) fn finish(self, request: &SearchRequest) -> Vec<SearchResult> {
        let mut matches: Vec<_> = self.best.into_values().collect();
        matches.sort_by(|(left, left_score), (right, right_score)| {
            right_score
                .total_cmp(left_score)
                .then_with(|| left.file_id.cmp(&right.file_id))
                .then_with(|| left.chunk_index.cmp(&right.chunk_index))
        });
        matches.truncate(request.max_num_results.unwrap_or(10));
        matches
            .into_iter()
            .map(|(chunk, score)| SearchResult {
                file_id: chunk.file_id,
                filename: chunk.filename,
                score,
                attributes: chunk.attributes,
                content: vec![SearchContent {
                    type_: "text".into(),
                    text: chunk.text,
                }],
            })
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
fn bm25(chunks: &[StoredChunk], query: &str) -> Vec<f64> {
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
        for term in terms(&chunk.text) {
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
    use super::{SemanticCandidate, SemanticCandidateAccumulator, cosine};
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
        candidates.extend(vec![(first, 0.4)], &request);
        candidates.extend(vec![(second, 0.9)], &request);
        assert_eq!(candidates.best.len(), 1);
        let results = candidates.finish(&request);
        assert_eq!(results.len(), 1);
        assert!((results[0].score - 0.9).abs() < f64::EPSILON);
        assert_eq!(results[0].content[0].text, "coral reef");
    }
}
