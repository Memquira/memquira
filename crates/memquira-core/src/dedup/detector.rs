use std::collections::HashSet;

use memquira_common::MemquiraResult;
use uuid::Uuid;

use crate::ports::{FactLifecycle, FactSearchQuery, FactStore};
use crate::{CandidateFact, Fact, TenantContext};

use super::meaning::meaning_compatibility;
use super::value_guard::{DedupValueGuard, ValueConflict, structured_value_compatibility};
use crate::observability::record_dedup_value_guard;

use super::types::{
    DEDUP_SEARCH_LIMIT, DeduplicationDecision, EXACT_DUPLICATE_THRESHOLD,
    HIGH_SIMILARITY_DUPLICATE_THRESHOLD, MODERATE_SIMILARITY_THRESHOLD,
};

/// Normalizes fact content for duplicate comparison.
///
/// Rules: trim, lowercase, collapse internal whitespace, strip simple trailing punctuation.
pub fn normalize_content(content: &str) -> String {
    let trimmed = content.trim().to_ascii_lowercase();
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    strip_trailing_punctuation(&collapsed)
}

/// Which exact-duplicate rule a store-enforced key encodes. Each ingestion mode
/// writes the key of its own rule, so the store enforces exactly what that mode's sequential
/// check calls an exact duplicate, no more and no less.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExactDedupRule {
    /// The default path ([`detect_duplicate`]'s first test): same memory type and
    /// [`normalize_content`], whatever the subject or event time.
    Legacy,
    /// Consolidation v2's fast path (`consolidation::fast_path` over related facts of every type):
    /// same [`normalize_content`], normalized subject and event-time range, whatever the memory
    /// type.
    ConsolidationV2,
}

/// The store-enforced key of `fact` under `rule`, SHA-256 over a rule tag and the
/// rule's fields. Keys of different rules never collide, so a key written by one mode never makes
/// the other mode merge anything. The token-overlap, embedding and LLM rules are not encoded (they
/// stay check-then-insert).
pub fn exact_dedup_key(rule: ExactDedupRule, fact: &crate::Fact) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut part = |value: Option<&str>| {
        match value {
            Some(value) => {
                hasher.update(b"1");
                hasher.update(value.as_bytes());
            }
            None => hasher.update(b"0"),
        }
        hasher.update(b"\0");
    };
    match rule {
        ExactDedupRule::Legacy => {
            part(Some("memcore.exact-dedup.legacy.v1"));
            part(Some(fact.memory_type.as_str()));
            part(Some(&normalize_content(&fact.content)));
        }
        ExactDedupRule::ConsolidationV2 => {
            let subject =
                crate::consolidation::normalized_subject(fact.structure.subject.as_deref());
            let event_time = fact.structure.event_time.as_ref().map(|time| {
                let format = |at: chrono::DateTime<chrono::Utc>| {
                    at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
                };
                format!("{}/{}", format(time.start), format(time.end))
            });
            part(Some("memcore.exact-dedup.consolidation-v2.v1"));
            part(Some(&normalize_content(&fact.content)));
            part(subject.as_deref());
            part(event_time.as_deref());
        }
    }
    hex::encode(hasher.finalize())
}

fn strip_trailing_punctuation(content: &str) -> String {
    content
        .trim_end_matches(['.', ',', '!', '?', ';', ':'])
        .to_string()
}

fn token_set(content: &str) -> std::collections::HashSet<String> {
    normalize_content(content)
        .split_whitespace()
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

/// Jaccard similarity between token sets of two strings (0.0–1.0).
pub fn token_overlap_ratio(left: &str, right: &str) -> f32 {
    let left_tokens = token_set(left);
    let right_tokens = token_set(right);

    if left_tokens.is_empty() && right_tokens.is_empty() {
        return EXACT_DUPLICATE_THRESHOLD;
    }

    if left_tokens.is_empty() || right_tokens.is_empty() {
        return 0.0;
    }

    let intersection = left_tokens.intersection(&right_tokens).count();
    let union = left_tokens.union(&right_tokens).count();
    intersection as f32 / union as f32
}

/// Loads the current facts of the tenant and candidate memory type for deduplication checks. A
/// superseded or invalidated fact is not something the user's memory says now, so it neither makes
/// a candidate a duplicate nor uses up the limit ([`find_superseded_duplicates`]).
pub async fn find_existing_facts_for_dedup(
    fact_store: &dyn FactStore,
    tenant: &TenantContext,
    memory_type: crate::MemoryType,
) -> MemquiraResult<Vec<Fact>> {
    fact_store
        .search_facts(FactSearchQuery {
            tenant: tenant.clone(),
            memory_types: Some(vec![memory_type]),
            query_text: None,
            limit: DEDUP_SEARCH_LIMIT,
            cursor: None,
            include_deleted: false,
            lifecycle: FactLifecycle::Current,
        })
        .await
}

/// The superseded or invalidated facts `candidate` would duplicate by the text rules: among the
/// newest [`DEDUP_SEARCH_LIMIT`] of its memory type, and every exact match beyond them. They never
/// make the candidate a duplicate by themselves; see [`RequestMessages::repeats`].
pub(crate) async fn find_superseded_duplicates(
    fact_store: &dyn FactStore,
    tenant: &TenantContext,
    candidate: &CandidateFact,
    guard: DedupValueGuard,
) -> MemquiraResult<Vec<Fact>> {
    let mut query = FactSearchQuery {
        tenant: tenant.clone(),
        memory_types: Some(vec![candidate.memory_type]),
        query_text: None,
        limit: DEDUP_SEARCH_LIMIT,
        cursor: None,
        include_deleted: false,
        lifecycle: FactLifecycle::Historical,
    };
    let mut history = fact_store.search_facts(query.clone()).await?;
    // The stores return one row beyond the limit when there are more.
    if history.len() > DEDUP_SEARCH_LIMIT {
        query.query_text = Some(strip_trailing_punctuation(candidate.content.trim()));
        for fact in fact_store.search_facts(query).await? {
            if !history.iter().any(|known| known.id == fact.id) {
                history.push(fact);
            }
        }
    }
    let normalized = normalize_content(&candidate.content);
    history.retain(|fact| {
        normalize_content(&fact.content) == normalized
            || (token_overlap_ratio(&candidate.content, &fact.content)
                >= HIGH_SIMILARITY_DUPLICATE_THRESHOLD
                && replay_conflict(candidate, fact, guard).is_none())
    });
    Ok(history)
}

/// Whether the values of two near-identical sentences agree, when the value guard asks for it.
fn values_agree(
    candidate: &CandidateFact,
    fact: &Fact,
    guard: DedupValueGuard,
) -> Option<ValueConflict> {
    if !guard.is_on() {
        return None;
    }
    structured_value_compatibility(
        &candidate.content,
        &candidate.structure,
        &fact.content,
        &fact.structure,
    )
    .err()
}

/// Why `fact`, worded almost like `candidate`, is not the same statement; `None` when it is. The
/// words that carry polarity, certainty and bounds are always compared ([`meaning_compatibility`]),
/// the values only with the value guard on.
pub(crate) fn near_duplicate_conflict(
    candidate: &CandidateFact,
    fact: &Fact,
    guard: DedupValueGuard,
) -> Option<ValueConflict> {
    values_agree(candidate, fact, guard).or_else(|| meaning_compatibility(candidate, fact).err())
}

/// [`near_duplicate_conflict`] for a fact that came from the same, already processed message
/// ([`RequestMessages::repeats`]). A model can read one message as "is moving" the first time and
/// as "is probably moving" the second; delivering the message again is still not a new statement,
/// so only the values are compared.
pub(crate) fn replay_conflict(
    candidate: &CandidateFact,
    fact: &Fact,
    guard: DedupValueGuard,
) -> Option<ValueConflict> {
    values_agree(candidate, fact, guard)
}

/// The candidate and `fact` are the same sentence, and neither time nor meaning tells them apart. The
/// values are compared whatever the value guard's setting: this decides whether to drop a statement on
/// a model's word alone. The memory type may differ.
pub(crate) fn is_same_statement(candidate: &CandidateFact, fact: &Fact) -> bool {
    normalize_content(&candidate.content) == normalize_content(&fact.content)
        && near_duplicate_conflict(candidate, fact, DedupValueGuard::On).is_none()
}

/// The messages of one add request, to tell a message delivered again from a statement made again.
#[derive(Debug, Clone)]
pub(crate) struct RequestMessages {
    /// The client message ids, in order; `None` when a message has none.
    pub ids: Vec<Option<String>>,
    /// The message ids an earlier request already delivered in this session, from the stored
    /// episodes. `None` with episodes off.
    pub delivered_before: Option<HashSet<String>>,
}

impl RequestMessages {
    /// Whether `candidate`, which is worded like the `superseded` facts and no current one, comes
    /// from a message that was already processed: an old statement delivered again, which must not
    /// undo what superseded it. Returns the fact it repeats.
    ///
    /// With episodes: every message it comes from was delivered before, and those facts cite it.
    /// Both are needed. Delivered alone is not processed: an earlier attempt can have failed, and
    /// its retry says the thing for the first time. Cited alone is not the same message: ids are
    /// unique within a session only, and a fact also cites restatements from other sessions.
    /// A candidate the model did not attribute can come from any message of the request: it repeats
    /// a fact that cites one of them, provided all were delivered before.
    ///
    /// Without episodes there is no record of deliveries: the candidate must cite exactly the first
    /// messages of a fact of its own session (a fact's later ids can be another session's).
    ///
    /// Whatever cannot be recognised counts as a new statement: an extra version is visible and
    /// correctable, a dropped statement is not.
    pub(crate) fn repeats(&self, candidate: &CandidateFact, superseded: &[Fact]) -> Option<Uuid> {
        let cited = &candidate.structure.source_message_ids;
        let Some(delivered_before) = &self.delivered_before else {
            return superseded
                .iter()
                .find(|fact| {
                    !cited.is_empty()
                        && candidate.structure.session_id == fact.structure.session_id
                        && fact.structure.source_message_ids.starts_with(cited)
                })
                .map(|fact| fact.id);
        };
        let sources: Vec<&String> = if cited.is_empty() {
            self.ids.iter().map(Option::as_ref).collect::<Option<_>>()?
        } else {
            cited.iter().collect()
        };
        if !sources.iter().all(|id| delivered_before.contains(*id)) {
            return None;
        }
        let citing = |id: &String| {
            superseded
                .iter()
                .find(|fact| fact.structure.source_message_ids.contains(id))
                .map(|fact| fact.id)
        };
        if cited.is_empty() {
            sources.into_iter().find_map(citing)
        } else {
            // Each one, though not necessarily by the same version of the statement.
            sources
                .into_iter()
                .map(citing)
                .collect::<Option<Vec<_>>>()?
                .first()
                .copied()
        }
    }
}

/// Evaluates whether a candidate duplicates an existing fact.
pub fn detect_duplicate(
    candidate: &CandidateFact,
    existing_facts: &[Fact],
) -> DeduplicationDecision {
    detect_duplicate_guarded(candidate, existing_facts, DedupValueGuard::Off)
}

/// [`detect_duplicate`] with the value guard (`MEMQUIRA_DEDUP_VALUE_GUARD`).
///
/// The high token-overlap rule counts a fact as a duplicate only when both say the same thing: the
/// same polarity, certainty and bounds, and with the guard on also the same values
/// ([`super::value_compatibility`]). An incompatible fact is at most "similar but distinct". The
/// exact normalised-content rule is never guarded, so identical retries and replays stay NOOPs.
pub fn detect_duplicate_guarded(
    candidate: &CandidateFact,
    existing_facts: &[Fact],
    guard: DedupValueGuard,
) -> DeduplicationDecision {
    detect_duplicate_with(candidate, existing_facts, guard, &|_| false)
}

/// [`detect_duplicate_guarded`] where `is_replay` tells the facts that came from the candidate's
/// own, already processed message ([`replay_conflict`]).
pub(crate) fn detect_duplicate_with(
    candidate: &CandidateFact,
    existing_facts: &[Fact],
    guard: DedupValueGuard,
    is_replay: &(dyn Fn(&Fact) -> bool + Send + Sync),
) -> DeduplicationDecision {
    let normalized_candidate = normalize_content(&candidate.content);
    let mut best_moderate: Option<(f32, String)> = None;

    for existing in existing_facts {
        if existing.memory_type != candidate.memory_type {
            continue;
        }

        let normalized_existing = normalize_content(&existing.content);
        if normalized_candidate == normalized_existing {
            return DeduplicationDecision::Duplicate {
                existing_fact_id: existing.id,
                reason: "exact normalized content match".to_string(),
            };
        }

        let overlap = token_overlap_ratio(&candidate.content, &existing.content);
        if overlap >= HIGH_SIMILARITY_DUPLICATE_THRESHOLD {
            // An incompatible near-duplicate is only "similar but distinct" (below).
            let conflict = if is_replay(existing) {
                replay_conflict(candidate, existing, guard)
            } else {
                near_duplicate_conflict(candidate, existing, guard)
            };
            if guard.is_on() || conflict.is_some() {
                record_dedup_value_guard(
                    "content",
                    conflict.map_or("duplicate", ValueConflict::as_str),
                );
            }
            if conflict.is_none() {
                return DeduplicationDecision::Duplicate {
                    existing_fact_id: existing.id,
                    reason: format!("high token overlap ({overlap:.2})"),
                };
            }
        }

        if overlap >= MODERATE_SIMILARITY_THRESHOLD {
            let reason = format!("moderate token overlap ({overlap:.2}) with existing fact");
            match &best_moderate {
                Some((best, _)) if *best >= overlap => {}
                _ => best_moderate = Some((overlap, reason)),
            }
        }
    }

    if let Some((_, reason)) = best_moderate {
        return DeduplicationDecision::SimilarButDistinct { reason };
    }

    DeduplicationDecision::New
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_trims_whitespace() {
        assert_eq!(normalize_content("  hello  "), "hello");
    }

    #[test]
    fn normalize_lowercases() {
        assert_eq!(normalize_content("Rust"), "rust");
    }

    #[test]
    fn normalize_collapses_whitespace() {
        assert_eq!(
            normalize_content("user   is   learning"),
            "user is learning"
        );
    }

    #[test]
    fn normalize_strips_trailing_punctuation() {
        assert_eq!(
            normalize_content("User is learning Rust."),
            "user is learning rust"
        );
        assert_eq!(
            normalize_content("User is learning Rust!!!"),
            "user is learning rust"
        );
    }

    #[test]
    fn normalize_preserves_meaningful_content() {
        assert_eq!(
            normalize_content("User is learning Rust async"),
            "user is learning rust async"
        );
    }

    #[test]
    fn duplicate_examples_normalize_equally() {
        let a = normalize_content("User is learning Rust.");
        let b = normalize_content("user is learning rust");
        let c = normalize_content("User is learning Rust");
        assert_eq!(a, b);
        assert_eq!(b, c);
    }

    #[test]
    fn token_overlap_is_one_for_equivalent_content() {
        let overlap = token_overlap_ratio("User is learning Rust.", "user is learning rust");
        assert!((overlap - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn token_overlap_is_low_for_distinct_content() {
        let overlap = token_overlap_ratio(
            "User is learning Rust async",
            "User enjoys hiking on weekends",
        );
        assert!(overlap < MODERATE_SIMILARITY_THRESHOLD);
    }

    #[test]
    fn detect_exact_duplicate() {
        use chrono::Utc;
        use serde_json::json;
        use uuid::Uuid;

        let existing = Fact::new(
            Uuid::new_v4(),
            "org_a",
            "user_a",
            crate::MemoryType::Skill,
            "User is learning Rust.",
            None,
            crate::MemorySource::UserMessage,
            0.9,
            0.8,
            None,
            None,
            Utc::now(),
            Utc::now(),
            json!({}),
        )
        .expect("fact");

        let candidate = CandidateFact::new(
            "user is learning rust",
            crate::MemoryType::Skill,
            0.9,
            0.8,
            None,
            json!({}),
        )
        .expect("candidate");

        match detect_duplicate(&candidate, &[existing]) {
            DeduplicationDecision::Duplicate { .. } => {}
            other => panic!("expected duplicate, got {other:?}"),
        }
    }

    #[test]
    fn detect_high_overlap_duplicate() {
        use chrono::Utc;
        use serde_json::json;
        use uuid::Uuid;

        let existing = Fact::new(
            Uuid::new_v4(),
            "org_a",
            "user_a",
            crate::MemoryType::Skill,
            "alpha beta gamma delta epsilon zeta eta theta iota",
            None,
            crate::MemorySource::UserMessage,
            0.9,
            0.8,
            None,
            None,
            Utc::now(),
            Utc::now(),
            json!({}),
        )
        .expect("fact");

        let candidate = CandidateFact::new(
            "alpha beta gamma delta epsilon zeta eta theta iota kappa",
            crate::MemoryType::Skill,
            0.9,
            0.8,
            None,
            json!({}),
        )
        .expect("candidate");

        let overlap = token_overlap_ratio(&candidate.content, &existing.content);
        assert!(overlap >= HIGH_SIMILARITY_DUPLICATE_THRESHOLD);

        match detect_duplicate(&candidate, &[existing]) {
            DeduplicationDecision::Duplicate { .. } => {}
            other => panic!("expected duplicate, got {other:?}"),
        }
    }

    #[test]
    fn detect_distinct_memory() {
        use chrono::Utc;
        use serde_json::json;
        use uuid::Uuid;

        let existing = Fact::new(
            Uuid::new_v4(),
            "org_a",
            "user_a",
            crate::MemoryType::Skill,
            "User is learning Rust",
            None,
            crate::MemorySource::UserMessage,
            0.9,
            0.8,
            None,
            None,
            Utc::now(),
            Utc::now(),
            json!({}),
        )
        .expect("fact");

        let candidate = CandidateFact::new(
            "User enjoys hiking on weekends",
            crate::MemoryType::Skill,
            0.9,
            0.8,
            None,
            json!({}),
        )
        .expect("candidate");

        assert_eq!(
            detect_duplicate(&candidate, &[existing]),
            DeduplicationDecision::New
        );
    }
}
