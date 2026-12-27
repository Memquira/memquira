//! Explicit correction: replacing one chosen memory with text the caller gives, and what a
//! correction means for the original message the old memory came from.
//!
//! No language model is involved. The new text is stored as given (after the same redaction every
//! stored text gets) and costs one embedding. The old memory stays as history, linked to its
//! replacement. Repeating a correction that already succeeded returns the same memory, so a caller
//! that lost the response can simply retry.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use memquira_common::{MemquiraError, MemquiraResult};
use uuid::Uuid;

use crate::audit::{build_add_event, build_invalidate_event, record_event_best_effort};
use crate::dedup::{ExactDedupRule, exact_dedup_key, normalize_content};
use crate::lifecycle::{checked_embedding_from, vector_record_from_fact};
use crate::observability::counted_write;
use crate::ports::{
    FactLifecycle, FactReplacement, FactSearchQuery, IngestJournalStep, ReplaceFactOutcome,
    VectorWriteIntent,
};
use crate::privacy::PiiRedactor;
use crate::{
    CorrectMemoryInput, CorrectMemoryOutput, Episode, EpisodeCorrection, Fact, FactStructure,
    MemorySource, TenantContext,
};

use super::ingest_journal::JournalSession;
use super::{HISTORY_READ_LIMIT, MemoryEngine, validate_tenant};

/// Longest accepted correction, in characters.
pub const MAX_CORRECTION_CHARS: usize = 4_000;
/// Times one correction re-reads the memory after another request changed it.
const MAX_CORRECTION_ATTEMPTS: usize = 6;
/// Replacements followed from an old memory to its current version.
const MAX_VERSIONS_FOLLOWED: usize = 50;
/// Words a one-sentence message may have beyond the old memory's and still say nothing else.
const RESTATEMENT_EXTRA_WORDS: usize = 2;

/// What corrections mean for one client message.
#[derive(Default)]
pub(super) struct MessageCorrections {
    pub(super) notes: Vec<EpisodeCorrection>,
    /// A memory extracted from the message is still current.
    has_current_memory: bool,
}

impl MessageCorrections {
    /// Whether the message says nothing but a statement that is no longer current. Deliberately
    /// narrow: anything longer keeps its text, with the note.
    pub(super) fn only_restates_outdated(&self, content: &str) -> bool {
        let words = |text: &str| text.split_whitespace().count();
        !self.has_current_memory
            && sentence_count(content) <= 1
            && self
                .notes
                .iter()
                .any(|note| words(content) <= words(&note.outdated) + RESTATEMENT_EXTRA_WORDS)
    }
}

fn sentence_count(text: &str) -> usize {
    let mut count = 0;
    let mut open = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let ends = match ch {
            '\n' | '。' | '！' | '？' => true,
            '.' | '!' | '?' => chars.peek().is_none_or(|next| next.is_whitespace()),
            _ => false,
        };
        if ends {
            count += usize::from(open);
            open = false;
        } else if ch.is_alphanumeric() {
            open = true;
        }
    }
    count + usize::from(open)
}

impl MemoryEngine {
    /// Replaces the current memory `input.memory_id` with `input.content`.
    ///
    /// The embedding is computed first, then the old memory is superseded and the new one stored in
    /// one transaction that applies only while the old one is current, so of two corrections at
    /// once exactly one succeeds. The operation is journalled like an add: a failure or crash
    /// before it completes leaves the old memory current. When the new text is already a current
    /// memory, the old one is linked to it instead of storing a copy.
    pub async fn correct_memory(
        &self,
        input: CorrectMemoryInput,
    ) -> MemquiraResult<CorrectMemoryOutput> {
        validate_tenant(&input.tenant)?;
        let tenant = &input.tenant;
        let content = self.correction_text(&input.content)?;
        self.bind_usage_attribution(tenant);

        let mut waits = 0;
        let mut embedding: Option<Vec<f32>> = None;
        for _ in 0..MAX_CORRECTION_ATTEMPTS {
            let target = self
                .fact_store
                .get_fact(tenant, input.memory_id)
                .await?
                .ok_or_else(memory_not_found)?;
            let mut journal = JournalSession::new(self, tenant, None);
            // The memory may be an uncommitted write of another request.
            if let Some(other) = journal.foreign_in_flight(target.id).await? {
                journal.await_in_flight(other, &mut waits).await?;
                continue;
            }
            if !target.is_active() {
                return self.answer_replaced_memory(tenant, &target, &content).await;
            }
            if target.content == content {
                return Err(MemquiraError::ValidationError(
                    "content is the same as the memory's current text".to_string(),
                ));
            }

            let replacement = match self
                .current_memory_saying(tenant, &content, target.id)
                .await?
            {
                Some(same) => {
                    if let Some(other) = journal.foreign_in_flight(same.id).await? {
                        journal.await_in_flight(other, &mut waits).await?;
                        continue;
                    }
                    same
                }
                None => {
                    let Some(embedding) = &embedding else {
                        // Read everything again afterwards: the provider call takes a while.
                        embedding = Some(
                            checked_embedding_from(self.embedding_provider.as_ref(), &content)
                                .await?,
                        );
                        continue;
                    };
                    let fact = corrected_fact(&target, &content)?;
                    match self
                        .store_correction(&mut journal, &target, &fact, embedding)
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            // Nothing was written; read again what changed.
                            journal.rollback(&contended()).await;
                            continue;
                        }
                        Err(error) => {
                            journal.rollback(&error).await;
                            return Err(error);
                        }
                    }
                    self.record_correction(tenant, &target, &fact, true).await;
                    return Ok(CorrectMemoryOutput {
                        memory: fact,
                        replaced_memory_id: target.id,
                    });
                }
            };

            // One transaction and no vector to write: nothing to journal.
            match self
                .fact_store
                .replace_fact(
                    tenant,
                    target.id,
                    Utc::now(),
                    FactReplacement::Existing(replacement.id),
                )
                .await?
            {
                ReplaceFactOutcome::Applied => {
                    self.record_correction(tenant, &target, &replacement, false)
                        .await;
                    return Ok(CorrectMemoryOutput {
                        memory: replacement,
                        replaced_memory_id: target.id,
                    });
                }
                ReplaceFactOutcome::TargetMissing => return Err(memory_not_found()),
                _ => continue,
            }
        }
        Err(contended())
    }

    /// The text to store: trimmed, bounded, and redacted like every other stored text.
    fn correction_text(&self, content: &str) -> MemquiraResult<String> {
        let invalid = |message: String| Err(MemquiraError::ValidationError(message));
        let content = content.trim();
        if content.is_empty() {
            return invalid("content cannot be empty".to_string());
        }
        if content.chars().count() > MAX_CORRECTION_CHARS {
            return invalid(format!(
                "content cannot exceed {MAX_CORRECTION_CHARS} characters"
            ));
        }
        if content.contains('\0') {
            return invalid("content cannot contain a NUL character".to_string());
        }
        Ok(if self.enable_pii_redaction {
            PiiRedactor::redact_text(content)
        } else {
            content.to_string()
        })
    }

    /// Journals and writes the correction. `false`: another request changed the memory first and
    /// nothing was written.
    async fn store_correction(
        &self,
        journal: &mut JournalSession<'_>,
        target: &Fact,
        fact: &Fact,
        embedding: &[f32],
    ) -> MemquiraResult<bool> {
        let tenant = TenantContext::new(target.org_id.clone(), target.user_id.clone())?;
        journal
            .record(IngestJournalStep::Supersede {
                before: target.clone(),
                replacement_fact_id: Some(fact.id),
            })
            .await?;
        let outcome = self
            .fact_store
            .replace_fact(
                &tenant,
                target.id,
                fact.recorded_at,
                FactReplacement::New {
                    dedup_key: exact_dedup_key(ExactDedupRule::Legacy, fact),
                    fact: Box::new(fact.clone()),
                },
            )
            .await?;
        if outcome != ReplaceFactOutcome::Applied {
            return Ok(false);
        }
        counted_write(
            "fact_add",
            self.vector_store
                .write_vector(
                    &tenant,
                    vector_record_from_fact(fact, embedding.to_vec()),
                    VectorWriteIntent::FreshFact,
                )
                .await,
        )?;
        journal.commit_with_receipt(None).await?;
        Ok(true)
    }

    /// The answer for a memory that is no longer current: the same result when it was replaced by
    /// this very text (a retry), else the conflict naming its current version.
    async fn answer_replaced_memory(
        &self,
        tenant: &TenantContext,
        target: &Fact,
        content: &str,
    ) -> MemquiraResult<CorrectMemoryOutput> {
        let current = self
            .current_versions(tenant, std::slice::from_ref(target))
            .await?
            .remove(&target.id);
        if let Some(current) = &current
            && target.superseded_by == Some(current.id)
            && normalize_content(&current.content) == normalize_content(content)
        {
            // Without the journal an interrupted attempt can have left the vector missing.
            self.heal_fact_vector(tenant, current.id).await?;
            return Ok(CorrectMemoryOutput {
                memory: current.clone(),
                replaced_memory_id: target.id,
            });
        }
        Err(MemquiraError::memory_already_replaced(
            current.map(|fact| fact.id.to_string()).as_deref(),
        ))
    }

    /// A current memory other than `target` whose text is `content` up to case, spacing and final
    /// punctuation: what ingestion calls an exact duplicate, whatever its memory type.
    async fn current_memory_saying(
        &self,
        tenant: &TenantContext,
        content: &str,
        target: Uuid,
    ) -> MemquiraResult<Option<Fact>> {
        let text = normalize_content(content);
        Ok(self
            .fact_store
            .search_facts(FactSearchQuery {
                lifecycle: FactLifecycle::Current,
                ..FactSearchQuery::new(tenant.clone(), HISTORY_READ_LIMIT)
            })
            .await?
            .into_iter()
            .find(|fact| fact.id != target && normalize_content(&fact.content) == text))
    }

    async fn record_correction(
        &self,
        tenant: &TenantContext,
        old: &Fact,
        new: &Fact,
        stored_new: bool,
    ) {
        self.invalidate_user_context_cache(tenant).await;
        let audit = serde_json::json!({
            "source": "correct_memory",
            "superseded_fact_id": old.id,
            "superseded_by": new.id,
        });
        let none = None;
        if stored_new {
            record_event_best_effort(
                &self.event_store,
                tenant,
                build_add_event(tenant, new, &none, &none, audit.clone()),
            )
            .await;
        }
        record_event_best_effort(
            &self.event_store,
            tenant,
            build_invalidate_event(tenant, old, &none, &none, audit),
        )
        .await;
    }

    /// For each of `old`, by id, the current memory its replacements lead to. Absent when the
    /// last one was deleted or ended without a replacement.
    async fn current_versions(
        &self,
        tenant: &TenantContext,
        old: &[Fact],
    ) -> MemquiraResult<HashMap<Uuid, Fact>> {
        let mut known: HashMap<Uuid, Fact> = HashMap::new();
        let mut next: Vec<Uuid> = old.iter().filter_map(|fact| fact.superseded_by).collect();
        for _ in 0..MAX_VERSIONS_FOLLOWED {
            next.sort();
            next.dedup();
            next.retain(|id| !known.contains_key(id));
            if next.is_empty() {
                break;
            }
            let read = self.fact_store.get_facts(tenant, &next).await?;
            next = read.iter().filter_map(|fact| fact.superseded_by).collect();
            known.extend(read.into_iter().map(|fact| (fact.id, fact)));
        }
        let mut current = HashMap::new();
        for fact in old {
            let mut at = fact.superseded_by;
            for _ in 0..MAX_VERSIONS_FOLLOWED {
                let Some(version) = at.and_then(|id| known.get(&id)) else {
                    break;
                };
                if version.is_active() {
                    current.insert(fact.id, version.clone());
                    break;
                }
                at = version.superseded_by;
            }
        }
        Ok(current)
    }

    /// By client message id, the memories extracted from `episodes` that are no longer current. A
    /// message keeps its other content in retrieval; the note beside it says which statement is
    /// outdated and what replaced it.
    pub(super) async fn corrections_of_messages<'a>(
        &self,
        tenant: &TenantContext,
        episodes: impl Iterator<Item = &'a Episode>,
    ) -> MemquiraResult<HashMap<String, MessageCorrections>> {
        let message_ids: HashSet<String> = episodes
            .filter_map(|episode| episode.message_id.clone())
            .collect();
        let message_ids: Vec<String> = message_ids.into_iter().collect();
        if message_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let outdated = self
            .fact_store
            .facts_citing_messages(tenant, &message_ids, FactLifecycle::Historical)
            .await?;
        if outdated.is_empty() {
            return Ok(HashMap::new());
        }
        let current = self.current_versions(tenant, &outdated).await?;
        let mut corrections: HashMap<String, MessageCorrections> = HashMap::new();
        for fact in &outdated {
            let now = current.get(&fact.id);
            // Corrected back to the same statement: the message is right again.
            if now.is_some_and(|now| {
                normalize_content(&now.content) == normalize_content(&fact.content)
            }) {
                continue;
            }
            for id in &fact.structure.source_message_ids {
                if message_ids.contains(id) {
                    let notes = &mut corrections.entry(id.clone()).or_default().notes;
                    if !notes.iter().any(|note| note.outdated == fact.content) {
                        notes.push(EpisodeCorrection {
                            memory_id: fact.id,
                            outdated: fact.content.clone(),
                            current_memory_id: now.map(|now| now.id),
                            current: now.map(|now| now.content.clone()),
                        });
                    }
                }
            }
        }
        let corrected: Vec<String> = corrections.keys().cloned().collect();
        for fact in self
            .fact_store
            .facts_citing_messages(tenant, &corrected, FactLifecycle::Current)
            .await?
        {
            for id in &fact.structure.source_message_ids {
                if let Some(message) = corrections.get_mut(id) {
                    message.has_current_memory = true;
                }
            }
        }
        Ok(corrections)
    }
}

/// The new memory: the caller's text with the old memory's type, importance, subject and
/// metadata. Its times and source messages are not carried over: the new text did not come from
/// them.
fn corrected_fact(old: &Fact, content: &str) -> MemquiraResult<Fact> {
    let now = Utc::now();
    let mut metadata = old.metadata.clone();
    if let Some(fields) = metadata.as_object_mut() {
        fields.remove("timestamp");
    }
    Fact::new(
        Uuid::new_v4(),
        old.org_id.clone(),
        old.user_id.clone(),
        old.memory_type,
        content,
        None,
        MemorySource::Manual,
        1.0,
        old.importance,
        None,
        None,
        now,
        now,
        metadata,
    )
    .map(|fact| {
        fact.with_structure(FactStructure {
            subject: old.structure.subject.clone(),
            ..FactStructure::default()
        })
    })
}

fn memory_not_found() -> MemquiraError {
    MemquiraError::NotFound("memory not found".to_string())
}

fn contended() -> MemquiraError {
    MemquiraError::Conflict(
        "the memory was changed by another request; retry the correction".to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(outdated: &str, has_current_memory: bool) -> MessageCorrections {
        MessageCorrections {
            notes: vec![EpisodeCorrection {
                memory_id: Uuid::nil(),
                outdated: outdated.to_string(),
                current: None,
                current_memory_id: None,
            }],
            has_current_memory,
        }
    }

    #[test]
    fn only_a_bare_restatement_is_left_out() {
        let old = message("User lives in Dublin.", false);
        assert!(old.only_restates_outdated("I live in Dublin."));
        assert!(old.only_restates_outdated("I live in Dublin now"));
        for more in [
            "I live in Dublin. My dentist is Dr Byrne.",
            "I live in Dublin and my dentist is called Dr Byrne",
            "I live in Dublin\nCall Eva",
        ] {
            assert!(!old.only_restates_outdated(more), "{more}");
        }
        assert!(
            !message("User lives in Dublin.", true).only_restates_outdated("I live in Dublin.")
        );
    }

    #[test]
    fn a_version_number_does_not_end_a_sentence() {
        assert_eq!(sentence_count("We run Postgres 16.14 on db.internal."), 1);
        assert_eq!(sentence_count("One. Two! Three"), 3);
        assert_eq!(sentence_count("..."), 0);
    }
}
