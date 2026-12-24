use memquira_common::MemquiraResult;

use crate::lifecycle::VectorFactSearch;
use crate::observability::{record_dedup_value_guard, record_vector_hit_rejected};
use crate::ports::{FactLifecycle, FactStore, VectorSearchQuery, VectorSearchResult, VectorStore};
use crate::{CandidateFact, Fact, MemoryType, TenantContext};

use super::detector::{near_duplicate_conflict, replay_conflict};
use super::value_guard::{DedupValueGuard, ValueConflict};

use super::types::{DeduplicationDecision, EmbeddingDeduplicationConfig};

/// Why a vector hit is NOT backed by `fact`, the tenant-scoped live
/// SQL read for the hit's fact id (`None` = no live row), or `None` when it is. SQL is the
/// authority: a hit counts only if the row exists, belongs to the tenant and the point carries the
/// row's current text and memory type. A point left behind by a failed vector write after an
/// update (stale text) does not count. The reasons are the fixed R6 metric labels.
pub(crate) fn vector_hit_rejection(
    hit: &VectorSearchResult,
    fact: Option<&Fact>,
    tenant: &TenantContext,
) -> Option<&'static str> {
    match fact {
        Some(fact)
            if fact.id == hit.fact_id
                && fact.org_id == tenant.org_id
                && fact.user_id == tenant.user_id =>
        {
            (fact.content != hit.content || fact.memory_type != hit.memory_type)
                .then_some("stale_content")
        }
        _ => Some("no_live_row"),
    }
}

/// Checks vector store for semantically similar facts above the configured threshold.
///
/// Search scores are treated as **cosine similarity** in \[0.0, 1.0\] (higher = more similar).
/// A match is a duplicate when `score >= similarity_threshold` **and** the
/// tenant's current SQL fact confirms the hit: an orphaned point (fact absent, soft-deleted or of
/// another tenant), a stale one (text changed in SQL) or one of a superseded or invalidated fact
/// never suppresses a candidate; the next hit is examined instead. A SQL read error is returned
/// (nothing is suppressed or written).
pub async fn detect_embedding_duplicate(
    fact_store: &dyn FactStore,
    vector_store: &dyn VectorStore,
    tenant: &TenantContext,
    memory_type: MemoryType,
    embedding: &[f32],
    config: &EmbeddingDeduplicationConfig,
) -> MemquiraResult<Option<DeduplicationDecision>> {
    detect_embedding_duplicate_guarded(
        fact_store,
        vector_store,
        tenant,
        memory_type,
        embedding,
        config,
        None,
    )
    .await
}

/// [`detect_embedding_duplicate`] with the value guard
/// (`MEMQUIRA_DEDUP_VALUE_GUARD=on`): `guarded` is the candidate whose values are compared. A hit at
/// or above the threshold that is not value-compatible with the candidate
/// ([`super::value_compatibility`]) is skipped like an unconfirmed hit, and the next hit is
/// examined; with no compatible hit the candidate is not a duplicate. `None`: the legacy rule.
pub async fn detect_embedding_duplicate_guarded(
    fact_store: &dyn FactStore,
    vector_store: &dyn VectorStore,
    tenant: &TenantContext,
    memory_type: MemoryType,
    embedding: &[f32],
    config: &EmbeddingDeduplicationConfig,
    guarded: Option<&CandidateFact>,
) -> MemquiraResult<Option<DeduplicationDecision>> {
    Ok(find_embedding_duplicates(
        fact_store,
        vector_store,
        tenant,
        memory_type,
        embedding,
        config,
        guarded.map(|candidate| NearDuplicateCheck {
            candidate,
            guard: DedupValueGuard::On,
            is_replay: &|_| false,
        }),
    )
    .await?
    .current)
}

/// What the embedding rule compares beyond the vectors.
#[derive(Clone, Copy)]
pub(crate) struct NearDuplicateCheck<'a> {
    pub candidate: &'a CandidateFact,
    pub guard: DedupValueGuard,
    /// Whether a fact came from the candidate's own, already processed message.
    pub is_replay: &'a (dyn Fn(&Fact) -> bool + Send + Sync),
}

impl NearDuplicateCheck<'_> {
    fn conflict(&self, fact: &Fact) -> Option<ValueConflict> {
        if (self.is_replay)(fact) {
            replay_conflict(self.candidate, fact, self.guard)
        } else {
            near_duplicate_conflict(self.candidate, fact, self.guard)
        }
    }
}

/// The outcome of the embedding rule.
#[derive(Debug, Default)]
pub(crate) struct EmbeddingDuplicates {
    /// The current fact the candidate duplicates.
    pub current: Option<DeduplicationDecision>,
    /// Superseded or invalidated facts at or above the threshold (with the
    /// candidate's values when the value guard is on). They never make the candidate a duplicate by themselves
    /// ([`super::RequestMessages::repeats`]).
    pub superseded: Vec<Fact>,
}

pub(crate) async fn find_embedding_duplicates(
    fact_store: &dyn FactStore,
    vector_store: &dyn VectorStore,
    tenant: &TenantContext,
    memory_type: MemoryType,
    embedding: &[f32],
    config: &EmbeddingDeduplicationConfig,
    check: Option<NearDuplicateCheck<'_>>,
) -> MemquiraResult<EmbeddingDuplicates> {
    if !config.enabled {
        return Ok(EmbeddingDuplicates::default());
    }

    let found = VectorFactSearch {
        fact_store,
        vector_store,
        floor: Some(config.similarity_threshold),
        lifecycle: FactLifecycle::Current,
        stage_path: None,
    }
    .run(VectorSearchQuery {
        tenant: tenant.clone(),
        embedding: embedding.to_vec(),
        limit: config.search_limit,
        memory_types: Some(vec![memory_type]),
        metadata_filter: None,
    })
    .await?;
    let mut superseded = found.history;
    superseded.retain(|fact| {
        check.is_none_or(|check| replay_conflict(check.candidate, fact, check.guard).is_none())
    });

    for entry in found.hits {
        let (result, fact) = (entry.hit, entry.fact);
        if let Some(reason) = vector_hit_rejection(&result, fact.as_ref(), tenant) {
            record_vector_hit_rejected("dedup", reason);
            continue;
        }
        if let (Some(check), Some(existing)) = (check, fact.as_ref()) {
            let conflict = check.conflict(existing);
            if check.guard.is_on() || conflict.is_some() {
                record_dedup_value_guard(
                    "embedding",
                    conflict.map_or("duplicate", ValueConflict::as_str),
                );
            }
            if conflict.is_some() {
                continue;
            }
        }
        return Ok(EmbeddingDuplicates {
            current: Some(DeduplicationDecision::Duplicate {
                existing_fact_id: result.fact_id,
                reason: format!(
                    "embedding similarity ({:.2} >= {:.2})",
                    result.score, config.similarity_threshold
                ),
            }),
            superseded,
        });
    }

    Ok(EmbeddingDuplicates {
        current: None,
        superseded,
    })
}
