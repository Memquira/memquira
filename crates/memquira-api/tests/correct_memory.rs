//! Correcting one chosen memory: the engine on real SQL stores (SQLite always; PostgreSQL when
//! `MEMQUIRA_TEST_POSTGRES_URL` is set, with the `postgres` feature) and the HTTP route. Invented
//! data, a scripted extractor, no model calls.

#[allow(unused_imports)]
mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use memquira_common::{MemquiraError, MemquiraResult};
use memquira_core::d76_context::{D76_DEFAULT_TOKEN_BUDGET, D76ContextInput};
use memquira_core::ports::{
    EmbeddingProvider, FactClassificationInput, FactExtractionInput, IngestJournalStore,
    LlmProvider, SummarizationInput, VectorPointState,
};
use memquira_core::{
    AddMemoryInput, CandidateFact, CorrectMemoryInput, CorrectMemoryOutput,
    DEFAULT_INGEST_RECOVERY_STALE_AFTER, DeleteMemoryInput, EpisodeComponents, EpisodeStore,
    ExportUserDataInput, Fact, FactExtractionOutput, FactOperation, FactOperationDecision,
    FactStore, FactStructure, ForgetUserInput, ImportMode, ImportUserDataInput,
    IngestJournalComponents, ListMemoriesInput, ListMemoryEventsInput, MAX_CORRECTION_CHARS,
    MemoryEngine, MemoryMessage, MemorySource, MemoryType, MessageRole, SearchEpisodesInput,
    SearchMemoryInput, StructuredExtractionConfig, TenantContext, VectorRecord, VectorSearchQuery,
    VectorSearchResult, VectorStore,
};
use memquira_storage::{
    MockMemoryEventStore, MockVectorStore, SqliteEpisodeStore, SqliteFactStore,
    SqliteIngestJournalStore,
};
use serde_json::json;
use support::TestApp;
use tokio::sync::Notify;
use uuid::Uuid;

const DUBLIN: &str = "User lives in Dublin.";
const OSLO: &str = "User lives in Oslo.";
const BERGEN: &str = "User lives in Bergen.";

/// Bag-of-words vectors. Counts calls.
#[derive(Default)]
struct Embed {
    calls: AtomicUsize,
    fail: Mutex<bool>,
}

fn lexical(text: &str) -> Vec<f32> {
    let mut v = vec![0.01_f32; 64];
    for word in text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let h = word.bytes().fold(5381_usize, |h, b| {
            h.wrapping_mul(33).wrapping_add(usize::from(b))
        });
        v[h % 64] += 1.0;
    }
    v
}

#[async_trait]
impl EmbeddingProvider for Embed {
    async fn embed_text(&self, text: &str) -> MemquiraResult<Vec<f32>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if *self.fail.lock().unwrap() {
            return Err(MemquiraError::ProviderError("injected".to_string()));
        }
        Ok(lexical(text))
    }
    async fn embed_batch(&self, texts: Vec<String>) -> MemquiraResult<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|text| lexical(text)).collect())
    }
    fn dimensions(&self) -> usize {
        64
    }
}

/// Extracts the facts a message lists after `=>`, separated by `|`; everything else is new.
#[derive(Default)]
struct Script {
    calls: AtomicUsize,
    facts: Mutex<Vec<String>>,
}

#[async_trait]
impl LlmProvider for Script {
    async fn extract_facts(
        &self,
        input: FactExtractionInput,
    ) -> MemquiraResult<FactExtractionOutput> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let ids: Vec<String> = input
            .messages
            .iter()
            .filter_map(|message| message.message_id.clone())
            .collect();
        let facts = std::mem::take(&mut *self.facts.lock().unwrap());
        facts
            .into_iter()
            .map(|text| {
                Ok(
                    CandidateFact::new(text, MemoryType::Profile, 0.9, 0.9, None, json!({}))?
                        .with_structure(FactStructure {
                            source_message_ids: ids.clone(),
                            ..Default::default()
                        }),
                )
            })
            .collect::<MemquiraResult<Vec<_>>>()
            .map(FactExtractionOutput::from_candidates)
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

/// The mock vector store whose next write of a text can fail or hang.
#[derive(Default)]
struct Vectors {
    inner: MockVectorStore,
    fail_on: Mutex<Option<String>>,
    hang_on: Mutex<Option<String>>,
    hanging: Notify,
}

#[async_trait]
impl VectorStore for Vectors {
    async fn upsert_vector(
        &self,
        tenant: &TenantContext,
        record: VectorRecord,
    ) -> MemquiraResult<()> {
        let is = |slot: &Mutex<Option<String>>| {
            slot.lock()
                .unwrap()
                .take_if(|text| *text == record.content)
                .is_some()
        };
        if is(&self.fail_on) {
            return Err(MemquiraError::StorageError("injected".to_string()));
        }
        if is(&self.hang_on) {
            self.hanging.notify_one();
            std::future::pending::<()>().await;
        }
        self.inner.upsert_vector(tenant, record).await
    }
    async fn search_vectors(
        &self,
        query: VectorSearchQuery,
    ) -> MemquiraResult<Vec<VectorSearchResult>> {
        self.inner.search_vectors(query).await
    }
    async fn delete_by_fact_id(&self, tenant: &TenantContext, fact_id: Uuid) -> MemquiraResult<()> {
        self.inner.delete_by_fact_id(tenant, fact_id).await
    }
    async fn delete_by_user(&self, tenant: &TenantContext) -> MemquiraResult<()> {
        self.inner.delete_by_user(tenant).await
    }
    async fn fact_vector_points(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
    ) -> MemquiraResult<Option<Vec<VectorPointState>>> {
        self.inner.fact_vector_points(tenant, fact_id).await
    }
}

/// The SQL stores of one backend.
#[derive(Clone)]
struct Sql {
    facts: Arc<dyn FactStore>,
    episodes: Arc<dyn EpisodeStore>,
    journal: Arc<dyn IngestJournalStore>,
    /// Holds the SQLite file until the test ends.
    _dir: Option<Arc<tempfile::TempDir>>,
}

async fn sqlite() -> Sql {
    // A file, not memory: every pool connection must see the same database.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("correct.db");
    let facts = SqliteFactStore::connect(&format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .unwrap();
    Sql {
        episodes: Arc::new(SqliteEpisodeStore::new(facts.pool())),
        journal: Arc::new(SqliteIngestJournalStore::new(facts.pool())),
        facts: Arc::new(facts),
        _dir: Some(Arc::new(dir)),
    }
}

/// `None` (skipped) without the feature or the URL.
async fn postgres() -> Option<Sql> {
    #[cfg(feature = "postgres")]
    if let Ok(url) = memquira_common::env::var("MEMQUIRA_TEST_POSTGRES_URL") {
        let facts = memquira_storage::PostgresFactStore::connect(&url)
            .await
            .unwrap();
        return Some(Sql {
            episodes: Arc::new(memquira_storage::PostgresEpisodeStore::new(facts.pool())),
            journal: Arc::new(memquira_storage::PostgresIngestJournalStore::new(
                facts.pool(),
            )),
            facts: Arc::new(facts),
            _dir: None,
        });
    }
    eprintln!("skipping PostgreSQL: MEMQUIRA_TEST_POSTGRES_URL not set");
    None
}

struct World {
    sql: Sql,
    vectors: Arc<Vectors>,
    embed: Arc<Embed>,
    script: Arc<Script>,
    engine: MemoryEngine,
    user: TenantContext,
}

impl World {
    fn new(sql: Sql) -> Self {
        Self::with(sql, Some(DEFAULT_INGEST_RECOVERY_STALE_AFTER))
    }

    /// `stale_after`: when the journal calls a request abandoned; `None` runs without a journal.
    fn with(sql: Sql, stale_after: Option<Duration>) -> Self {
        let vectors = Arc::new(Vectors::default());
        let embed = Arc::new(Embed::default());
        let script = Arc::new(Script::default());
        let engine = MemoryEngine::new(
            sql.facts.clone(),
            vectors.clone(),
            script.clone(),
            embed.clone(),
        )
        .with_min_importance(0.0)
        .with_event_store(Arc::new(MockMemoryEventStore::new()))
        .with_search_max_limit(100)
        .unwrap()
        .with_structured_extraction(Some(StructuredExtractionConfig::default()))
        .with_episodes(Some(EpisodeComponents {
            store: sql.episodes.clone(),
            vectors: Arc::new(MockVectorStore::new()),
        }))
        .with_ingest_journal(stale_after.map(|stale_after| IngestJournalComponents {
            stale_after,
            ..IngestJournalComponents::new(sql.journal.clone())
        }));
        Self {
            sql,
            vectors,
            embed,
            script,
            engine,
            user: TenantContext::new(
                format!("org-{}", Uuid::new_v4()),
                format!("user-{}", Uuid::new_v4()),
            )
            .unwrap(),
        }
    }

    /// Stores `message` (client id `id`), from which `facts` are extracted.
    async fn say(&self, id: &str, message: &str, facts: &[&str]) -> Vec<Fact> {
        *self.script.facts.lock().unwrap() = facts.iter().map(|f| f.to_string()).collect();
        self.engine
            .add_memory(AddMemoryInput {
                tenant: self.user.clone(),
                messages: vec![MemoryMessage {
                    role: MessageRole::User,
                    content: message.to_string(),
                    name: None,
                    timestamp: None,
                    message_id: Some(id.to_string()),
                }],
                metadata: json!({}),
                session: Default::default(),
            })
            .await
            .unwrap()
            .memories
    }

    async fn correct(&self, id: Uuid, content: &str) -> MemquiraResult<CorrectMemoryOutput> {
        self.correct_as(&self.user, id, content).await
    }

    async fn correct_as(
        &self,
        tenant: &TenantContext,
        memory_id: Uuid,
        content: &str,
    ) -> MemquiraResult<CorrectMemoryOutput> {
        self.engine
            .correct_memory(CorrectMemoryInput {
                tenant: tenant.clone(),
                memory_id,
                content: content.to_string(),
            })
            .await
    }

    async fn list(&self, include_history: bool) -> Vec<String> {
        let mut texts: Vec<String> = self
            .engine
            .list_memories(ListMemoriesInput {
                tenant: self.user.clone(),
                memory_type: None,
                query_text: None,
                limit: 50,
                cursor: None,
                include_deleted: false,
                include_history,
            })
            .await
            .unwrap()
            .memories
            .into_iter()
            .map(|fact| fact.content)
            .collect();
        texts.sort();
        texts
    }

    async fn search(&self, query: &str) -> Vec<String> {
        self.engine
            .search_memory(SearchMemoryInput {
                tenant: self.user.clone(),
                query: query.to_string(),
                limit: 10,
                memory_types: None,
                metadata_filter: None,
            })
            .await
            .unwrap()
            .results
            .into_iter()
            .map(|result| result.content)
            .collect()
    }

    async fn context(&self, query: &str) -> String {
        self.engine
            .d76_context(D76ContextInput {
                tenant: self.user.clone(),
                query: query.to_string(),
                token_budget: D76_DEFAULT_TOKEN_BUDGET,
            })
            .await
            .unwrap()
            .context
            .text
    }

    async fn delete(&self, memory_id: Uuid) {
        self.engine
            .delete_memory(DeleteMemoryInput {
                tenant: self.user.clone(),
                memory_id,
            })
            .await
            .unwrap();
    }

    async fn stored(&self, id: Uuid) -> Fact {
        self.sql
            .facts
            .get_fact(&self.user, id)
            .await
            .unwrap()
            .unwrap()
    }

    async fn assert_untouched(&self, id: Uuid) {
        let fact = self.stored(id).await;
        assert!(fact.is_active() && fact.superseded_by.is_none(), "{fact:?}");
        assert_eq!(self.list(true).await, [DUBLIN]);
        assert!(self.search("Dublin").await.contains(&DUBLIN.to_string()));
        let operations = self.sql.journal.count_operations().await.unwrap();
        // PostgreSQL is shared with the tests running beside this one.
        assert!(operations == 0 || cfg!(feature = "postgres"));
    }
}

fn conflict_with(result: MemquiraResult<CorrectMemoryOutput>) -> Option<Uuid> {
    let error = result.unwrap_err();
    assert!(error.is_memory_already_replaced(), "{error}");
    error.current_memory_id().map(|id| id.parse().unwrap())
}

/// Runs a scenario on SQLite and, when configured, PostgreSQL.
macro_rules! on_each_store {
    ($($name:ident),+ $(,)?) => {
        mod on_sqlite {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() { super::$name(super::sqlite().await).await; })+
        }
        mod on_postgres {
            $(#[tokio::test(flavor = "multi_thread")]
            async fn $name() {
                if let Some(sql) = super::postgres().await { super::$name(sql).await; }
            })+
        }
    };
}

on_each_store!(
    the_new_text_is_current_everywhere_and_the_old_one_is_history,
    a_retry_returns_the_same_memory,
    a_replaced_memory_names_its_current_version,
    of_simultaneous_corrections_exactly_one_succeeds,
    text_that_is_already_a_memory_is_linked_not_copied,
    a_failure_leaves_the_old_memory_current,
    a_crash_leaves_the_old_memory_current,
    a_cancelled_request_leaves_the_old_memory_current,
    without_the_journal_a_retry_completes_a_failed_attempt,
    other_users_and_deleted_memories_are_not_found,
    a_message_keeps_its_other_content_with_a_note,
    a_message_with_only_the_old_statement_is_left_out,
    notes_follow_later_corrections_and_deletions,
    odd_text,
    export_import_and_erase,
    a_stale_write_does_not_undo_a_correction,
    cross_replacements_never_lose_both,
);

async fn the_new_text_is_current_everywhere_and_the_old_one_is_history(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    let (llm, embeds) = (
        w.script.calls.load(Ordering::SeqCst),
        w.embed.calls.load(Ordering::SeqCst),
    );

    let done = w.correct(old.id, "  User lives in Oslo.\n").await.unwrap();

    assert_eq!(w.script.calls.load(Ordering::SeqCst), llm, "no model call");
    assert_eq!(w.embed.calls.load(Ordering::SeqCst), embeds + 1);
    assert_eq!(done.replaced_memory_id, old.id);
    assert_eq!(done.memory.content, OSLO);
    assert_eq!(done.memory.source, MemorySource::Manual);
    assert_eq!(done.memory.memory_type, old.memory_type);
    assert!(done.memory.structure.source_message_ids.is_empty());
    let history = w.stored(old.id).await;
    assert_eq!(history.superseded_by, Some(done.memory.id));
    assert!(history.superseded_at.is_some() && history.invalid_at.is_none());
    assert_eq!(history.content, DUBLIN);

    assert_eq!(w.list(false).await, [OSLO]);
    assert_eq!(w.list(true).await, [DUBLIN, OSLO]);
    assert_eq!(w.search("where does the user live").await, [OSLO]);
    let context = w.context("where does the user live").await;
    assert!(
        context.contains("Oslo") && !context.contains("Dublin"),
        "{context}"
    );
    // The add, then the correction's add and invalidate.
    let events = w
        .engine
        .list_memory_events(ListMemoryEventsInput {
            tenant: w.user.clone(),
            fact_id: None,
            operation: None,
            created_after: None,
            created_before: None,
            query_text: None,
            limit: 10,
            cursor: None,
        })
        .await
        .unwrap()
        .events;
    assert_eq!(events.len(), 3);
}

/// Every text at once, each on a task of its own.
async fn join_all(
    w: &World,
    memory_id: Uuid,
    texts: &[String],
) -> Vec<MemquiraResult<CorrectMemoryOutput>> {
    let requests: Vec<_> = texts
        .iter()
        .map(|text| {
            let (engine, tenant, content) = (w.engine.clone(), w.user.clone(), text.clone());
            tokio::spawn(async move {
                engine
                    .correct_memory(CorrectMemoryInput {
                        tenant,
                        memory_id,
                        content,
                    })
                    .await
            })
        })
        .collect();
    let mut results = Vec::new();
    for request in requests {
        results.push(request.await.unwrap());
    }
    results
}

async fn a_retry_returns_the_same_memory(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    let first = w.correct(old.id, OSLO).await.unwrap();
    let embeds = w.embed.calls.load(Ordering::SeqCst);
    let second = w.correct(old.id, OSLO).await.unwrap();
    assert_eq!(second.memory.id, first.memory.id);
    assert_eq!(
        w.embed.calls.load(Ordering::SeqCst),
        embeds,
        "costs nothing"
    );
    assert_eq!(w.list(true).await.len(), 2);
}

async fn a_replaced_memory_names_its_current_version(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    let oslo = w.correct(old.id, OSLO).await.unwrap().memory;
    assert_eq!(
        conflict_with(w.correct(old.id, BERGEN).await),
        Some(oslo.id)
    );
    let bergen = w.correct(oslo.id, BERGEN).await.unwrap().memory;
    // Also for the text it once had: it is not current any more.
    assert_eq!(
        conflict_with(w.correct(old.id, OSLO).await),
        Some(bergen.id)
    );
    w.delete(bergen.id).await;
    assert_eq!(conflict_with(w.correct(old.id, OSLO).await), None);
}

async fn of_simultaneous_corrections_exactly_one_succeeds(sql: Sql) {
    for round in 0..5 {
        let w = World::new(sql.clone());
        let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
        let texts: Vec<String> = (0..6).map(|n| format!("User lives in City{n}.")).collect();
        let results = join_all(&w, old.id, &texts).await;
        let winners: Vec<_> = results.iter().flatten().collect();
        assert_eq!(winners.len(), 1, "round {round}: {results:?}");
        for error in results.iter().filter_map(|result| result.as_ref().err()) {
            assert!(matches!(error, MemquiraError::Conflict(_)), "{error}");
        }
        assert_eq!(w.list(false).await, [winners[0].memory.content.clone()]);
        assert_eq!(w.list(true).await.len(), 2);

        // The same correction twice at once: both succeed, one memory.
        let id = winners[0].memory.id;
        let (a, b) = tokio::join!(w.correct(id, BERGEN), w.correct(id, BERGEN));
        assert_eq!(a.unwrap().memory.id, b.unwrap().memory.id);
        assert_eq!(w.list(false).await, [BERGEN]);
    }
}

async fn text_that_is_already_a_memory_is_linked_not_copied(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    let new = w.say("m2", "I moved to Oslo.", &[OSLO]).await.remove(0);
    let done = w.correct(old.id, "user lives in oslo").await.unwrap();
    assert_eq!(done.memory.id, new.id);
    assert_eq!(w.stored(old.id).await.superseded_by, Some(new.id));
    assert_eq!(w.list(true).await, [DUBLIN, OSLO]);
    assert_eq!(w.correct(old.id, OSLO).await.unwrap().memory.id, new.id);

    // A change of case only is a correction, not a duplicate of the memory itself.
    let cased = w.correct(new.id, "User lives in OSLO.").await.unwrap();
    assert_ne!(cased.memory.id, new.id);
    assert_eq!(w.list(false).await, ["User lives in OSLO."]);
    // Saying it again later is recognised as the same memory.
    assert!(w.say("m3", "I live in Oslo.", &[OSLO]).await.is_empty());
    assert_eq!(w.list(false).await.len(), 1);
}

async fn a_failure_leaves_the_old_memory_current(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    *w.embed.fail.lock().unwrap() = true;
    assert!(w.correct(old.id, OSLO).await.is_err());
    *w.embed.fail.lock().unwrap() = false;
    w.assert_untouched(old.id).await;

    *w.vectors.fail_on.lock().unwrap() = Some(OSLO.to_string());
    assert!(w.correct(old.id, OSLO).await.is_err());
    w.assert_untouched(old.id).await;

    w.correct(old.id, OSLO).await.unwrap();
    assert_eq!(w.list(false).await, [OSLO]);
}

async fn a_crash_leaves_the_old_memory_current(sql: Sql) {
    let w = Arc::new(World::with(sql, Some(Duration::from_millis(10))));
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    // The process stops between the database transaction and the vector write: what it left
    // behind is written here directly, since a dropped request would clean up after itself.
    let mut new = old.clone();
    new.id = Uuid::new_v4();
    new.content = OSLO.to_string();
    let operation = Uuid::new_v4();
    let step = memquira_core::ports::IngestJournalStep::Supersede {
        before: old.clone(),
        replacement_fact_id: Some(new.id),
    };
    w.sql
        .journal
        .begin(&w.user, operation, &step)
        .await
        .unwrap();
    let outcome = w
        .sql
        .facts
        .replace_fact(
            &w.user,
            old.id,
            chrono::Utc::now(),
            memquira_core::ports::FactReplacement::New {
                fact: Box::new(new),
                dedup_key: "k".to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome, memquira_core::ports::ReplaceFactOutcome::Applied);
    tokio::time::sleep(Duration::from_millis(20)).await;

    // A later correction resolves the abandoned one and then succeeds.
    let bergen = w.correct(old.id, BERGEN).await.unwrap();
    assert_eq!(w.stored(old.id).await.superseded_by, Some(bergen.memory.id));
    assert_eq!(w.list(true).await, [BERGEN, DUBLIN]);
}

async fn a_cancelled_request_leaves_the_old_memory_current(sql: Sql) {
    let w = Arc::new(World::new(sql));
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    *w.vectors.hang_on.lock().unwrap() = Some(OSLO.to_string());
    let request = tokio::spawn({
        let w = w.clone();
        async move { w.correct(old.id, OSLO).await }
    });
    w.vectors.hanging.notified().await;
    request.abort();
    for _ in 0..100 {
        if w.stored(old.id).await.is_active() && w.list(true).await == [DUBLIN] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    w.assert_untouched(old.id).await;
}

async fn without_the_journal_a_retry_completes_a_failed_attempt(sql: Sql) {
    let w = World::with(sql, None);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    *w.vectors.fail_on.lock().unwrap() = Some(OSLO.to_string());
    assert!(w.correct(old.id, OSLO).await.is_err());
    w.correct(old.id, OSLO).await.unwrap();
    assert_eq!(w.list(false).await, [OSLO]);
    assert_eq!(w.search("Oslo").await, [OSLO]);
}

async fn other_users_and_deleted_memories_are_not_found(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    let other_user = TenantContext::new(w.user.org_id.clone(), "someone-else").unwrap();
    let other_org = TenantContext::new("another-org", w.user.user_id.clone()).unwrap();
    for tenant in [&other_user, &other_org] {
        let error = w.correct_as(tenant, old.id, OSLO).await.unwrap_err();
        assert!(matches!(error, MemquiraError::NotFound(_)), "{error}");
    }
    let unknown = w.correct(Uuid::new_v4(), OSLO).await.unwrap_err();
    assert!(matches!(unknown, MemquiraError::NotFound(_)));
    w.assert_untouched(old.id).await;
    w.delete(old.id).await;
    let deleted = w.correct(old.id, OSLO).await.unwrap_err();
    assert!(matches!(deleted, MemquiraError::NotFound(_)));
    assert!(w.list(true).await.is_empty());
}

async fn a_message_keeps_its_other_content_with_a_note(sql: Sql) {
    let w = World::new(sql);
    let message = "I live in Dublin. My dentist is Dr Byrne, open on Fridays.";
    let old = w.say("m1", message, &[DUBLIN]).await.remove(0);
    let before = w.context("dentist").await;
    assert!(before.contains(message) && !before.contains("Outdated"));

    let new = w.correct(old.id, OSLO).await.unwrap().memory;
    let context = w.context("dentist").await;
    let line =
        format!("{message} [Outdated: User lives in Dublin. Corrected to: User lives in Oslo]");
    assert!(context.contains(&line), "{context}");
    let found = w
        .engine
        .search_episodes(SearchEpisodesInput {
            tenant: w.user.clone(),
            query: "dentist".to_string(),
            limit: 10,
        })
        .await
        .unwrap()
        .results;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].episode.content, message);
    let note = &found[0].corrections[0];
    assert_eq!(
        (note.memory_id, note.current_memory_id),
        (old.id, Some(new.id))
    );

    // Deleting the outdated version withholds the message, as deleting always did.
    w.delete(old.id).await;
    assert!(!w.context("dentist").await.contains("Byrne"));
}

async fn a_message_with_only_the_old_statement_is_left_out(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    // One sentence, but another memory from it is still current.
    let both = "I live in Dublin with Eva.";
    let split = w
        .say(
            "m2",
            both,
            &["User lives in Dublin city.", "User lives with Eva."],
        )
        .await;
    w.correct(old.id, OSLO).await.unwrap();
    w.correct(split[0].id, "User lives in Oslo city.")
        .await
        .unwrap();
    let context = w.context("live Dublin").await;
    assert!(!context.contains("I live in Dublin.\n"), "{context}");
    assert!(
        context.contains(&format!("{both} [Outdated: ")),
        "{context}"
    );
}

async fn notes_follow_later_corrections_and_deletions(sql: Sql) {
    let w = World::new(sql);
    let message = "I live in Dublin. Call me Sam. I like tea.";
    let old = w.say("m1", message, &[DUBLIN]).await.remove(0);
    let oslo = w.correct(old.id, OSLO).await.unwrap().memory;
    let bergen = w.correct(oslo.id, BERGEN).await.unwrap().memory;
    let context = w.context("tea").await;
    assert!(
        context.contains("Corrected to: User lives in Bergen]"),
        "{context}"
    );
    assert!(!context.contains("Oslo"), "{context}");
    // Back to the original statement: the message is right again.
    let back = w.correct(bergen.id, DUBLIN).await.unwrap().memory;
    assert_ne!(back.id, old.id);
    let context = w.context("tea").await;
    assert!(
        context.contains(message) && !context.contains("Outdated"),
        "{context}"
    );
    // Deleting that statement deletes it from its first message too, as deleting always did.
    w.delete(back.id).await;
    assert!(!w.context("tea").await.contains("Dublin"));

    // Deleting another current version leaves the old statement marked, with no replacement.
    let old = w
        .say(
            "m2",
            "I work at Acme. My desk is on floor two.",
            &["User works at Acme."],
        )
        .await
        .remove(0);
    let new = w.correct(old.id, "User works at Globex.").await.unwrap();
    w.delete(new.memory.id).await;
    let context = w.context("desk").await;
    assert!(
        context.contains("[Outdated: User works at Acme]"),
        "{context}"
    );
}

async fn odd_text(sql: Sql) {
    let w = World::new(sql);
    let old = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    let long = "x".repeat(MAX_CORRECTION_CHARS + 1);
    for bad in ["", " \n\t ", "a\0b", long.as_str(), DUBLIN] {
        let error = w.correct(old.id, bad).await.unwrap_err();
        assert!(
            matches!(error, MemquiraError::ValidationError(_)),
            "{error}"
        );
    }
    w.assert_untouched(old.id).await;
    let mut id = old.id;
    for text in [
        "é".repeat(MAX_CORRECTION_CHARS),
        "'; DROP TABLE facts; --".to_string(),
        "ব্যবহারকারী ঢাকায় থাকেন 🏠".to_string(),
        "line one\nline two".to_string(),
        "{\"a\": \"%_\\\\\"}".to_string(),
    ] {
        let done = w.correct(id, &text).await.unwrap();
        assert_eq!(w.stored(done.memory.id).await.content, text);
        id = done.memory.id;
    }
    // Stored text is redacted like any other when redaction is on.
    let redacting = w.engine.clone().with_pii_redaction(true);
    let done = redacting
        .correct_memory(CorrectMemoryInput {
            tenant: w.user.clone(),
            memory_id: id,
            content: "Mail sam@example.com".to_string(),
        })
        .await
        .unwrap();
    assert!(!done.memory.content.contains("sam@example.com"));
}

async fn export_import_and_erase(sql: Sql) {
    let w = World::new(sql);
    let message = "I live in Dublin. My dentist is Dr Byrne.";
    let old = w.say("m1", message, &[DUBLIN]).await.remove(0);
    w.correct(old.id, OSLO).await.unwrap();
    let export = w
        .engine
        .export_user_data(ExportUserDataInput {
            tenant: w.user.clone(),
            include_events: false,
            include_deleted: false,
        })
        .await
        .unwrap();
    w.engine
        .forget_user(ForgetUserInput {
            tenant: w.user.clone(),
        })
        .await
        .unwrap();
    assert!(w.list(true).await.is_empty());
    assert!(w.context("dentist").await.is_empty());
    w.engine
        .import_user_data(ImportUserDataInput {
            tenant: w.user.clone(),
            export,
            mode: ImportMode::Append,
            restore_events: false,
            dry_run: false,
        })
        .await
        .unwrap();
    assert_eq!(w.list(false).await, [OSLO]);
    assert_eq!(w.list(true).await, [DUBLIN, OSLO]);
    assert!(
        w.context("dentist")
            .await
            .contains("Corrected to: User lives in Oslo]")
    );
}

async fn a_stale_write_does_not_undo_a_correction(sql: Sql) {
    let w = World::new(sql);
    let read_before = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
    w.correct(read_before.id, OSLO).await.unwrap();
    let error = w
        .sql
        .facts
        .update_current_fact(&w.user, read_before.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, MemquiraError::Conflict(_)), "{error}");
    assert!(!w.stored(read_before.id).await.is_active());
}

async fn cross_replacements_never_lose_both(sql: Sql) {
    for _ in 0..10 {
        let w = World::new(sql.clone());
        let a = w.say("m1", "I live in Dublin.", &[DUBLIN]).await.remove(0);
        let b = w.say("m2", "I live in Oslo.", &[OSLO]).await.remove(0);
        let results = tokio::join!(w.correct(a.id, OSLO), w.correct(b.id, DUBLIN));
        assert!(results.0.is_ok() || results.1.is_ok(), "{results:?}");
        assert_eq!(w.list(false).await.len(), 1, "{results:?}");
    }
}

// ------------------------------------------------------------------ HTTP

async fn stored_memory(app: &TestApp, user: &str) -> String {
    let added = app
        .authed_post_json_raw(
            "/api/v1/memories",
            &support::fixtures::add_memory_json(user, "I prefer tea"),
        )
        .await;
    support::assertions::assert_status(added.status, StatusCode::OK);
    added.body["memories"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn the_route_corrects_and_reports_conflicts() {
    let app = TestApp::with_sqlite_memory().await;
    let id = stored_memory(&app, "alice").await;
    let path = format!("/api/v1/users/alice/memories/{id}/correct");
    let done = app
        .authed_post_json(&path, &json!({ "content": "User prefers coffee." }))
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.raw);
    let body = &done.body;
    assert_eq!(body["status"], "success");
    assert_eq!(body["memory"]["content"], "User prefers coffee.");
    assert_eq!(body["replaced_memory_id"], id.as_str());

    let again = app
        .authed_post_json(&path, &json!({ "content": "User prefers water." }))
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    let error = &again.body["error"];
    assert_eq!(error["code"], "MEMORY_ALREADY_REPLACED");
    assert_eq!(error["details"]["current_memory_id"], body["memory"]["id"]);

    for (path, body, status) in [
        (
            path.clone(),
            json!({ "content": " " }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/v1/users/alice/memories/nope/correct".to_string(),
            json!({ "content": "x" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("/api/v1/users/bob/memories/{id}/correct"),
            json!({ "content": "x" }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        assert_eq!(
            app.authed_post_json(&path, &body).await.status,
            status,
            "{path} {body}"
        );
    }
    let anonymous = TestApp::with_auth();
    assert_eq!(
        anonymous
            .post_json(&path, &json!({ "content": "x" }))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}
