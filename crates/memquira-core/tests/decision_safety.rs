//! What the default ingest path does with the model's decision about a new memory. No answer, however
//! wrong, may lose what the person just said, and only a usable answer about an offered memory may
//! change an old one. Invented data; scripted model.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use memquira_common::{MemquiraError, MemquiraResult};
use memquira_core::ports::{
    FactClassificationInput, FactExtractionInput, LlmProvider, SummarizationInput,
};
use memquira_core::{
    AddMemoryInput, AddMemoryOutput, CandidateFact, EmbeddingDeduplicationConfig, Fact,
    FactExtractionOutput, FactOperation, FactOperationDecision, FactSearchQuery, FactStore,
    MemoryEngine, MemoryMessage, MemoryType, MessageRole, RelatedFactMatcher, TenantContext,
};
use memquira_providers::MockEmbeddingProvider;
use memquira_storage::{MockFactStore, MockVectorStore};
use serde_json::json;
use uuid::Uuid;

#[derive(Clone, Copy, Debug)]
enum Answer {
    /// This operation on the first offered memory, or on none.
    First(FactOperation),
    On(FactOperation, Option<Uuid>),
    Unusable(&'static str),
    Down,
}

struct Model {
    says: Mutex<Vec<CandidateFact>>,
    answers: Mutex<Vec<Answer>>,
    offered: Mutex<Vec<Vec<Uuid>>>,
}

#[async_trait]
impl LlmProvider for Model {
    async fn extract_facts(&self, _: FactExtractionInput) -> MemquiraResult<FactExtractionOutput> {
        Ok(FactExtractionOutput::from_candidates(std::mem::take(
            &mut *self.says.lock().unwrap(),
        )))
    }
    async fn classify_fact_operation(
        &self,
        input: FactClassificationInput,
    ) -> MemquiraResult<FactOperationDecision> {
        let offered: Vec<Uuid> = input.existing_facts.iter().map(|f| f.id).collect();
        self.offered.lock().unwrap().push(offered.clone());
        let mut answers = self.answers.lock().unwrap();
        let answer = if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers[0]
        };
        let (operation, target_fact_id) = match answer {
            Answer::First(operation) => (operation, offered.first().copied()),
            Answer::On(operation, target) => (operation, target),
            Answer::Unusable(reason) => {
                return Err(MemquiraError::provider_output_invalid(
                    "classify_fact_operation",
                    reason,
                ));
            }
            Answer::Down => return Err(MemquiraError::ProviderError("connection reset".into())),
        };
        Ok(FactOperationDecision {
            operation,
            target_fact_id,
            reason: None,
            confidence: 0.9,
        })
    }
    async fn summarize_memory(&self, _: SummarizationInput) -> MemquiraResult<String> {
        Ok(String::new())
    }
}

struct World {
    facts: Arc<MockFactStore>,
    model: Arc<Model>,
    engine: MemoryEngine,
    tenant: TenantContext,
    /// The type the model files what it hears under.
    filed_as: Mutex<MemoryType>,
}

impl World {
    fn new() -> Self {
        Self::with(RelatedFactMatcher::Legacy)
    }

    fn with(matcher: RelatedFactMatcher) -> Self {
        let facts = Arc::new(MockFactStore::new());
        let model = Arc::new(Model {
            says: Mutex::default(),
            answers: Mutex::new(vec![Answer::First(FactOperation::Add)]),
            offered: Mutex::default(),
        });
        let engine = MemoryEngine::new(
            facts.clone(),
            Arc::new(MockVectorStore::new()),
            model.clone(),
            Arc::new(MockEmbeddingProvider::new(8)),
        )
        .with_embedding_dedup_config(EmbeddingDeduplicationConfig {
            enabled: false,
            ..Default::default()
        })
        .with_related_fact_matcher(matcher);
        Self {
            facts,
            model,
            engine,
            tenant: TenantContext::new("org", "maya").unwrap(),
            filed_as: Mutex::new(MemoryType::Profile),
        }
    }

    async fn say(&self, texts: &[&str], answers: &[Answer]) -> MemquiraResult<AddMemoryOutput> {
        self.hear(MessageRole::User, &texts.join(" "), texts, answers)
            .await
    }

    /// `message` arrives; the model extracts `texts` from it.
    async fn hear(
        &self,
        role: MessageRole,
        message: &str,
        texts: &[&str],
        answers: &[Answer],
    ) -> MemquiraResult<AddMemoryOutput> {
        *self.model.answers.lock().unwrap() = answers.to_vec();
        let filed_as = *self.filed_as.lock().unwrap();
        *self.model.says.lock().unwrap() = texts
            .iter()
            .map(|t| CandidateFact::new(*t, filed_as, 0.9, 0.8, None, json!({})).unwrap())
            .collect();
        self.engine
            .add_memory(AddMemoryInput {
                tenant: self.tenant.clone(),
                messages: vec![MemoryMessage {
                    role,
                    content: message.to_string(),
                    ..Default::default()
                }],
                metadata: json!({}),
                session: Default::default(),
            })
            .await
    }

    async fn seed(&self, text: &str) -> Fact {
        self.say(&[text], &[Answer::First(FactOperation::Add)])
            .await
            .unwrap();
        self.rows()
            .await
            .into_iter()
            .find(|f| f.content == text)
            .expect("seeded")
    }

    async fn rows(&self) -> Vec<Fact> {
        self.facts
            .search_facts(FactSearchQuery {
                tenant: self.tenant.clone(),
                memory_types: None,
                query_text: None,
                limit: 100,
                cursor: None,
                include_deleted: false,
                lifecycle: Default::default(),
            })
            .await
            .unwrap()
            .into_iter()
            .filter(|f| f.is_active())
            .collect()
    }

    async fn texts(&self) -> Vec<String> {
        let mut texts: Vec<String> = self.rows().await.into_iter().map(|f| f.content).collect();
        texts.sort();
        texts
    }

    fn last_offer(&self) -> usize {
        self.model.offered.lock().unwrap().last().unwrap().len()
    }
}

const OLD: &str = "On cold days Maya drinks green tea at work.";
/// Part of `OLD`: the default lookup offers exactly the memories that contain the new text.
const PART: &str = "Maya drinks green tea";

const UNUSABLE: [&str; 4] = [
    "invalid_operation",
    "invalid_json",
    "invalid_target_fact_id",
    "confidence_out_of_range",
];

/// The released engine dropped the new memory here and still answered 200.
#[tokio::test]
async fn an_unusable_answer_never_loses_the_new_memory() {
    for reason in UNUSABLE {
        for text in [
            "Maya moved to Porto.",
            "Maya might move to Porto next year.",
            "Maya does not live in Lisbon any more.",
            "Maya cancelled the trip to Lisbon.",
        ] {
            let w = World::new();
            w.seed("Maya lives in Lisbon.").await;
            let out = w.say(&[text], &[Answer::Unusable(reason)]).await.unwrap();
            assert_eq!(w.last_offer(), 0, "production's lookup offers nothing");
            assert_eq!((out.added, out.discarded.total()), (1, 0), "{reason}");
            assert_eq!(w.texts().await.len(), 2, "{reason}: {text}");
        }
    }
}

#[tokio::test]
async fn an_unusable_answer_leaves_the_offered_memory_as_it_was() {
    for reason in UNUSABLE {
        let w = World::new();
        let old = w.seed(OLD).await;
        w.say(&[PART], &[Answer::Unusable(reason)]).await.unwrap();
        assert_eq!(w.last_offer(), 1);
        let rows = w.rows().await;
        assert_eq!(rows.len(), 2, "{reason}");
        assert!(rows.contains(&old), "{reason}: unchanged");
    }
}

#[tokio::test]
async fn one_unusable_answer_does_not_touch_the_other_memories_of_the_request() {
    let w = World::new();
    let out = w
        .say(
            &[
                "Maya has a cat.",
                "Maya plays the cello.",
                "Maya is a nurse.",
            ],
            &[
                Answer::First(FactOperation::Add),
                Answer::Unusable("invalid_operation"),
                Answer::First(FactOperation::Add),
            ],
        )
        .await
        .unwrap();
    assert_eq!((out.extracted, out.added), (3, 3));
    assert_eq!(w.texts().await.len(), 3);
}

/// The two operations nothing implements and the request does not offer.
#[tokio::test]
async fn an_operation_nothing_implements_stores_the_new_memory() {
    for operation in [FactOperation::Archive, FactOperation::Summarize] {
        let w = World::new();
        let out = w
            .say(&["Maya has a cat."], &[Answer::First(operation)])
            .await
            .unwrap();
        assert_eq!((out.added, out.discarded.total()), (1, 0), "{operation:?}");
    }
    for operation in [FactOperation::Archive, FactOperation::Summarize] {
        let w = World::new();
        w.seed(OLD).await;
        w.say(&[PART], &[Answer::First(operation)]).await.unwrap();
        assert_eq!(w.texts().await.len(), 2, "{operation:?}");
    }
}

/// A wrong, invented or missing target: the old memories stay, the new one is stored.
#[tokio::test]
async fn only_an_offered_memory_can_be_changed() {
    for operation in [FactOperation::Update, FactOperation::Delete] {
        let w = World::new();
        let other = w.seed("Maya enjoys jazz records.").await;
        let old = w.seed(OLD).await;
        for (i, target) in [Some(other.id), Some(Uuid::new_v4()), None]
            .into_iter()
            .enumerate()
        {
            let new = format!("Maya owns bicycle number {i}.");
            w.say(&[&new], &[Answer::On(operation, target)])
                .await
                .unwrap();
            let rows = w.rows().await;
            assert!(
                rows.contains(&other) && rows.contains(&old),
                "{operation:?}"
            );
            assert_eq!(rows.len(), 3 + i, "{operation:?} {target:?}");
        }
    }
}

/// The new text is part of the old one: writing it over the old one would only remove words.
#[tokio::test]
async fn an_update_never_cuts_a_memory_down_to_a_part_of_itself() {
    let w = World::new();
    let old = w.seed(OLD).await;
    let out = w
        .say(&[PART], &[Answer::First(FactOperation::Update)])
        .await
        .unwrap();
    assert_eq!((out.added, out.updated), (1, 0));
    let rows = w.rows().await;
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&old), "unchanged");
}

/// The model's NoOp drops the new text, so it counts only when an offered memory says the same.
#[tokio::test]
async fn a_noop_never_loses_what_no_memory_says() {
    for matcher in [
        RelatedFactMatcher::Legacy,
        RelatedFactMatcher::Semantic,
        RelatedFactMatcher::SemanticV23,
    ] {
        for text in [
            PART,
            "Maya might give up green tea.",
            "Maya is thinking about drinking green tea only at home.",
            "If the shop closes, Maya will stop drinking green tea.",
            "Maya cancelled the green tea subscription.",
            "Maya does not drink green tea.",
            "Someone said Maya drinks green tea, but nobody is sure.",
            "Maya enjoys green tea at work on cold days.",
        ] {
            let w = World::with(matcher);
            let old = w.seed(OLD).await;
            let out = w
                .say(&[text], &[Answer::First(FactOperation::NoOp)])
                .await
                .unwrap();
            assert_eq!(
                (out.added, out.discarded.total()),
                (1, 0),
                "{matcher:?}: {text}"
            );
            let rows = w.rows().await;
            assert_eq!(rows.len(), 2, "{matcher:?}: {text}");
            assert!(rows.contains(&old), "{matcher:?}: unchanged");
        }
    }
}

/// The same sentence, which the model filed under another type: here a NoOp is right.
#[tokio::test]
async fn a_noop_on_the_same_statement_is_carried_out() {
    let w = World::with(RelatedFactMatcher::SemanticV23);
    w.seed(OLD).await;
    *w.filed_as.lock().unwrap() = MemoryType::Preference;
    let out = w
        .say(&[OLD], &[Answer::First(FactOperation::NoOp)])
        .await
        .unwrap();
    assert_eq!(w.last_offer(), 1);
    assert_eq!((out.added, out.discarded.no_op_decision), (0, 1));
    assert_eq!(w.texts().await, [OLD]);
}

/// A repeat never gets as far as the model.
#[tokio::test]
async fn a_repeat_is_a_duplicate_whatever_the_model_would_say() {
    let w = World::new();
    w.seed(OLD).await;
    let asked = w.model.offered.lock().unwrap().len();
    let out = w
        .say(&[OLD], &[Answer::First(FactOperation::Delete)])
        .await
        .unwrap();
    assert_eq!((out.deleted, out.discarded.duplicate_content), (0, 1));
    assert_eq!(w.model.offered.lock().unwrap().len(), asked);
    assert_eq!(w.texts().await, [OLD]);
}

/// The default lookup offers a memory whose summary contains the new text.
async fn offered_for(w: &World, text: &str) -> Fact {
    let mut old = w.seed(OLD).await;
    old.summary = Some(text.to_string());
    w.facts.update_fact(&w.tenant, old).await.unwrap();
    w.rows().await.remove(0)
}

#[tokio::test]
async fn a_delete_needs_the_users_own_request_to_forget() {
    const ASKED: &str = "The user asked to forget that Maya drinks green tea";
    let user = || MessageRole::User;
    for (role, message, text, deleted) in [
        (
            user(),
            "Please forget that Maya drinks green tea.",
            ASKED,
            true,
        ),
        (user(), "Hi! Could you forget that? Thanks.", ASKED, true),
        (user(), "Delete the memory about green tea.", ASKED, true),
        // Not a request to forget a memory.
        (user(), "Maya drinks coffee now.", ASKED, false),
        (
            user(),
            "Don't forget that Maya drinks green tea.",
            ASKED,
            false,
        ),
        (
            user(),
            "Maya will never forget the green tea.",
            ASKED,
            false,
        ),
        (
            user(),
            "Remove the green tea from the shopping list.",
            ASKED,
            false,
        ),
        // The assistant cannot ask for it.
        (
            MessageRole::Assistant,
            "Forget that Maya drinks green tea.",
            ASKED,
            false,
        ),
        // The new text says more than the request: dropping it would lose that.
        (
            user(),
            "Forget the green tea. Maya drinks coffee.",
            "Maya drinks coffee",
            false,
        ),
        (
            user(),
            "Forget the green tea, it made her ill.",
            "Green tea made Maya ill",
            false,
        ),
    ] {
        let w = World::new();
        let old = offered_for(&w, text).await;
        let out = w
            .hear(
                role,
                message,
                &[text],
                &[Answer::First(FactOperation::Delete)],
            )
            .await
            .unwrap();
        assert_eq!(w.last_offer(), 1, "{message}");
        assert_eq!(
            (out.deleted, out.added),
            (usize::from(deleted), usize::from(!deleted)),
            "{message}"
        );
        let rows = w.rows().await;
        assert_eq!(rows.contains(&old), !deleted, "{message}");
        assert_eq!(
            rows.iter().any(|f| f.content == text),
            !deleted,
            "{message}"
        );
    }
}

/// With the opt-in matchers a Delete never removes anything: the old memory becomes history and the
/// new text is stored.
#[tokio::test]
async fn a_delete_under_the_opt_in_matchers_loses_neither_text() {
    for matcher in [
        RelatedFactMatcher::Semantic,
        RelatedFactMatcher::SemanticV23,
    ] {
        let w = World::with(matcher);
        let old = w.seed(OLD).await;
        let new = "Maya never liked green tea at work.";
        let out = w
            .say(&[new], &[Answer::First(FactOperation::Delete)])
            .await
            .unwrap();
        assert_eq!((out.deleted, out.added), (0, 1), "{matcher:?}");
        assert_eq!(w.texts().await, [new], "{matcher:?}");
        let kept = w.facts.get_fact(&w.tenant, old.id).await.unwrap().unwrap();
        assert_eq!(kept.content, OLD, "{matcher:?}: history");
    }
}

#[tokio::test]
async fn several_offered_memories_only_the_named_one_is_deleted() {
    let w = World::new();
    let first = w.seed("Maya drinks green tea at home.").await;
    let second = w.seed("Maya drinks green tea on Sundays.").await;
    w.hear(
        MessageRole::User,
        "Please forget that Maya drinks green tea at home.",
        &[PART],
        &[Answer::On(FactOperation::Delete, Some(first.id))],
    )
    .await
    .unwrap();
    assert_eq!(w.last_offer(), 2);
    assert_eq!(w.texts().await, [second.content]);
}

/// Saying the same again after an unusable answer does not pile up copies.
#[tokio::test]
async fn a_repeated_memory_is_stored_once() {
    let w = World::new();
    for _ in 0..3 {
        w.say(
            &["Maya has a cat."],
            &[Answer::Unusable("invalid_operation")],
        )
        .await
        .unwrap();
    }
    assert_eq!(w.texts().await, ["Maya has a cat."]);
}

/// A provider that is down is not an answer: the request fails and nothing of it stays.
#[tokio::test]
async fn a_provider_failure_still_fails_the_request() {
    let w = World::new();
    let old = w.seed(OLD).await;
    let error = w
        .say(
            &["Maya has a cat.", "Maya is a nurse."],
            &[Answer::First(FactOperation::Add), Answer::Down],
        )
        .await
        .unwrap_err();
    assert!(matches!(error, MemquiraError::ProviderError(_)));
    assert_eq!(w.rows().await, [old]);
}

/// The opt-in matchers fall back the same way.
#[tokio::test]
async fn the_opt_in_matchers_do_not_lose_the_new_memory_either() {
    for matcher in [
        RelatedFactMatcher::Semantic,
        RelatedFactMatcher::SemanticV23,
    ] {
        for answer in [
            Answer::Unusable("invalid_operation"),
            Answer::First(FactOperation::Archive),
        ] {
            let w = World::with(matcher);
            let old = w.seed(OLD).await;
            w.say(&["Maya drinks black tea at work."], &[answer])
                .await
                .unwrap();
            let rows = w.rows().await;
            assert_eq!(rows.len(), 2, "{matcher:?} {answer:?}");
            assert!(rows.contains(&old));
        }
    }
}
