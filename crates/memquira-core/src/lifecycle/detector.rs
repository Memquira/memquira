use memquira_common::MemquiraResult;
use uuid::Uuid;

use crate::consolidation::{DEFAULT_CONSOLIDATION_SIMILARITY_FLOOR, normalized_subject};
use crate::dedup::{is_same_statement, normalize_content, vector_hit_rejection};
use crate::ports::{FactLifecycle, FactSearchQuery, FactStore, VectorSearchQuery, VectorStore};
use crate::{
    CandidateFact, Fact, FactOperation, FactOperationDecision, MemoryMessage, MemoryType,
    MessageRole, TenantContext,
};

use super::current::{VectorFactSearch, VectorHit};
use super::types::RELATED_FACTS_SEARCH_LIMIT;

/// Finds current facts that may conflict with a candidate using simple fact-store search. History
/// is never offered: a decision must not overwrite or delete it.
pub async fn find_related_facts(
    fact_store: &dyn FactStore,
    tenant: &TenantContext,
    candidate: &CandidateFact,
) -> MemquiraResult<Vec<Fact>> {
    fact_store
        .search_facts(FactSearchQuery {
            tenant: tenant.clone(),
            memory_types: Some(vec![candidate.memory_type]),
            query_text: Some(candidate.content.clone()),
            limit: RELATED_FACTS_SEARCH_LIMIT,
            cursor: None,
            include_deleted: false,
            lifecycle: FactLifecycle::Current,
        })
        .await
}

/// How the legacy ingest path finds the stored facts a candidate is
/// classified against. `Legacy` (the default) is [`find_related_facts`], unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RelatedFactMatcher {
    #[default]
    Legacy,
    /// Opt-in: [`find_related_facts_semantic`], and decisions applied through
    /// [`guard_related_decision`].
    Semantic,
    /// opt-in candidate: [`find_related_facts_semantic_v23`] (no memory-type filter,
    /// canonical subjects), decisions applied through [`guard_related_decision_v23`]. Not
    /// validated with a real classifier.
    SemanticV23,
}

impl RelatedFactMatcher {
    /// Both semantic matchers: decisions go through the history-keeping guard.
    pub fn is_semantic(self) -> bool {
        matches!(self, Self::Semantic | Self::SemanticV23)
    }

    /// The label used in configuration and audit metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Semantic => "semantic",
            Self::SemanticV23 => "semantic_v23",
        }
    }
}

/// Self-references a model writes as the subject of the user's own facts.
const SELF_SUBJECTS: [&str; 5] = ["user", "the user", "i", "me", "myself"];

/// A subject name for comparison: case- and whitespace-insensitive (as
/// [`normalized_subject`]), without surrounding punctuation, a trailing possessive or a leading
/// article ("The team's" and "team" are the same subject), and with the user's self-references
/// ("the user", "I") as one name. Distinct names are never merged: "user" and the user's own name,
/// or "Mum" and "user", stay different, because nothing here proves they are one person.
pub fn canonical_subject(subject: Option<&str>) -> Option<String> {
    let normalized = normalized_subject(subject)?;
    let mut value = normalized.trim_matches(|c: char| " .,;:!?\"'".contains(c));
    for suffix in ["'s", "\u{2019}s"] {
        if let Some(stripped) = value.strip_suffix(suffix) {
            value = stripped;
        }
    }
    for article in ["the ", "a ", "an "] {
        if let Some(stripped) = value.strip_prefix(article)
            && !stripped.is_empty()
        {
            value = stripped;
            break;
        }
    }
    let value = value.trim();
    if SELF_SUBJECTS.contains(&value) {
        return Some("user".to_string());
    }
    (!value.is_empty()).then(|| value.to_string())
}

/// Both facts name a subject and the canonical names differ.
fn different_canonical_subjects(candidate: &CandidateFact, fact: &Fact) -> bool {
    match (
        canonical_subject(candidate.structure.subject.as_deref()),
        canonical_subject(fact.structure.subject.as_deref()),
    ) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    }
}

/// Both facts name a subject and the names differ (case- and whitespace-insensitive).
fn different_subjects(candidate: &CandidateFact, fact: &Fact) -> bool {
    match (
        normalized_subject(candidate.structure.subject.as_deref()),
        normalized_subject(fact.structure.subject.as_deref()),
    ) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    }
}

/// Both facts carry an event time and the spans do not overlap: two events, not one fact restated.
fn distinct_event_times(candidate: &CandidateFact, fact: &Fact) -> bool {
    match (&candidate.structure.event_time, &fact.structure.event_time) {
        (Some(left), Some(right)) => left.end < right.start || right.end < left.start,
        _ => false,
    }
}

/// The opt-in related-fact lookup (`MEMQUIRA_RELATED_FACT_MATCHER=semantic`).
///
/// The legacy lookup returns only a stored fact containing the whole candidate text, which
/// exact, overlap and embedding dedup have already ruled out, so updates, corrections and
/// contradictions reach the classifier with nothing to compare (in measurements, very few related facts in
/// calls). This offers the user's facts of the candidate's memory type whose vectors are nearest the
/// candidate's own embedding (already computed for dedup), at or above the consolidation similarity
/// floor, best first, at most [`RELATED_FACTS_SEARCH_LIMIT`]; a hit that fails the dedup vector-hit
/// checks (another tenant, a stale or inactive row) or names a different subject is never offered.
/// Full-text hits are not offered: on recovered evaluation stores they were the large majority of
/// offers and mostly unrelated (generic subjects such as "the user" match any shared word). It only
/// offers facts: the classifier decides, and [`guard_related_decision`] limits what it may change.
pub async fn find_related_facts_semantic(
    fact_store: &dyn FactStore,
    vector_store: &dyn VectorStore,
    tenant: &TenantContext,
    candidate: &CandidateFact,
    embedding: &[f32],
) -> MemquiraResult<Vec<Fact>> {
    find_related_facts_semantic_with_floor(
        fact_store,
        vector_store,
        tenant,
        candidate,
        embedding,
        DEFAULT_CONSOLIDATION_SIMILARITY_FLOOR,
    )
    .await
}

/// [`find_related_facts_semantic`] with an explicit similarity floor
/// (`MEMQUIRA_RELATED_FACT_SIMILARITY_FLOOR`; the default 0.5 is the function above).
pub async fn find_related_facts_semantic_with_floor(
    fact_store: &dyn FactStore,
    vector_store: &dyn VectorStore,
    tenant: &TenantContext,
    candidate: &CandidateFact,
    embedding: &[f32],
    floor: f32,
) -> MemquiraResult<Vec<Fact>> {
    let found = VectorFactSearch {
        fact_store,
        vector_store,
        floor: Some(floor),
        lifecycle: FactLifecycle::Current,
        stage_path: None,
    }
    .run(VectorSearchQuery {
        tenant: tenant.clone(),
        embedding: embedding.to_vec(),
        limit: RELATED_FACTS_SEARCH_LIMIT.saturating_mul(2),
        memory_types: Some(vec![candidate.memory_type]),
        metadata_filter: None,
    })
    .await?;
    let mut related: Vec<Fact> = Vec::new();
    for VectorHit { hit, fact } in found.hits {
        if related.len() == RELATED_FACTS_SEARCH_LIMIT {
            break;
        }
        if related.iter().any(|fact| fact.id == hit.fact_id) {
            continue;
        }
        if vector_hit_rejection(&hit, fact.as_ref(), tenant).is_some() {
            continue;
        }
        let Some(fact) = fact else {
            continue;
        };
        if fact.is_active()
            && fact.memory_type == candidate.memory_type
            && !different_subjects(candidate, &fact)
        {
            related.push(fact);
        }
    }
    Ok(related)
}

/// The candidate lookup (`MEMQUIRA_RELATED_FACT_MATCHER=semantic_v23`).
///
/// V2.2 (real gpt-4o-mini extraction and text-embedding-3-small) found the memory type to be the
/// largest cause of missed corrections: the model often files a restated value under another type
/// ("lives in Karen" as `profile`, "relocated to Mombasa" as `event`; 30 of 42 misses). This lookup
/// is [`find_related_facts_semantic`] without the memory-type filter: the user's nearest facts of
/// any type at or above the same similarity floor, best first, at most
/// [`RELATED_FACTS_SEARCH_LIMIT`]. Two checks remain:
/// - an `event` fact is offered only to an `event` candidate: an event is history and the guard
///   never lets another type update it, so offering it would only add a fact the classifier may
///   not change;
/// - subjects are compared by [`canonical_subject`] ("team" = "the team"); a different subject is
///   never offered.
pub async fn find_related_facts_semantic_v23(
    fact_store: &dyn FactStore,
    vector_store: &dyn VectorStore,
    tenant: &TenantContext,
    candidate: &CandidateFact,
    embedding: &[f32],
) -> MemquiraResult<Vec<Fact>> {
    find_related_facts_semantic_v23_with_floor(
        fact_store,
        vector_store,
        tenant,
        candidate,
        embedding,
        DEFAULT_CONSOLIDATION_SIMILARITY_FLOOR,
    )
    .await
}

/// [`find_related_facts_semantic_v23`] with an explicit similarity floor
/// (`MEMQUIRA_RELATED_FACT_SIMILARITY_FLOOR`; the default 0.5 is the function above).
pub async fn find_related_facts_semantic_v23_with_floor(
    fact_store: &dyn FactStore,
    vector_store: &dyn VectorStore,
    tenant: &TenantContext,
    candidate: &CandidateFact,
    embedding: &[f32],
    floor: f32,
) -> MemquiraResult<Vec<Fact>> {
    let found = VectorFactSearch {
        fact_store,
        vector_store,
        floor: Some(floor),
        lifecycle: FactLifecycle::Current,
        stage_path: None,
    }
    .run(VectorSearchQuery {
        tenant: tenant.clone(),
        embedding: embedding.to_vec(),
        limit: RELATED_FACTS_SEARCH_LIMIT.saturating_mul(2),
        memory_types: None,
        metadata_filter: None,
    })
    .await?;
    let mut related: Vec<Fact> = Vec::new();
    for VectorHit { hit, fact } in found.hits {
        if related.len() == RELATED_FACTS_SEARCH_LIMIT {
            break;
        }
        if related.iter().any(|fact| fact.id == hit.fact_id) {
            continue;
        }
        if vector_hit_rejection(&hit, fact.as_ref(), tenant).is_some() {
            continue;
        }
        let Some(fact) = fact else {
            continue;
        };
        let cross_type_event =
            fact.memory_type == MemoryType::Event && candidate.memory_type != MemoryType::Event;
        if fact.is_active() && !cross_type_event && !different_canonical_subjects(candidate, &fact)
        {
            related.push(fact);
        }
    }
    Ok(related)
}

/// How a classifier decision is applied under the semantic matcher.
#[derive(Debug, Clone, PartialEq)]
pub enum RelatedDecision {
    /// Apply as the legacy path does: an Add, a NoOp, or an Update / Delete that was not allowed and
    /// is stored as an Add instead (`downgraded` names why). Nothing is ever dropped.
    Apply {
        decision: FactOperationDecision,
        downgraded: Option<&'static str>,
    },
    /// Store the candidate as a new fact and mark `target` superseded by it: the previous statement
    /// stays as history instead of being overwritten (legacy Update) or deleted.
    Supersede { target: Uuid },
}

/// Why a decision must not be carried out as it stands, or `None`. The caller stores the candidate as
/// an Add instead, which loses nothing: neither what was just said nor a stored fact.
///
/// For every matcher: the operations no path implements and the request does not offer (Archive,
/// Summarize) would only drop the candidate; and a NoOp, which drops it too, is carried out only when
/// an offered fact makes the same statement ([`says_the_same`]). A doubt, a plan, a qualification or
/// a paraphrase is stored: an extra memory can be seen and removed, a dropped one cannot.
///
/// With `legacy` (the semantic matchers have their own guard, [`guard_related_decision`]): an Update
/// or Delete may only change a fact that was offered; and an Update, which here overwrites the target's
/// text, is refused when the candidate's text is a part of that text. The legacy lookup offers exactly
/// such facts, so the overwrite could only remove words. A Delete, which here removes the target and
/// drops the candidate, needs the user's own request to forget ([`user_asks_to_forget`]) and a candidate
/// that says nothing beyond that request.
pub fn refuse_unsafe_decision(
    decision: &FactOperationDecision,
    offered: &[Fact],
    candidate: &CandidateFact,
    messages: &[MemoryMessage],
    legacy: bool,
) -> Option<&'static str> {
    let target = || {
        let id = decision.target_fact_id?;
        offered.iter().find(|fact| fact.id == id)
    };
    match decision.operation {
        FactOperation::Add => None,
        FactOperation::NoOp => (!offered.iter().any(|fact| says_the_same(candidate, fact)))
            .then_some("noop_not_redundant"),
        FactOperation::Archive | FactOperation::Summarize => Some("unsupported_operation"),
        FactOperation::Update | FactOperation::Delete if !legacy => None,
        FactOperation::Update | FactOperation::Delete => match target() {
            None => Some("target_not_offered"),
            Some(fact)
                if decision.operation == FactOperation::Update
                    && is_part_of(&candidate.content, &fact.content) =>
            {
                Some("would_shorten_target")
            }
            Some(fact)
                if decision.operation == FactOperation::Delete
                    && !(user_asks_to_forget(candidate, messages)
                        && says_only_the_request(&candidate.content, &fact.content)) =>
            {
                Some("delete_not_requested")
            }
            Some(_) => None,
        },
    }
}

/// `fact` makes the candidate's statement: the same words, about the same subject, with no difference
/// in time. Near-duplicates of the same memory type were settled before the model was asked; what is
/// left is the same sentence stored under another type.
pub(crate) fn says_the_same(candidate: &CandidateFact, fact: &Fact) -> bool {
    is_same_statement(candidate, fact) && !different_canonical_subjects(candidate, fact)
}

const FORGET: [&str; 4] = ["forget", "delete", "remove", "erase"];

fn words(text: &str) -> Vec<String> {
    text.replace('\u{2019}', "'")
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .map(|word| word.trim_matches('\'').to_lowercase())
        .filter(|word| !word.is_empty())
        .collect()
}

/// A message of the user that the candidate comes from (any of the request's, if it names none) has a
/// sentence that begins by asking to forget something: "Please forget my locker code." "Delete",
/// "remove" and "erase" count only when the sentence is about memories ("remove that memory"), not
/// about a file or a sofa. English only: in any other language nothing is deleted this way, and the
/// delete endpoint is the way to do it.
fn user_asks_to_forget(candidate: &CandidateFact, messages: &[MemoryMessage]) -> bool {
    const POLITE: [&str; 9] = [
        "please", "can", "could", "would", "you", "ok", "okay", "now", "just",
    ];
    let cited = &candidate.structure.source_message_ids;
    messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .filter(|message| {
            cited.is_empty()
                || message
                    .message_id
                    .as_ref()
                    .is_some_and(|id| cited.contains(id))
        })
        .flat_map(|message| message.content.split(['.', '!', '?', ';', '\n']))
        .any(|sentence| {
            let words = words(sentence);
            let asks = words.iter().find(|word| !POLITE.contains(&word.as_str()));
            match asks.map(String::as_str) {
                Some("forget") => true,
                Some(verb) if FORGET.contains(&verb) => words
                    .iter()
                    .any(|word| ["memory", "memories"].contains(&word.as_str())),
                _ => false,
            }
        })
}

/// Every word of `text` is the target's or belongs to the request itself ("The user asked to forget
/// the locker code"), so dropping it with the target loses nothing. "The locker code changed" or
/// "the user has a new locker" says more.
fn says_only_the_request(text: &str, target: &str) -> bool {
    const REQUEST: [&str; 34] = [
        "forget",
        "forgotten",
        "delete",
        "deleted",
        "remove",
        "removed",
        "erase",
        "erased",
        "the",
        "a",
        "an",
        "user",
        "wants",
        "wanted",
        "asks",
        "asked",
        "requests",
        "requested",
        "to",
        "be",
        "should",
        "about",
        "of",
        "that",
        "this",
        "their",
        "his",
        "her",
        "my",
        "memory",
        "memories",
        "please",
        "for",
        "is",
    ];
    let target = words(target);
    words(text)
        .iter()
        .all(|word| REQUEST.contains(&word.as_str()) || target.contains(word))
}

fn is_part_of(part: &str, whole: &str) -> bool {
    let (part, whole) = (normalize_content(part), normalize_content(whole));
    part != whole && whole.contains(&part)
}

/// Limits what an Update or Delete may change: only a fact that was offered, about the same subject
/// (or one without a subject), not an event, and not a separate event at another time ("worked at A
/// in 2022" and "works at B in 2026" are both kept). An event is history by nature: another event of
/// the same kind ("ran the Berlin marathon", then "ran the Paris marathon") never makes it outdated,
/// even without event times to compare. Anything else is stored as an Add.
pub fn guard_related_decision(
    decision: &FactOperationDecision,
    offered: &[Fact],
    candidate: &CandidateFact,
) -> RelatedDecision {
    guard_with(
        decision,
        offered,
        candidate,
        different_subjects,
        EventUpdatePolicy::History,
    )
}

/// [`guard_related_decision`] for the V2.3 candidate matcher: the same rules, with subjects
/// compared by [`canonical_subject`] as the lookup compares them.
pub fn guard_related_decision_v23(
    decision: &FactOperationDecision,
    offered: &[Fact],
    candidate: &CandidateFact,
) -> RelatedDecision {
    guard_related_decision_v23_with_policy(decision, offered, candidate, EventUpdatePolicy::History)
}

/// Whether the semantic_v23 guard lets an Update supersede an `event` fact
/// (`MEMQUIRA_EVENT_UPDATE_POLICY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventUpdatePolicy {
    /// An event is history and is never superseded (`event_is_history`). Default.
    #[default]
    History,
    /// Experimental: an `event` target without an event time may be superseded by a candidate that
    /// has no event time either and whose sentence states a change ([`states_a_change`]). A
    /// standing fact the extractor typed as an event ("The choir rehearses in the church hall.")
    /// can then follow "The choir now rehearses at the library."; a second event of the same kind
    /// without a change word ("ran the Paris marathon" after "ran the Berlin marathon") stays an Add.
    ChangeMarker,
}

impl EventUpdatePolicy {
    /// The label used in configuration and audit metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::ChangeMarker => "change_marker",
        }
    }
}

/// Words and phrases that state a change of a standing fact. Compared as whole lower-case tokens.
const CHANGE_MARKERS: [&[&str]; 13] = [
    &["now"],
    &["no", "longer"],
    &["anymore"],
    &["any", "more"],
    &["instead"],
    &["moved"],
    &["switched"],
    &["changed"],
    &["stopped"],
    &["nowadays"],
    &["these", "days"],
    &["used", "to"],
    &["from", "now", "on"],
];

/// The sentence contains a change marker ("now", "no longer", "moved", ...) as whole words.
pub fn states_a_change(content: &str) -> bool {
    let tokens: Vec<String> = content
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|token| !token.is_empty())
        .map(str::to_lowercase)
        .collect();
    CHANGE_MARKERS.iter().any(|marker| {
        tokens
            .windows(marker.len())
            .any(|window| window.iter().zip(marker.iter()).all(|(t, m)| t == m))
    })
}

/// [`guard_related_decision_v23`] with an explicit event policy.
pub fn guard_related_decision_v23_with_policy(
    decision: &FactOperationDecision,
    offered: &[Fact],
    candidate: &CandidateFact,
    events: EventUpdatePolicy,
) -> RelatedDecision {
    guard_with(
        decision,
        offered,
        candidate,
        different_canonical_subjects,
        events,
    )
}

/// An `event` target the policy lets this candidate supersede.
fn event_may_be_superseded(
    events: EventUpdatePolicy,
    candidate: &CandidateFact,
    target: &Fact,
) -> bool {
    events == EventUpdatePolicy::ChangeMarker
        && target.structure.event_time.is_none()
        && candidate.structure.event_time.is_none()
        && states_a_change(&candidate.content)
}

fn guard_with(
    decision: &FactOperationDecision,
    offered: &[Fact],
    candidate: &CandidateFact,
    different_subjects: fn(&CandidateFact, &Fact) -> bool,
    events: EventUpdatePolicy,
) -> RelatedDecision {
    if !matches!(
        decision.operation,
        FactOperation::Update | FactOperation::Delete
    ) {
        return RelatedDecision::Apply {
            decision: decision.clone(),
            downgraded: None,
        };
    }
    let target = decision
        .target_fact_id
        .and_then(|id| offered.iter().find(|fact| fact.id == id));
    let refusal = match target {
        None => "target_not_offered",
        Some(fact) if different_subjects(candidate, fact) => "different_subject",
        Some(fact)
            if fact.memory_type == MemoryType::Event
                && !event_may_be_superseded(events, candidate, fact) =>
        {
            "event_is_history"
        }
        Some(fact) if distinct_event_times(candidate, fact) => "distinct_event_times",
        Some(fact) => return RelatedDecision::Supersede { target: fact.id },
    };
    RelatedDecision::Apply {
        decision: FactOperationDecision {
            operation: FactOperation::Add,
            target_fact_id: None,
            reason: Some(format!("{:?} not applied: {refusal}", decision.operation)),
            confidence: decision.confidence,
        },
        downgraded: Some(refusal),
    }
}
