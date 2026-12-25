//! Current-memory semantics: what "current" means is decided by the stored rows, not by the ingest
//! configuration, and a statement that was superseded can become current again as a new row.
//!
//! Invented data, mock stores, a scripted extractor and an oracle classifier (it updates its
//! labelled target when that fact is offered, and adds otherwise). No model calls.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use memquira_common::MemquiraResult;
use memquira_core::ports::{
    EmbeddingProvider, FactClassificationInput, FactExtractionInput, LlmProvider,
    SummarizationInput, VectorRecord, VectorSearchQuery, VectorSearchResult, VectorStore,
};
use memquira_core::{
    AddMemoryInput, AddMemoryOutput, BuildContextInput, CandidateFact, DedupValueGuard,
    DeleteMemoryInput, EmbeddingDeduplicationConfig, EpisodeComponents, ExportUserDataInput, Fact,
    FactExtractionOutput, FactOperation, FactOperationDecision, FactSearchQuery, FactStore,
    FactStructure, ImportMode, ImportUserDataInput, MemoryEngine, MemoryMessage, MemorySession,
    MemorySource, MemoryType, MessageRole, RelatedFactMatcher, RetrievalMode,
    SearchCandidatesInput, SearchMemoryInput, SearchMemoryOutput, SearchOptions, TenantContext,
};
use memquira_storage::{MockEpisodeStore, MockFactStore, MockVectorStore};
use serde_json::json;
use uuid::Uuid;

const DIMS: usize = 256;
const LISBON: &str = "Maya lives in Lisbon.";
const BERLIN: &str = "Maya lives in Berlin.";
const PORTO: &str = "Maya lives in Porto.";
const ALL_MODES: [RetrievalMode; 4] = [
    RetrievalMode::Hybrid,
    RetrievalMode::Semantic,
    RetrievalMode::Fulltext,
    RetrievalMode::Rrf,
];

/// Bag-of-words vectors: cosine = word overlap.
fn lexical(text: &str) -> Vec<f32> {
    let mut v = vec![0.0_f32; DIMS];
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let mut h: u64 = 1_469_598_103_934_665_603;
        for b in word.to_lowercase().bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(1_099_511_628_211);
        }
        v[(h % DIMS as u64) as usize] += 1.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter().map(|x| x / norm).collect()
}

struct Lexical;

#[async_trait]
impl EmbeddingProvider for Lexical {
    async fn embed_text(&self, text: &str) -> MemquiraResult<Vec<f32>> {
        Ok(lexical(text))
    }
    async fn embed_batch(&self, texts: Vec<String>) -> MemquiraResult<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| lexical(t)).collect())
    }
    fn dimensions(&self) -> usize {
        DIMS
    }
}

#[derive(Default)]
struct Script {
    next: Mutex<Vec<CandidateFact>>,
    /// Candidate text -> the text of the fact it updates, when that fact is offered.
    updates: Mutex<BTreeMap<String, String>>,
}

#[async_trait]
impl LlmProvider for Script {
    async fn extract_facts(&self, _: FactExtractionInput) -> MemquiraResult<FactExtractionOutput> {
        Ok(FactExtractionOutput::from_candidates(std::mem::take(
            &mut *self.next.lock().unwrap(),
        )))
    }
    async fn classify_fact_operation(
        &self,
        input: FactClassificationInput,
    ) -> MemquiraResult<FactOperationDecision> {
        let wanted = self
            .updates
            .lock()
            .unwrap()
            .get(&input.candidate_fact.content)
            .cloned();
        let target = wanted.and_then(|text| {
            input
                .existing_facts
                .iter()
                .find(|fact| fact.content == text)
        });
        Ok(FactOperationDecision {
            operation: if target.is_some() {
                FactOperation::Update
            } else {
                FactOperation::Add
            },
            target_fact_id: target.map(|fact| fact.id),
            reason: Some("oracle".to_string()),
            confidence: 0.9,
        })
    }
    async fn summarize_memory(&self, _: SummarizationInput) -> MemquiraResult<String> {
        Ok(String::new())
    }
}

fn tenant(user: &str) -> TenantContext {
    TenantContext::new("org_current", user).unwrap()
}

/// One set of stores read and written by engines of different configurations.
struct World {
    facts: Arc<MockFactStore>,
    vectors: Arc<MockVectorStore>,
    episodes: Arc<MockEpisodeStore>,
    episode_vectors: Arc<MockVectorStore>,
    script: Arc<Script>,
}

impl World {
    fn new() -> Self {
        Self {
            facts: Arc::new(MockFactStore::new()),
            vectors: Arc::new(MockVectorStore::new()),
            episodes: Arc::new(MockEpisodeStore::new()),
            episode_vectors: Arc::new(MockVectorStore::new()),
            script: Arc::new(Script::default()),
        }
    }

    fn engine(&self, matcher: RelatedFactMatcher) -> MemoryEngine {
        let guard = if matcher == RelatedFactMatcher::Legacy {
            DedupValueGuard::Off
        } else {
            DedupValueGuard::On
        };
        MemoryEngine::new(
            self.facts.clone(),
            self.vectors.clone(),
            self.script.clone(),
            Arc::new(Lexical),
        )
        .with_min_importance(0.0)
        .with_search_max_limit(100)
        .unwrap()
        .with_embedding_dedup_config(EmbeddingDeduplicationConfig::default())
        .with_dedup_value_guard(guard)
        .with_related_fact_matcher(matcher)
    }

    /// The correction configuration.
    fn semantic(&self) -> MemoryEngine {
        self.engine(RelatedFactMatcher::SemanticV23)
    }

    /// The default configuration.
    fn default_engine(&self) -> MemoryEngine {
        self.engine(RelatedFactMatcher::Legacy)
    }

    /// One message with one extracted statement; `updates` names the fact it corrects.
    async fn say(
        &self,
        engine: &MemoryEngine,
        user: &str,
        message_id: Option<&str>,
        text: &str,
        updates: Option<&str>,
    ) -> AddMemoryOutput {
        if let Some(target) = updates {
            self.script
                .updates
                .lock()
                .unwrap()
                .insert(text.to_string(), target.to_string());
        }
        *self.script.next.lock().unwrap() = vec![
            CandidateFact::new(text, MemoryType::Profile, 0.9, 0.9, None, json!({}))
                .unwrap()
                .with_structure(FactStructure {
                    subject: Some("Maya".to_string()),
                    session_id: Some("s1".to_string()),
                    source_message_ids: message_id.iter().map(|id| id.to_string()).collect(),
                    ..Default::default()
                }),
        ];
        engine
            .add_memory(AddMemoryInput {
                tenant: tenant(user),
                messages: vec![MemoryMessage {
                    role: MessageRole::User,
                    content: text.to_string(),
                    message_id: message_id.map(str::to_string),
                    ..Default::default()
                }],
                metadata: json!({}),
                session: Default::default(),
            })
            .await
            .unwrap()
    }

    async fn rows(&self, user: &str) -> Vec<Fact> {
        let mut rows = self
            .facts
            .search_facts(FactSearchQuery::new(tenant(user), 1000))
            .await
            .unwrap();
        rows.sort_by_key(|fact| fact.recorded_at);
        rows
    }

    async fn current(&self, user: &str) -> Vec<String> {
        self.rows(user)
            .await
            .into_iter()
            .filter(Fact::is_active)
            .map(|fact| fact.content)
            .collect()
    }

    /// A stored fact with its vector; superseded when `replacement` is given.
    async fn seed(&self, user: &str, text: &str, replacement: Option<Uuid>) -> Fact {
        let mut fact = Fact::new(
            Uuid::new_v4(),
            "org_current",
            user,
            MemoryType::Profile,
            text,
            None,
            MemorySource::UserMessage,
            0.9,
            0.9,
            None,
            None,
            Utc::now(),
            Utc::now(),
            json!({}),
        )
        .unwrap()
        .with_structure(FactStructure {
            subject: Some("Maya".to_string()),
            ..Default::default()
        });
        if let Some(replacement) = replacement {
            fact.superseded_at = Some(Utc::now());
            fact.superseded_by = Some(replacement);
        }
        self.facts
            .insert_fact(&tenant(user), fact.clone())
            .await
            .unwrap();
        self.vectors
            .upsert_vector(
                &tenant(user),
                VectorRecord {
                    id: Uuid::new_v4(),
                    fact_id: fact.id,
                    org_id: fact.org_id.clone(),
                    user_id: fact.user_id.clone(),
                    embedding: lexical(text),
                    content: text.to_string(),
                    memory_type: fact.memory_type,
                    metadata: json!({}),
                },
            )
            .await
            .unwrap();
        fact
    }
}

async fn search(
    engine: &MemoryEngine,
    user: &str,
    query: &str,
    mode: RetrievalMode,
    limit: usize,
    include_history: bool,
) -> SearchMemoryOutput {
    engine
        .search_memory_with_options(
            SearchMemoryInput {
                tenant: tenant(user),
                query: query.to_string(),
                limit,
                memory_types: None,
                metadata_filter: None,
            },
            SearchOptions {
                mode: Some(mode),
                user_names: Vec::new(),
                include_history,
            },
        )
        .await
        .unwrap()
}

fn texts(output: &SearchMemoryOutput) -> Vec<&str> {
    output.results.iter().map(|r| r.content.as_str()).collect()
}

/// Both context endpoints, without history.
async fn contexts(engine: &MemoryEngine, user: &str) -> [String; 2] {
    let formatted = engine
        .build_context(BuildContextInput {
            tenant: tenant(user),
            query: "Maya lives".to_string(),
            ..BuildContextInput::default()
        })
        .await
        .unwrap()
        .context;
    let prompt = engine
        .d76_context(memquira_core::d76_context::D76ContextInput {
            tenant: tenant(user),
            query: "Maya lives".to_string(),
            token_budget: 1500,
        })
        .await
        .unwrap()
        .context
        .text;
    [formatted, prompt]
}

#[tokio::test]
async fn moving_back_is_stored_as_a_new_version_of_the_statement() {
    let world = World::new();
    let engine = world.semantic();
    let moves = [
        (LISBON, None),
        (BERLIN, Some(LISBON)),
        (LISBON, Some(BERLIN)),
        (BERLIN, Some(LISBON)),
        (LISBON, Some(BERLIN)),
        (PORTO, Some(LISBON)),
        (LISBON, Some(PORTO)),
    ];
    let mut earlier: Vec<Fact> = Vec::new();
    for (step, (text, corrects)) in moves.into_iter().enumerate() {
        let id = format!("m{step}");
        let output = world.say(&engine, "maya", Some(&id), text, corrects).await;
        assert_eq!(output.added, 1, "step {step}: {output:?}");
        assert_eq!(world.current("maya").await, vec![text], "step {step}");
        for mode in [RetrievalMode::Hybrid, RetrievalMode::Semantic] {
            let found = search(&engine, "maya", "Maya lives", mode, 10, false).await;
            assert_eq!(texts(&found), vec![text], "step {step} {mode:?}");
        }

        // The sequence is kept: one row per statement, linked to its successor, never rewritten.
        let rows = world.rows("maya").await;
        assert_eq!(rows.len(), step + 1);
        for pair in rows.windows(2) {
            assert_eq!(pair[0].superseded_by, Some(pair[1].id), "step {step}");
            assert!(pair[0].superseded_at.is_some());
        }
        for old in &earlier {
            let now = rows.iter().find(|fact| fact.id == old.id).unwrap();
            assert_eq!(now.content, old.content);
            assert_eq!(now.recorded_at, old.recorded_at);
            if !old.is_active() {
                assert_eq!(now, old, "a historical row changed at step {step}");
            }
        }
        earlier = rows;
    }
}

#[tokio::test]
async fn moving_back_without_message_ids_is_also_a_new_version() {
    let world = World::new();
    let engine = world.semantic();
    world.say(&engine, "maya", None, LISBON, None).await;
    world.say(&engine, "maya", None, BERLIN, Some(LISBON)).await;
    world.say(&engine, "maya", None, LISBON, Some(BERLIN)).await;
    assert_eq!(world.current("maya").await, vec![LISBON]);
    assert_eq!(world.rows("maya").await.len(), 3);
}

/// The same words in another order: not the same text, but the token-overlap and embedding rules
/// both match the superseded row.
#[tokio::test]
async fn a_reworded_superseded_statement_does_not_block_its_return() {
    let world = World::new();
    let engine = world.semantic();
    world.say(&engine, "maya", Some("m1"), LISBON, None).await;
    world
        .say(&engine, "maya", Some("m2"), BERLIN, Some(LISBON))
        .await;
    let output = world
        .say(
            &engine,
            "maya",
            Some("m3"),
            "In Lisbon Maya lives.",
            Some(BERLIN),
        )
        .await;
    assert_eq!(output.added, 1, "{output:?}");
    assert_eq!(world.current("maya").await, vec!["In Lisbon Maya lives."]);
}

#[tokio::test]
async fn a_duplicate_of_a_current_fact_is_still_not_stored_twice() {
    for semantic in [true, false] {
        let world = World::new();
        let engine = if semantic {
            world.semantic()
        } else {
            world.default_engine()
        };
        world.say(&engine, "maya", Some("m1"), LISBON, None).await;
        let output = world
            .say(&engine, "maya", Some("m2"), "maya lives in lisbon", None)
            .await;
        assert_eq!((output.added, output.noop), (0, 1), "{output:?}");
        assert_eq!(world.rows("maya").await.len(), 1);

        if semantic {
            // Also while an identical superseded row exists.
            world
                .say(&engine, "maya", Some("m3"), BERLIN, Some(LISBON))
                .await;
            world
                .say(&engine, "maya", Some("m4"), LISBON, Some(BERLIN))
                .await;
            let output = world.say(&engine, "maya", Some("m5"), LISBON, None).await;
            assert_eq!((output.added, output.noop), (0, 1), "{output:?}");
            assert_eq!(world.rows("maya").await.len(), 3);
        }
    }
}

/// Re-sending an old message is a retry, not a new statement: it must not undo the correction.
#[tokio::test]
async fn re_sending_the_message_of_a_superseded_statement_changes_nothing() {
    let world = World::new();
    let engine = world.semantic();
    world.say(&engine, "maya", Some("m1"), LISBON, None).await;
    world
        .say(&engine, "maya", Some("m2"), BERLIN, Some(LISBON))
        .await;
    let before = world.rows("maya").await;
    for text in [LISBON, "In Lisbon Maya lives."] {
        let output = world
            .say(&engine, "maya", Some("m1"), text, Some(BERLIN))
            .await;
        assert_eq!((output.added, output.noop), (0, 1), "{text}: {output:?}");
        assert_eq!(world.rows("maya").await, before, "{text}");
    }
}

/// What an engine with corrections enabled superseded stays out of the current reads of an engine
/// without them, on every read path, and is still there as marked history.
#[tokio::test]
async fn switching_the_correction_settings_off_and_on_does_not_revive_history() {
    let world = World::new();
    let semantic = world.semantic();
    world.say(&semantic, "maya", Some("m1"), LISBON, None).await;
    world
        .say(&semantic, "maya", Some("m2"), BERLIN, Some(LISBON))
        .await;

    let engines = [
        ("legacy", world.default_engine()),
        ("semantic", world.semantic()),
        ("legacy again", world.default_engine()),
    ];
    for (name, engine) in &engines {
        for mode in ALL_MODES {
            let now = search(engine, "maya", "Maya lives", mode, 10, false).await;
            assert_eq!(texts(&now), vec![BERLIN], "{name} {mode:?}");
            assert!(now.history.is_empty());

            let mut all = search(engine, "maya", "Maya lives", mode, 10, true).await;
            all.results.sort_by(|a, b| a.content.cmp(&b.content));
            assert_eq!(texts(&all), vec![BERLIN, LISBON], "{name} {mode:?}");
            assert_eq!(all.history.len(), 1, "{name} {mode:?}");
            assert_eq!(all.history[0].status(), "superseded");
        }
        for text in contexts(engine, "maya").await {
            assert!(
                text.contains("Berlin") && !text.contains("Lisbon"),
                "{name}: {text}"
            );
        }
    }

    // Writing in the default configuration: a restatement of the superseded value is a new fact.
    world
        .say(&engines[0].1, "maya", Some("m3"), LISBON, None)
        .await;
    assert_eq!(world.rows("maya").await.len(), 3);
}

/// Many superseded facts nearer to the query than the current ones must not use up the top-k.
#[tokio::test]
async fn history_does_not_use_up_the_retrieval_limit() {
    let world = World::new();
    let keep = world
        .seed(
            "maya",
            "Maya status is green and stable for release seven",
            None,
        )
        .await;
    let other = world
        .seed(
            "maya",
            "Maya status is amber and noisy for release eight",
            None,
        )
        .await;
    for _ in 0..120 {
        world.seed("maya", "Maya status is", Some(keep.id)).await;
    }
    for engine in [world.default_engine(), world.semantic()] {
        for mode in ALL_MODES {
            for limit in [1, 2, 5] {
                let found = search(&engine, "maya", "Maya status is", mode, limit, false).await;
                assert_eq!(found.results.len(), limit.min(2), "{mode:?} limit {limit}");
                assert!(
                    found
                        .results
                        .iter()
                        .all(|r| r.fact_id == keep.id || r.fact_id == other.id)
                );
            }
            let all = search(&engine, "maya", "Maya status is", mode, 5, true).await;
            assert_eq!(all.results.len(), 5, "{mode:?}");
        }
    }
}

/// The same for the lookups of the write path: the current fact is still found as a duplicate and
/// as the target of a correction behind many superseded versions.
#[tokio::test]
async fn history_does_not_hide_the_current_fact_from_the_write_path() {
    let world = World::new();
    let engine = world.semantic();
    let now = world.seed("maya", "Maya in Berlin lives.", None).await;
    for _ in 0..60 {
        world.seed("maya", BERLIN, Some(now.id)).await;
    }
    // A duplicate of the current row, whose superseded versions match better.
    let output = world.say(&engine, "maya", Some("m1"), BERLIN, None).await;
    assert_eq!((output.added, output.noop), (0, 1), "{output:?}");
    let rows = world.rows("maya").await;
    let current = rows.iter().find(|fact| fact.id == now.id).unwrap();
    assert_eq!(
        current.structure.source_message_ids,
        vec!["m1"],
        "the restatement is recorded on the current fact"
    );

    let output = world
        .say(
            &engine,
            "maya",
            Some("m2"),
            LISBON,
            Some("Maya in Berlin lives."),
        )
        .await;
    assert_eq!((output.added, output.invalidated), (1, 1), "{output:?}");
    assert_eq!(world.current("maya").await, vec![LISBON]);
}

#[tokio::test]
async fn one_users_history_never_affects_another_user() {
    let world = World::new();
    let engine = world.semantic();
    world.say(&engine, "maya", Some("m1"), LISBON, None).await;
    world
        .say(&engine, "maya", Some("m2"), BERLIN, Some(LISBON))
        .await;
    // Same message id, same text, another user: that user's first statement.
    let output = world.say(&engine, "omar", Some("m1"), LISBON, None).await;
    assert_eq!(output.added, 1);
    for history in [false, true] {
        let found = search(
            &engine,
            "omar",
            "Maya lives",
            RetrievalMode::Hybrid,
            10,
            history,
        )
        .await;
        assert_eq!(texts(&found), vec![LISBON]);
        assert!(found.history.is_empty());
    }
    assert_eq!(world.current("maya").await, vec![BERLIN]);
}

/// Deleting the current value does not bring the superseded one back, and stating the superseded
/// value again afterwards makes it current.
#[tokio::test]
async fn deleting_the_current_value_does_not_revive_history() {
    let world = World::new();
    let engine = world.semantic();
    world.say(&engine, "maya", Some("m1"), LISBON, None).await;
    world
        .say(&engine, "maya", Some("m2"), BERLIN, Some(LISBON))
        .await;
    let berlin = world.rows("maya").await[1].id;
    engine
        .delete_memory(DeleteMemoryInput {
            tenant: tenant("maya"),
            memory_id: berlin,
        })
        .await
        .unwrap();
    for mode in ALL_MODES {
        let found = search(&engine, "maya", "Maya lives", mode, 10, false).await;
        assert!(found.results.is_empty(), "{mode:?}");
    }
    let output = world.say(&engine, "maya", Some("m3"), LISBON, None).await;
    assert_eq!(output.added, 1);
    assert_eq!(world.current("maya").await, vec![LISBON]);
}

// ------------------------------------------------------------------ messages delivered again

/// One extracted statement of a request: text, the messages the model cited, the fact it corrects.
type Said<'a> = (&'a str, &'a [&'a str], Option<&'a str>);
/// A message: client id and text.
type Sent<'a> = (Option<&'a str>, &'a str);

impl World {
    fn with_episodes(&self, engine: MemoryEngine) -> MemoryEngine {
        engine.with_episodes(Some(EpisodeComponents {
            store: self.episodes.clone(),
            vectors: self.episode_vectors.clone(),
        }))
    }

    /// One request of a session. `messages` are (id, text); every statement carries the session.
    async fn request(
        &self,
        engine: &MemoryEngine,
        session: &str,
        messages: &[Sent<'_>],
        said: &[Said<'_>],
    ) -> AddMemoryOutput {
        for (text, _, updates) in said {
            if let Some(target) = updates {
                self.script
                    .updates
                    .lock()
                    .unwrap()
                    .insert(text.to_string(), target.to_string());
            }
        }
        *self.script.next.lock().unwrap() = said
            .iter()
            .map(|(text, cited, _)| {
                CandidateFact::new(*text, MemoryType::Profile, 0.9, 0.9, None, json!({}))
                    .unwrap()
                    .with_structure(FactStructure {
                        subject: Some("Maya".to_string()),
                        session_id: Some(session.to_string()),
                        source_message_ids: cited.iter().map(|id| id.to_string()).collect(),
                        ..Default::default()
                    })
            })
            .collect();
        engine
            .add_memory(AddMemoryInput {
                tenant: tenant("maya"),
                messages: messages
                    .iter()
                    .map(|(id, text)| MemoryMessage {
                        role: MessageRole::User,
                        content: text.to_string(),
                        message_id: id.map(str::to_string),
                        ..Default::default()
                    })
                    .collect(),
                metadata: json!({}),
                session: MemorySession {
                    id: Some(session.to_string()),
                    timestamp: None,
                },
            })
            .await
            .unwrap()
    }
}

/// Client message ids are unique within a session only. A new message whose id equals one of
/// another session, recorded on the superseded fact as a restatement, is still a new statement.
#[tokio::test]
async fn a_message_id_reused_in_another_session_does_not_block_moving_back() {
    for episodes in [true, false] {
        let world = World::new();
        let mut engine = world.semantic();
        if episodes {
            engine = world.with_episodes(engine);
        }
        let m = |id: &'static str, text: &'static str| [(Some(id), text)];
        world
            .request(
                &engine,
                "s1",
                &m("1", "I live in Lisbon"),
                &[(LISBON, &["1"], None)],
            )
            .await;
        world
            .request(
                &engine,
                "s2",
                &m("3", "Lisbon is home"),
                &[(LISBON, &["3"], None)],
            )
            .await;
        assert_eq!(
            world.rows("maya").await[0].structure.source_message_ids,
            vec!["1", "3"]
        );
        world
            .request(
                &engine,
                "s1",
                &m("2", "I moved to Berlin"),
                &[(BERLIN, &["2"], Some(LISBON))],
            )
            .await;
        let output = world
            .request(
                &engine,
                "s1",
                &m("3", "I moved back to Lisbon"),
                &[(LISBON, &["3"], Some(BERLIN))],
            )
            .await;
        assert_eq!(output.added, 1, "episodes {episodes}: {output:?}");
        assert_eq!(world.current("maya").await, vec![LISBON]);
    }
}

/// With episodes on, an old message is recognised however it comes back: from another session, in
/// a window with others, without a citation, or without any ids on the stored fact.
#[tokio::test]
async fn an_old_message_delivered_again_never_undoes_a_correction() {
    let world = World::new();
    let engine = world.with_episodes(world.semantic());
    let (a, b, c) = (
        "I live in Lisbon",
        "I moved to Berlin",
        "I moved back to Lisbon",
    );
    let one = |id: &'static str, text: &'static str| [(Some(id), text)];
    world
        .request(&engine, "s1", &one("m1", a), &[(LISBON, &["m1"], None)])
        .await;
    // Restated in another session: a duplicate, recorded on the fact of session s1.
    world
        .request(&engine, "s2", &one("m7", a), &[(LISBON, &["m7"], None)])
        .await;
    world
        .request(
            &engine,
            "s1",
            &one("m2", b),
            &[(BERLIN, &["m2"], Some(LISBON))],
        )
        .await;
    world
        .request(
            &engine,
            "s1",
            &one("m3", c),
            &[(LISBON, &["m3"], Some(BERLIN))],
        )
        .await;
    world
        .request(
            &engine,
            "s1",
            &one("m4", "Now I live in Porto"),
            &[(PORTO, &["m4"], Some(LISBON))],
        )
        .await;
    let before = world.rows("maya").await;
    assert_eq!(before.len(), 4);
    assert_eq!(world.current("maya").await, vec![PORTO]);

    let deliveries: Vec<(&str, Vec<Sent<'_>>, Vec<Said<'_>>)> = vec![
        (
            "s2",
            one("m7", a).to_vec(),
            vec![(LISBON, &["m7"], Some(PORTO))],
        ),
        (
            "s1",
            one("m2", b).to_vec(),
            vec![(BERLIN, &["m2"], Some(PORTO))],
        ),
        // A window: the model cites messages of two versions, one message, or none.
        (
            "s1",
            vec![(Some("m1"), a), (Some("m3"), c)],
            vec![(LISBON, &["m1", "m3"], Some(PORTO))],
        ),
        (
            "s1",
            vec![(Some("m1"), a), (Some("m2"), b), (Some("m3"), c)],
            vec![
                (LISBON, &[], Some(PORTO)),
                (BERLIN, &["m2"], Some(PORTO)),
                (LISBON, &["m3"], Some(PORTO)),
            ],
        ),
    ];
    for (session, messages, said) in &deliveries {
        let output = world.request(&engine, session, messages, said).await;
        assert_eq!(
            (output.added, output.noop),
            (0, said.len()),
            "{session} {messages:?}: {output:?}"
        );
        assert_eq!(world.rows("maya").await, before, "{session} {messages:?}");
    }

    // A window with a new message in it: the new statement counts, the old ones do not.
    let output = world
        .request(
            &engine,
            "s1",
            &[(Some("m1"), a), (Some("m9"), "Berlin again since Monday")],
            &[
                (LISBON, &["m1"], Some(PORTO)),
                (BERLIN, &["m9"], Some(PORTO)),
            ],
        )
        .await;
    assert_eq!((output.added, output.noop), (1, 1), "{output:?}");
    assert_eq!(world.current("maya").await, vec![BERLIN]);
}

/// One request that carries both the correction and the return.
#[tokio::test]
async fn moving_away_and_back_inside_one_request() {
    let world = World::new();
    let engine = world.with_episodes(world.semantic());
    world
        .request(
            &engine,
            "s1",
            &[(Some("m1"), "I live in Lisbon")],
            &[(LISBON, &["m1"], None)],
        )
        .await;
    let window = [
        (Some("m2"), "I moved to Berlin"),
        (Some("m3"), "I moved back to Lisbon"),
    ];
    // Delivered twice: the second delivery finds every statement already dealt with.
    for added in [2, 0] {
        let output = world
            .request(
                &engine,
                "s1",
                &window,
                &[
                    (BERLIN, &["m2"], Some(LISBON)),
                    (LISBON, &["m3"], Some(BERLIN)),
                ],
            )
            .await;
        assert_eq!(output.added, added, "{output:?}");
        assert_eq!(world.current("maya").await, vec![LISBON]);
        assert_eq!(world.rows("maya").await.len(), 3);
    }
}

/// The message was received, but its first processing failed: the retry still states it anew.
#[tokio::test]
async fn a_retry_after_a_failed_attempt_is_not_taken_for_an_old_message() {
    let world = World::new();
    let engine = world.with_episodes(world.semantic());
    let send = |id: &'static str, text: &'static str| [(Some(id), text)];
    world
        .request(
            &engine,
            "s1",
            &send("m1", "I live in Lisbon"),
            &[(LISBON, &["m1"], None)],
        )
        .await;
    world
        .request(
            &engine,
            "s1",
            &send("m2", "I moved to Berlin"),
            &[(BERLIN, &["m2"], Some(LISBON))],
        )
        .await;
    // Attempt 1 stored the message; extraction returned nothing.
    world
        .request(&engine, "s1", &send("m3", "I moved back to Lisbon"), &[])
        .await;
    let output = world
        .request(
            &engine,
            "s1",
            &send("m3", "I moved back to Lisbon"),
            &[(LISBON, &["m3"], Some(BERLIN))],
        )
        .await;
    assert_eq!(output.added, 1, "{output:?}");
    assert_eq!(world.current("maya").await, vec![LISBON]);
}

/// Messages received during an outage and processed late, in order: the return was received before
/// the correction was processed, but it was never processed itself, so it is a new statement.
#[tokio::test]
async fn a_return_received_before_the_correction_was_processed_is_not_lost() {
    let (b, c) = ("I moved to Berlin", "I moved back to Lisbon");
    let world = World::new();
    let engine = world.with_episodes(world.semantic());
    let send = |id: &'static str, text: &'static str| [(Some(id), text)];
    world
        .request(
            &engine,
            "s1",
            &send("m1", "I live in Lisbon"),
            &[(LISBON, &["m1"], None)],
        )
        .await;
    // Both were received; extraction gave nothing.
    world.request(&engine, "s1", &send("m2", b), &[]).await;
    world.request(&engine, "s1", &send("m3", c), &[]).await;
    world
        .request(
            &engine,
            "s1",
            &send("m2", b),
            &[(BERLIN, &["m2"], Some(LISBON))],
        )
        .await;
    let output = world
        .request(
            &engine,
            "s1",
            &send("m3", c),
            &[(LISBON, &["m3"], Some(BERLIN))],
        )
        .await;
    assert_eq!(output.added, 1, "{output:?}");
    assert_eq!(world.current("maya").await, vec![LISBON]);

    // Overlapping windows: the first extraction missed the last message of its window.
    let (d, e) = ("Now I live in Porto", "Lisbon again");
    world
        .request(
            &engine,
            "s1",
            &[(Some("m4"), d), (Some("m5"), e)],
            &[(PORTO, &["m4"], Some(LISBON))],
        )
        .await;
    let output = world
        .request(
            &engine,
            "s1",
            &[(Some("m5"), e), (Some("m6"), "Nice weather")],
            &[(LISBON, &["m5"], Some(PORTO))],
        )
        .await;
    assert_eq!(output.added, 1, "{output:?}");
    assert_eq!(world.current("maya").await, vec![LISBON]);
}

/// A fact stored without a citation, restated from another session: the restated id is the fact's
/// first one. A new message of the fact's session with the same id is still new.
#[tokio::test]
async fn an_uncited_fact_restated_elsewhere_does_not_block_moving_back() {
    let world = World::new();
    let engine = world.with_episodes(world.semantic());
    world
        .request(
            &engine,
            "s1",
            &[(None, "I live in Lisbon")],
            &[(LISBON, &[], None)],
        )
        .await;
    world
        .request(
            &engine,
            "s2",
            &[(Some("3"), "Lisbon is home")],
            &[(LISBON, &["3"], None)],
        )
        .await;
    world
        .request(
            &engine,
            "s1",
            &[(Some("2"), "I moved to Berlin")],
            &[(BERLIN, &["2"], Some(LISBON))],
        )
        .await;
    let output = world
        .request(
            &engine,
            "s1",
            &[(Some("3"), "I moved back to Lisbon")],
            &[(LISBON, &["3"], Some(BERLIN))],
        )
        .await;
    assert_eq!(output.added, 1, "{output:?}");
    assert_eq!(world.current("maya").await, vec![LISBON]);
}

/// An export and import into another deployment keeps the protection: imported messages count as
/// delivered, whatever time the import stored them at.
#[tokio::test]
async fn old_messages_are_recognised_after_an_import() {
    let source = World::new();
    let engine = source.with_episodes(source.semantic());
    let (a, b) = ("I live in Lisbon", "I moved to Berlin");
    let send = |id: &'static str, text: &'static str| [(Some(id), text)];
    source
        .request(&engine, "s1", &send("m1", a), &[(LISBON, &["m1"], None)])
        .await;
    source
        .request(&engine, "s2", &send("m7", a), &[(LISBON, &["m7"], None)])
        .await;
    source
        .request(
            &engine,
            "s1",
            &send("m2", b),
            &[(BERLIN, &["m2"], Some(LISBON))],
        )
        .await;
    let export = engine
        .export_user_data(ExportUserDataInput {
            tenant: tenant("maya"),
            include_events: false,
            include_deleted: false,
        })
        .await
        .unwrap();

    let target = World::new();
    let engine = target.with_episodes(target.semantic());
    engine
        .import_user_data(ImportUserDataInput {
            tenant: tenant("maya"),
            export,
            mode: ImportMode::Append,
            restore_events: false,
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!(target.current("maya").await, vec![BERLIN]);
    for (session, id) in [("s2", "m7"), ("s1", "m1")] {
        let output = target
            .request(
                &engine,
                session,
                &send(id, a),
                &[(LISBON, &[id], Some(BERLIN))],
            )
            .await;
        assert_eq!((output.added, output.noop), (0, 1), "{id}: {output:?}");
        assert_eq!(target.current("maya").await, vec![BERLIN]);
    }
}

/// More history of the same memory type than one dedup read covers: the exact old statement is
/// still found, so its message delivered again changes nothing.
#[tokio::test]
async fn an_old_message_is_recognised_behind_a_long_history() {
    let world = World::new();
    let engine = world.semantic();
    world.say(&engine, "maya", Some("m1"), LISBON, None).await;
    let berlin = world
        .say(&engine, "maya", Some("m2"), BERLIN, Some(LISBON))
        .await;
    let berlin = berlin.memories[0].id;
    for n in 0..70 {
        world
            .seed("maya", &format!("Counter value {n} was read"), Some(berlin))
            .await;
    }
    let before = world.rows("maya").await.len();
    let output = world
        .say(&engine, "maya", Some("m1"), LISBON, Some(BERLIN))
        .await;
    assert_eq!((output.added, output.noop), (0, 1), "{output:?}");
    assert_eq!(world.rows("maya").await.len(), before);
}

/// Deleting a statement that was superseded and made again withholds every message that made it.
#[tokio::test]
async fn deleting_a_returned_statement_withholds_all_of_its_messages() {
    let world = World::new();
    let engine = world.with_episodes(world.semantic());
    let send = |id: &'static str, text: &'static str| [(Some(id), text)];
    world
        .request(
            &engine,
            "s1",
            &send("m1", "I live in Lisbon by the river"),
            &[(LISBON, &["m1"], None)],
        )
        .await;
    world
        .request(
            &engine,
            "s1",
            &send("m2", "I moved to Berlin last week. My dentist is Dr Byrne."),
            &[(BERLIN, &["m2"], Some(LISBON))],
        )
        .await;
    world
        .request(
            &engine,
            "s1",
            &send("m3", "I moved back to Lisbon today"),
            &[(LISBON, &["m3"], Some(BERLIN))],
        )
        .await;
    // The subject of one version is written another way: still the same statement.
    let first = world.rows("maya").await.remove(0);
    world
        .facts
        .update_fact(
            &tenant("maya"),
            Fact {
                structure: FactStructure {
                    subject: Some("the Maya".to_string()),
                    ..first.structure.clone()
                },
                ..first
            },
        )
        .await
        .unwrap();
    // With episodes on, both message-based reads see the messages, and no superseded fact.
    let [_, prompt] = contexts(&engine, "maya").await;
    assert!(prompt.contains("by the river") && prompt.contains("back to Lisbon"));
    // The superseded statement appears only in the note that marks it as outdated.
    assert_eq!(prompt.matches(BERLIN).count(), 1, "{prompt}");
    assert!(
        prompt.contains(&format!(
            "[Outdated: {}. Corrected to: {}]",
            BERLIN.trim_end_matches('.'),
            LISBON.trim_end_matches('.')
        )),
        "{prompt}"
    );
    let candidates = engine
        .search_candidates(SearchCandidatesInput {
            tenant: tenant("maya"),
            query: "Maya lives".to_string(),
            fact_limit: 10,
            episode_limit: 10,
            reference_time: None,
        })
        .await
        .unwrap();
    let facts: Vec<&str> = candidates
        .results
        .iter()
        .filter(|candidate| candidate.content.starts_with("Maya"))
        .map(|candidate| candidate.content.as_str())
        .collect();
    assert_eq!(facts, vec![LISBON]);

    let current = world
        .rows("maya")
        .await
        .into_iter()
        .find(Fact::is_active)
        .unwrap();
    engine
        .delete_memory(DeleteMemoryInput {
            tenant: tenant("maya"),
            memory_id: current.id,
        })
        .await
        .unwrap();
    let [_, prompt] = contexts(&engine, "maya").await;
    assert!(!prompt.contains("Lisbon"), "{prompt}");
    assert!(
        prompt.contains("Dr Byrne"),
        "an unrelated message stays: {prompt}"
    );
    // The history row itself is kept.
    assert_eq!(world.rows("maya").await.len(), 2);
}

// ------------------------------------------------------------------ the widened vector search

/// Counts searches, and can return fewer hits than asked for, as an approximate index may.
struct Counting {
    inner: Arc<MockVectorStore>,
    limits: Mutex<Vec<usize>>,
    at_most: usize,
}

#[async_trait]
impl VectorStore for Counting {
    async fn upsert_vector(&self, t: &TenantContext, r: VectorRecord) -> MemquiraResult<()> {
        self.inner.upsert_vector(t, r).await
    }
    async fn search_vectors(
        &self,
        query: VectorSearchQuery,
    ) -> MemquiraResult<Vec<VectorSearchResult>> {
        self.limits.lock().unwrap().push(query.limit);
        let mut hits = self.inner.search_vectors(query).await?;
        hits.truncate(self.at_most);
        Ok(hits)
    }
    async fn delete_by_fact_id(&self, t: &TenantContext, id: Uuid) -> MemquiraResult<()> {
        self.inner.delete_by_fact_id(t, id).await
    }
    async fn delete_by_user(&self, t: &TenantContext) -> MemquiraResult<()> {
        self.inner.delete_by_user(t).await
    }
}

#[tokio::test]
async fn widening_is_bounded_and_ends_with_short_or_damaged_results() {
    let world = World::new();
    let semantic = |at_most: usize| {
        let vectors = Arc::new(Counting {
            inner: world.vectors.clone(),
            limits: Mutex::new(Vec::new()),
            at_most,
        });
        let engine = MemoryEngine::new(
            world.facts.clone(),
            vectors.clone(),
            world.script.clone(),
            Arc::new(Lexical),
        );
        (engine, vectors)
    };
    let find = async |engine: &MemoryEngine| {
        search(
            engine,
            "maya",
            "Maya status is",
            RetrievalMode::Semantic,
            10,
            false,
        )
        .await
        .results
        .len()
    };

    // Without history: exactly one search, as before.
    for n in 0..3 {
        world
            .seed(
                "maya",
                &format!("Maya status is good on day {n} of the trip"),
                None,
            )
            .await;
    }
    let (engine, vectors) = semantic(usize::MAX);
    assert_eq!(find(&engine).await, 3);
    assert_eq!(*vectors.limits.lock().unwrap(), vec![20]);

    // Fewer current facts than asked for behind 300 superseded ones: one more search.
    let gone = Some(Uuid::new_v4());
    for _ in 0..300 {
        world.seed("maya", "Maya status is", gone).await;
    }
    // A point whose row was deleted.
    let orphan = world.seed("maya", "Maya status is", None).await;
    world
        .facts
        .soft_delete_fact(&tenant("maya"), orphan.id)
        .await
        .unwrap();
    let (engine, vectors) = semantic(usize::MAX);
    assert_eq!(find(&engine).await, 3);
    assert_eq!(*vectors.limits.lock().unwrap(), vec![20, 320]);

    // A store that returns fewer hits than asked for ends the search instead of looping.
    let (engine, vectors) = semantic(50);
    assert_eq!(find(&engine).await, 0);
    assert_eq!(vectors.limits.lock().unwrap().len(), 2);

    // A large history is read in steps, and only as far as needed.
    for _ in 0..1500 {
        world.seed("maya", "Maya status is", gone).await;
    }
    let (engine, vectors) = semantic(usize::MAX);
    assert_eq!(find(&engine).await, 3);
    assert_eq!(*vectors.limits.lock().unwrap(), vec![20, 1000, 1820]);
}
