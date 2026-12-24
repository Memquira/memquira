//! What a correct extraction says must reach the store: a cancellation or a confirmation is not a
//! duplicate of the plan it answers, and a memory's source is the role of the message it came
//! from. All of it with the default settings. Invented data; the model is scripted, so every loss is the engine's.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use memquira_common::MemquiraResult;
use memquira_core::ports::{
    EmbeddingProvider, FactClassificationInput, FactExtractionInput, LlmProvider,
    SummarizationInput,
};
use memquira_core::{
    AddMemoryInput, AddMemoryOutput, CandidateFact, EpisodeComponents, Fact, FactExtractionOutput,
    FactOperation, FactOperationDecision, FactSearchQuery, FactStore, FactStructure, MemoryEngine,
    MemoryMessage, MemorySession, MemorySource, MemoryType, MessageRole,
    StructuredExtractionConfig, TemporalRewrite, TenantContext,
};
use memquira_storage::{MockEpisodeStore, MockFactStore, MockVectorStore};
use serde_json::json;

/// `same`: every text gets the same vector, so the embedding rule fires on every pair. Otherwise a
/// text's vector is its own, and only the wording rules can find a duplicate.
struct Embed {
    same: bool,
}

#[async_trait]
impl EmbeddingProvider for Embed {
    async fn embed_text(&self, text: &str) -> MemquiraResult<Vec<f32>> {
        let mut v = vec![0.0_f32; 512];
        let slot = if self.same {
            0
        } else {
            text.bytes().fold(7usize, |h, b| {
                h.wrapping_mul(31).wrapping_add(usize::from(b)) % 512
            })
        };
        v[slot] = 1.0;
        Ok(v)
    }
    async fn embed_batch(&self, texts: Vec<String>) -> MemquiraResult<Vec<Vec<f32>>> {
        let mut out = Vec::new();
        for text in &texts {
            out.push(self.embed_text(text).await?);
        }
        Ok(out)
    }
    fn dimensions(&self) -> usize {
        512
    }
}

#[derive(Default)]
struct Llm {
    replies: Mutex<Vec<Vec<CandidateFact>>>,
}

#[async_trait]
impl LlmProvider for Llm {
    async fn extract_facts(&self, _: FactExtractionInput) -> MemquiraResult<FactExtractionOutput> {
        Ok(FactExtractionOutput::from_candidates(
            self.replies.lock().unwrap().remove(0),
        ))
    }
    async fn classify_fact_operation(
        &self,
        _: FactClassificationInput,
    ) -> MemquiraResult<FactOperationDecision> {
        Ok(FactOperationDecision {
            operation: FactOperation::Add,
            target_fact_id: None,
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
    llm: Arc<Llm>,
    engine: MemoryEngine,
}

fn tenant() -> TenantContext {
    TenantContext::new("org_m", "user_m").unwrap()
}

impl World {
    fn new(same_vector: bool, episodes: bool, rewrite: TemporalRewrite) -> Self {
        let facts = Arc::new(MockFactStore::new());
        let llm = Arc::new(Llm::default());
        let engine = MemoryEngine::new(
            facts.clone(),
            Arc::new(MockVectorStore::new()),
            llm.clone(),
            Arc::new(Embed { same: same_vector }),
        )
        .with_structured_extraction(Some(StructuredExtractionConfig::default()))
        .with_temporal_rewrite(rewrite)
        .with_episodes(episodes.then(|| EpisodeComponents {
            store: Arc::new(MockEpisodeStore::new()),
            vectors: Arc::new(MockVectorStore::new()),
        }));
        Self { facts, llm, engine }
    }

    async fn add(
        &self,
        messages: Vec<MemoryMessage>,
        reply: Vec<CandidateFact>,
    ) -> AddMemoryOutput {
        self.llm.replies.lock().unwrap().push(reply);
        self.engine
            .add_memory(AddMemoryInput {
                tenant: tenant(),
                messages,
                metadata: json!({}),
                session: MemorySession {
                    id: Some("s1".into()),
                    timestamp: Some(Utc.with_ymd_and_hms(2026, 2, 5, 10, 0, 0).unwrap()),
                },
            })
            .await
            .expect("add_memory")
    }

    async fn stored(&self) -> Vec<Fact> {
        self.facts
            .search_facts(FactSearchQuery::new(tenant(), 100))
            .await
            .unwrap()
    }

    async fn texts(&self) -> Vec<String> {
        let mut texts: Vec<String> = self.stored().await.into_iter().map(|f| f.content).collect();
        texts.sort();
        texts
    }
}

fn said(role: MessageRole, id: Option<&str>, text: &str) -> MemoryMessage {
    MemoryMessage {
        role,
        content: text.to_string(),
        message_id: id.map(str::to_string),
        timestamp: Some(Utc.with_ymd_and_hms(2026, 2, 5, 10, 0, 0).unwrap()),
        ..Default::default()
    }
}

fn fact(text: &str, cites: &[&str]) -> CandidateFact {
    CandidateFact::new(text, MemoryType::Event, 0.9, 0.9, None, json!({}))
        .unwrap()
        .with_structure(FactStructure {
            source_message_ids: cites.iter().map(|id| id.to_string()).collect(),
            ..Default::default()
        })
}

const PLAN: &str = "The user is moving to Madrid with their sister Ana.";
const MAYBE: &str = "The user is probably moving to Madrid with their sister Ana.";
const CANCELLED: &str = "The user is not moving to Madrid with their sister Ana.";

/// Two statements in two requests, under the wording rule and under the embedding rule.
async fn two_requests(first: &str, second: &str, episodes: bool) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for same_vector in [false, true] {
        let world = World::new(same_vector, episodes, TemporalRewrite::Legacy);
        for (id, text) in [("m1", first), ("m2", second)] {
            world
                .add(
                    vec![said(MessageRole::User, Some(id), text)],
                    vec![fact(text, &[id])],
                )
                .await;
        }
        out.push(world.texts().await);
    }
    out
}

#[tokio::test]
async fn cancellations_and_confirmations_are_not_duplicates() {
    for (first, second) in [
        (PLAN, CANCELLED),
        (CANCELLED, PLAN),
        (MAYBE, PLAN),
        (PLAN, MAYBE),
        (
            "The user's trip to Oslo with the hiking club this autumn is on.",
            "The user's trip to Oslo with the hiking club this autumn is cancelled.",
        ),
        (
            "The user plans to work at the Halden bakery with Ana and Tom.",
            "The user stopped work at the Halden bakery with Ana and Tom.",
        ),
        (
            "The user drinks tea but not coffee.",
            "The user drinks coffee but not tea.",
        ),
    ] {
        for episodes in [false, true] {
            for texts in two_requests(first, second, episodes).await {
                assert_eq!(texts.len(), 2, "{first:?} then {second:?}: {texts:?}");
            }
        }
    }
}

#[tokio::test]
async fn restatements_are_still_duplicates() {
    for (first, second) in [
        (PLAN, "The user is moving to Madrid with their sister, Ana."),
        (
            CANCELLED,
            "The user isn't moving to Madrid with their sister Ana.",
        ),
        (
            MAYBE,
            "The user is likely moving to Madrid with their sister Ana.",
        ),
        (
            "The user has no siblings.",
            "The user doesn't have any siblings.",
        ),
        ("The user no longer smokes.", "The user stopped smoking."),
        (
            "The user runs every morning.",
            "The user runs each morning.",
        ),
        (
            "Since 2019, The user works at the Halden bakery.",
            "The user works at the Halden bakery.",
        ),
    ] {
        // Under the embedding rule, which is what finds paraphrases.
        let texts = &two_requests(first, second, true).await[1];
        assert_eq!(texts.len(), 1, "{first:?} then {second:?}: {texts:?}");
    }
}

/// The same message delivered again is a replay whatever the model makes of it the second time.
#[tokio::test]
async fn a_replayed_message_read_differently_adds_nothing() {
    for episodes in [false, true] {
        for same_vector in [false, true] {
            let world = World::new(same_vector, episodes, TemporalRewrite::Legacy);
            for reading in [MAYBE, PLAN] {
                world
                    .add(
                        vec![said(MessageRole::User, Some("m1"), MAYBE)],
                        vec![fact(reading, &["m1"])],
                    )
                    .await;
            }
            assert_eq!(world.texts().await, [MAYBE], "episodes {episodes}");
        }
    }
}

/// One message can say both; the replay rule must not merge what one request adds.
#[tokio::test]
async fn opposite_statements_of_one_message_are_both_kept() {
    for episodes in [false, true] {
        for same_vector in [false, true] {
            let world = World::new(same_vector, episodes, TemporalRewrite::Legacy);
            world
                .add(
                    vec![said(MessageRole::User, Some("m1"), "both")],
                    vec![
                        fact("The user eats fish at the works canteen with Ana.", &["m1"]),
                        fact(
                            "The user does not eat fish at the works canteen with Ana.",
                            &["m1"],
                        ),
                    ],
                )
                .await;
            assert_eq!(world.texts().await.len(), 2, "episodes {episodes}");
        }
    }
}

#[tokio::test]
async fn the_source_is_the_role_of_the_cited_message() {
    use MessageRole::{Assistant, User};
    let u = |id| said(User, id, "My cholesterol is high.");
    let a = |id| said(Assistant, id, "You could go vegetarian.");
    for (messages, cites, expected) in [
        (
            vec![u(Some("u1")), a(Some("a1"))],
            vec!["a1"],
            MemorySource::AssistantMessage,
        ),
        (
            vec![u(Some("u1")), a(Some("a1"))],
            vec!["u1"],
            MemorySource::UserMessage,
        ),
        // The user took it up: it is theirs.
        (
            vec![a(Some("a1")), u(Some("u1"))],
            vec!["a1", "u1"],
            MemorySource::UserMessage,
        ),
        // Both spoke and nothing says who said it: not attributed, least of all to the user.
        (
            vec![u(Some("u1")), a(Some("a1"))],
            vec![],
            MemorySource::System,
        ),
        (vec![u(None), a(None)], vec!["m9"], MemorySource::System),
        // No citation, but only one role spoke.
        (vec![a(None)], vec![], MemorySource::AssistantMessage),
    ] {
        let world = World::new(false, false, TemporalRewrite::Legacy);
        world
            .add(
                messages,
                vec![fact("The user is going vegetarian.", &cites)],
            )
            .await;
        assert_eq!(world.stored().await[0].source, expected, "cites {cites:?}");
    }
}

/// The user stating what so far only the assistant had said makes the memory the user's.
#[tokio::test]
async fn a_user_restatement_takes_over_an_assistant_memory() {
    let world = World::new(false, false, TemporalRewrite::Legacy);
    let text = "The user is going vegetarian.";
    world
        .add(
            vec![said(MessageRole::Assistant, Some("a1"), text)],
            vec![fact(text, &["a1"])],
        )
        .await;
    assert_eq!(
        world.stored().await[0].source,
        MemorySource::AssistantMessage
    );
    world
        .add(
            vec![said(MessageRole::User, Some("u1"), text)],
            vec![fact(text, &["u1"])],
        )
        .await;
    let stored = world.stored().await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].source, MemorySource::UserMessage);
    assert_eq!(stored[0].structure.source_message_ids, ["a1", "u1"]);
    // The same for a memory nobody could be named for.
    let world = World::new(false, false, TemporalRewrite::Legacy);
    let mixed = vec![
        said(MessageRole::User, Some("u1"), "Hm."),
        said(MessageRole::Assistant, Some("a1"), "Noted."),
    ];
    world.add(mixed, vec![fact(text, &[])]).await;
    assert_eq!(world.stored().await[0].source, MemorySource::System);
    world
        .add(
            vec![said(MessageRole::User, Some("u2"), text)],
            vec![fact(text, &["u2"])],
        )
        .await;
    assert_eq!(world.stored().await[0].source, MemorySource::UserMessage);
    // A user who says less than the assistant did does not vouch for the rest.
    let world2 = World::new(false, false, TemporalRewrite::Legacy);
    let longer = "Ana works at the Halden bakery in town since 2019.";
    let shorter = "Ana works at the Halden bakery in town.";
    for (role, id, text) in [
        (MessageRole::Assistant, "a1", longer),
        (MessageRole::User, "u1", shorter),
    ] {
        world2
            .add(vec![said(role, Some(id), text)], vec![fact(text, &[id])])
            .await;
    }
    for stored in world2.stored().await {
        if stored.content.contains("2019") {
            assert_eq!(stored.source, MemorySource::AssistantMessage);
        }
    }
    // The assistant repeating a user's memory does not take it back.
    world
        .add(
            vec![said(MessageRole::Assistant, Some("a2"), text)],
            vec![fact(text, &["a2"])],
        )
        .await;
    assert_eq!(world.stored().await[0].source, MemorySource::UserMessage);
}
