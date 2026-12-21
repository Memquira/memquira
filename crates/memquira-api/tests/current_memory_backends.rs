//! Current-memory semantics on real stores: moving back, history behind the top-k, listing, and
//! reads under another configuration. SQLite with the mock vector store always; PostgreSQL with
//! Qdrant when `MEMQUIRA_TEST_POSTGRES_URL` and `MEMQUIRA_TEST_QDRANT_URL` are set (with the
//! `postgres` and `qdrant` features). Invented data; a scripted extractor and an oracle classifier.

#[cfg(all(feature = "postgres", feature = "qdrant"))]
#[path = "../../memquira-storage/tests/support/qdrant_cleanup.rs"]
mod qdrant_cleanup;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use memquira_common::MemquiraResult;
use memquira_core::ports::{
    EmbeddingProvider, FactClassificationInput, FactExtractionInput, LlmProvider,
    SummarizationInput,
};
use memquira_core::{
    AddMemoryInput, AddMemoryOutput, CandidateFact, DedupValueGuard, ExportUserDataInput, Fact,
    FactExtractionOutput, FactOperation, FactOperationDecision, FactStore, FactStructure,
    ImportMode, ImportUserDataInput, ListMemoriesInput, MemoryEngine, MemoryMessage, MemoryType,
    MessageRole, RelatedFactMatcher, RetrievalMode, SearchMemoryInput, SearchOptions,
    TenantContext, VectorStore,
};
use memquira_storage::{MockVectorStore, SqliteFactStore};
use serde_json::json;
use uuid::Uuid;

const DIMS: usize = 64;
const LISBON: &str = "Maya lives in Lisbon.";
const BERLIN: &str = "Maya lives in Berlin.";

/// Bag-of-words vectors: cosine = word overlap.
struct Lexical;

fn lexical(text: &str) -> Vec<f32> {
    let mut v = vec![0.0_f32; DIMS];
    for word in text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let h = word.bytes().fold(5381_usize, |h, b| {
            h.wrapping_mul(33).wrapping_add(usize::from(b))
        });
        v[h % DIMS] += 1.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter().map(|x| x / norm).collect()
}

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

/// Extracts the message as one fact; updates the best offered fact when `correct` is set.
#[derive(Default)]
struct Script {
    correct: Mutex<bool>,
}

#[async_trait]
impl LlmProvider for Script {
    async fn extract_facts(
        &self,
        input: FactExtractionInput,
    ) -> MemquiraResult<FactExtractionOutput> {
        let message = &input.messages[0];
        Ok(FactExtractionOutput::from_candidates(vec![
            CandidateFact::new(
                message.content.clone(),
                MemoryType::Profile,
                0.9,
                0.9,
                None,
                json!({}),
            )?
            .with_structure(FactStructure {
                subject: Some("Maya".to_string()),
                source_message_ids: message.message_id.iter().cloned().collect(),
                ..Default::default()
            }),
        ]))
    }
    async fn classify_fact_operation(
        &self,
        input: FactClassificationInput,
    ) -> MemquiraResult<FactOperationDecision> {
        let target = input
            .existing_facts
            .first()
            .filter(|_| *self.correct.lock().unwrap())
            .map(|fact| fact.id);
        Ok(FactOperationDecision {
            operation: if target.is_some() {
                FactOperation::Update
            } else {
                FactOperation::Add
            },
            target_fact_id: target,
            reason: None,
            confidence: 0.9,
        })
    }
    async fn summarize_memory(&self, _: SummarizationInput) -> MemquiraResult<String> {
        Ok(String::new())
    }
}

struct World {
    facts: Arc<dyn FactStore>,
    vectors: Arc<dyn VectorStore>,
    script: Arc<Script>,
    user: TenantContext,
}

impl World {
    fn engine(&self, matcher: RelatedFactMatcher) -> MemoryEngine {
        MemoryEngine::new(
            self.facts.clone(),
            self.vectors.clone(),
            self.script.clone(),
            Arc::new(Lexical),
        )
        .with_min_importance(0.0)
        .with_dedup_value_guard(DedupValueGuard::On)
        .with_related_fact_matcher(matcher)
    }

    async fn say(&self, engine: &MemoryEngine, id: &str, text: &str) -> AddMemoryOutput {
        engine
            .add_memory(AddMemoryInput {
                tenant: self.user.clone(),
                messages: vec![MemoryMessage {
                    role: MessageRole::User,
                    content: text.to_string(),
                    message_id: Some(id.to_string()),
                    ..Default::default()
                }],
                metadata: json!({}),
                session: Default::default(),
            })
            .await
            .unwrap()
    }

    async fn search(
        &self,
        engine: &MemoryEngine,
        mode: RetrievalMode,
        limit: usize,
        include_history: bool,
    ) -> Vec<String> {
        engine
            .search_memory_with_options(
                SearchMemoryInput {
                    tenant: self.user.clone(),
                    query: "Maya lives in".to_string(),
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
            .results
            .into_iter()
            .map(|result| result.content)
            .collect()
    }

    async fn list(&self, engine: &MemoryEngine, limit: usize, include_history: bool) -> Vec<Fact> {
        let mut all = Vec::new();
        let mut cursor = None;
        loop {
            let page = engine
                .list_memories(ListMemoriesInput {
                    tenant: self.user.clone(),
                    memory_type: None,
                    query_text: None,
                    limit,
                    cursor,
                    include_deleted: false,
                    include_history,
                })
                .await
                .unwrap();
            if page.next_cursor.is_some() {
                assert_eq!(page.memories.len(), limit, "a page before the last is full");
            }
            all.extend(page.memories);
            cursor = page.next_cursor;
            if cursor.is_none() {
                return all;
            }
        }
    }
}

const MODES: [RetrievalMode; 4] = [
    RetrievalMode::Hybrid,
    RetrievalMode::Semantic,
    RetrievalMode::Fulltext,
    RetrievalMode::Rrf,
];

async fn scenario(facts: Arc<dyn FactStore>, vectors: Arc<dyn VectorStore>) {
    let user = format!("user_current_{}", Uuid::new_v4().simple());
    let world = World {
        facts,
        vectors,
        script: Arc::new(Script::default()),
        user: TenantContext::new("org_current_backends", user).unwrap(),
    };
    let semantic = world.engine(RelatedFactMatcher::SemanticV23);
    let default = world.engine(RelatedFactMatcher::Legacy);

    // Lisbon, Berlin, Lisbon, Berlin, ... : 41 moves, each stored and each current in turn.
    *world.script.correct.lock().unwrap() = true;
    const MOVES: usize = 41;
    for step in 0..MOVES {
        let text = if step % 2 == 0 { LISBON } else { BERLIN };
        let output = world.say(&semantic, &format!("m{step}"), text).await;
        assert_eq!(output.added, 1, "step {step}: {output:?}");
        assert_eq!(output.invalidated, usize::from(step > 0), "step {step}");
    }

    // A re-sent old message changes nothing.
    let output = world.say(&semantic, "m1", BERLIN).await;
    assert_eq!((output.added, output.noop), (0, 1), "{output:?}");

    // Two requests moving back at the same time store it once; then back to Lisbon.
    let (first, second) = tokio::join!(
        world.say(&semantic, "x1", BERLIN),
        world.say(&semantic, "x2", BERLIN),
    );
    assert_eq!(first.added + second.added, 1, "{first:?} {second:?}");
    assert_eq!(world.list(&semantic, 50, false).await.len(), 1);
    assert_eq!(world.say(&semantic, "x3", LISBON).await.added, 1);
    const STATEMENTS: usize = MOVES + 2;

    // One more current fact, further from the query than all the superseded ones.
    *world.script.correct.lock().unwrap() = false;
    let garden = "Maya keeps bees and tomatoes in a shared garden behind the old library";
    world.say(&semantic, "bees", garden).await;

    for (name, engine) in [("semantic", &semantic), ("default", &default)] {
        for mode in MODES {
            let mut now = world.search(engine, mode, 5, false).await;
            now.sort();
            assert_eq!(now, vec![garden, LISBON], "{name} {mode:?}");
            assert_eq!(world.search(engine, mode, 1, false).await, vec![LISBON]);
            assert_eq!(world.search(engine, mode, 10, true).await.len(), 10);
        }
        for limit in [1, 7, 50] {
            assert_eq!(world.list(engine, limit, false).await.len(), 2, "{name}");
            assert_eq!(
                world.list(engine, limit, true).await.len(),
                STATEMENTS + 1,
                "{name}"
            );
        }
    }

    // The history is one unbroken chain of statements.
    let rows = world.list(&default, 50, true).await;
    let mut moves: Vec<&Fact> = rows.iter().filter(|fact| fact.content != garden).collect();
    moves.sort_by_key(|fact| fact.recorded_at);
    assert_eq!(moves.len(), STATEMENTS);
    for pair in moves.windows(2) {
        assert_eq!(pair[0].superseded_by, Some(pair[1].id));
        assert_ne!(pair[0].content, pair[1].content);
    }

    // Exports keep the whole history, and importing it does not revive any of it.
    let export = default
        .export_user_data(ExportUserDataInput {
            tenant: world.user.clone(),
            include_events: false,
            include_deleted: false,
        })
        .await
        .unwrap();
    assert_eq!(export.facts.len(), STATEMENTS + 1);
    default
        .import_user_data(ImportUserDataInput {
            tenant: world.user.clone(),
            export,
            mode: ImportMode::Replace,
            restore_events: false,
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!(world.list(&default, 50, true).await.len(), STATEMENTS + 1);
    assert_eq!(world.list(&default, 50, false).await.len(), 2);
    assert_eq!(
        world
            .search(&default, RetrievalMode::Semantic, 1, false)
            .await,
        vec![LISBON]
    );
}

#[tokio::test]
async fn current_memories_on_sqlite() {
    let facts = SqliteFactStore::connect("sqlite::memory:").await.unwrap();
    scenario(Arc::new(facts), Arc::new(MockVectorStore::new())).await;
}

#[cfg(all(feature = "postgres", feature = "qdrant"))]
#[tokio::test]
async fn current_memories_on_postgres_and_qdrant() {
    let var = |name: &str| {
        memquira_common::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let (Some(postgres), Some(qdrant)) = (
        var("MEMQUIRA_TEST_POSTGRES_URL"),
        var("MEMQUIRA_TEST_QDRANT_URL"),
    ) else {
        eprintln!("skipping: MEMQUIRA_TEST_POSTGRES_URL / MEMQUIRA_TEST_QDRANT_URL not set");
        return;
    };
    let facts = memquira_storage::PostgresFactStore::connect(&postgres)
        .await
        .unwrap();
    let collections = qdrant_cleanup::TestCollections::new(qdrant.trim());
    let name = collections.name("current_memory");
    let vectors = memquira_storage::QdrantVectorStore::connect(&qdrant, &name, DIMS)
        .await
        .unwrap();
    scenario(Arc::new(facts), Arc::new(vectors)).await;
}
