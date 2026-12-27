use chrono::{DateTime, Utc};
use memquira_core::{SearchEpisodesOutput, message_role_to_str};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

fn default_episode_search_limit() -> usize {
    memquira_core::DEFAULT_SEARCH_LIMIT
}

/// Semantic search over one user's episodes. No full-text leg, reranking or query
/// rewriting. `limit` follows the memory search rules (`MEMQUIRA_SEARCH_MAX_LIMIT`).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SearchEpisodesRequest {
    pub user_id: String,
    pub query: String,
    #[serde(default = "default_episode_search_limit")]
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct SearchEpisodesResponse {
    pub status: &'static str,
    pub results: Vec<EpisodeSearchResultResponse>,
}

/// One episode: a stored source message (PII-redacted when redaction is on).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EpisodeSearchResultResponse {
    pub episode_id: Uuid,
    pub message_id: Option<String>,
    pub session_id: Option<String>,
    pub speaker: Option<String>,
    /// `user`, `assistant` or `system`.
    pub role: String,
    pub content: String,
    /// The client's message or session time; never the time Memquira received it.
    pub observed_at: Option<DateTime<Utc>>,
    /// Vector similarity to the query (higher is better). Episode search is semantic only, so this
    /// is the raw vector similarity, the same value as `vector_score`.
    pub score: f32,
    /// Raw vector similarity (cosine similarity with Qdrant), with the same meaning as
    /// `vector_score` on memory search results; not normalised or rescaled.
    pub vector_score: Option<f32>,
    /// Statements of this message that are no longer current. Omitted when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub corrections: Vec<EpisodeCorrectionResponse>,
}

/// A memory extracted from the message that was corrected or superseded.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EpisodeCorrectionResponse {
    /// The outdated memory, kept as history.
    pub memory_id: Uuid,
    pub outdated: String,
    /// The memory that is current now; absent when it was deleted or there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_memory_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

impl From<&memquira_core::EpisodeCorrection> for EpisodeCorrectionResponse {
    fn from(correction: &memquira_core::EpisodeCorrection) -> Self {
        Self {
            memory_id: correction.memory_id,
            outdated: correction.outdated.clone(),
            current_memory_id: correction.current_memory_id,
            current: correction.current.clone(),
        }
    }
}

impl EpisodeSearchResultResponse {
    fn new(result: &memquira_core::EpisodeSearchResult) -> Self {
        let (episode, score) = (&result.episode, result.score);
        Self {
            episode_id: episode.id,
            message_id: episode.message_id.clone(),
            session_id: episode.session_id.clone(),
            speaker: episode.speaker.clone(),
            role: message_role_to_str(&episode.role).to_string(),
            content: episode.content.clone(),
            observed_at: episode.observed_at,
            score,
            vector_score: Some(score),
            corrections: result.corrections.iter().map(Into::into).collect(),
        }
    }
}

impl From<SearchEpisodesOutput> for SearchEpisodesResponse {
    fn from(output: SearchEpisodesOutput) -> Self {
        Self {
            status: "success",
            results: output
                .results
                .iter()
                .map(EpisodeSearchResultResponse::new)
                .collect(),
        }
    }
}
