//! Raw model answers to "how does this new memory relate to the stored ones", through the real HTTP
//! provider, on real stores with the default settings. Whatever the answer: what was just said is
//! stored and found again, and an old memory changes only on a usable Delete of an offered one.
//! The wording of the usable answers is Gemini's, recorded on 2026-12-28; the memories are invented.
//! SQLite always; PostgreSQL with Qdrant when `MEMQUIRA_TEST_POSTGRES_URL` and
//! `MEMQUIRA_TEST_QDRANT_URL` are set.

#[cfg(all(feature = "postgres", feature = "qdrant"))]
#[path = "../../memquira-storage/tests/support/qdrant_cleanup.rs"]
mod qdrant_cleanup;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use memquira_common::MemquiraResult;
use memquira_core::ports::EmbeddingProvider;
use memquira_core::{
    AddMemoryInput, AddMemoryOutput, FactStore, ListMemoriesInput, MemoryEngine, MemoryMessage,
    MessageRole, SearchMemoryInput, TenantContext, VectorStore,
};
use memquira_providers::{OpenAiClient, OpenAiLlmProvider, OpenAiLlmTransport};
use memquira_storage::{MockVectorStore, SqliteFactStore};
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

const DIMS: usize = 64;
const OLD: &str = "On cold days Maya drinks green tea at work.";
const PART: &str = "Maya drinks green tea";

/// Bag-of-words vectors: cosine = word overlap.
struct Lexical;

fn lexical(text: &str) -> Vec<f32> {
    let mut v = vec![0.0_f32; DIMS];
    for word in text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let hash = word.bytes().fold(1_469_598_103_934_665_603_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(1_099_511_628_211)
        });
        v[(hash % DIMS as u64) as usize] += 1.0;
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

/// `{ID}` in the answer becomes the first offered memory. `None`: the server fails.
#[derive(Clone, Default)]
struct Model(Arc<Mutex<(String, Option<String>)>>);

impl Respond for Model {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let payload = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
            .find(|v| v.get("candidate_fact").is_some());
        let (says, answer) = self.0.lock().unwrap().clone();
        let content = match (payload, answer) {
            (None, _) => json!({ "facts": [{ "content": says, "memory_type": "Profile",
                "confidence": 0.9, "importance": 0.9, "valid_at": null, "metadata": {} }] })
            .to_string(),
            (Some(_), None) => return ResponseTemplate::new(500),
            (Some(p), Some(answer)) => answer.replace(
                "{ID}",
                p["existing_facts"][0]["id"].as_str().unwrap_or("none"),
            ),
        };
        ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "role": "assistant", "content": content }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 20, "completion_tokens": 10, "total_tokens": 30 }
        }))
    }
}

fn answer(operation: &str, target: &str) -> Option<String> {
    Some(format!(
        "{{\n  \"operation\": \"{operation}\",\n  \"target_fact_id\": {target},\n  \"reason\": \"The candidate fact provides a corrective update.\",\n  \"confidence\": 0.95\n}}"
    ))
}

struct World {
    engine: MemoryEngine,
    model: Model,
    user: TenantContext,
}

impl World {
    async fn say(&self, text: &str, answer: Option<String>) -> MemquiraResult<AddMemoryOutput> {
        *self.model.0.lock().unwrap() = (text.to_string(), answer);
        self.engine
            .add_memory(AddMemoryInput {
                tenant: self.user.clone(),
                messages: vec![MemoryMessage {
                    role: MessageRole::User,
                    content: format!("{text} {}", Uuid::new_v4()),
                    ..Default::default()
                }],
                metadata: json!({}),
                session: Default::default(),
            })
            .await
    }

    async fn stored(&self) -> Vec<String> {
        let page = self
            .engine
            .list_memories(ListMemoriesInput {
                tenant: self.user.clone(),
                memory_type: None,
                query_text: None,
                limit: 50,
                cursor: None,
                include_deleted: false,
                include_history: false,
            })
            .await
            .unwrap();
        let mut texts: Vec<String> = page.memories.into_iter().map(|f| f.content).collect();
        texts.sort();
        texts
    }

    /// What the vector store returns, not only what the database holds.
    async fn found(&self, query: &str) -> Vec<String> {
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
            .map(|r| r.content)
            .collect()
    }
}

async fn scenario(facts: Arc<dyn FactStore>, vectors: Arc<dyn VectorStore>) {
    let server = MockServer::start().await;
    let model = Model::default();
    Mock::given(method("POST"))
        .respond_with(model.clone())
        .mount(&server)
        .await;
    let world = || {
        let client = OpenAiClient::new("invented", format!("{}/v1", server.uri())).unwrap();
        World {
            engine: MemoryEngine::new(
                facts.clone(),
                vectors.clone(),
                Arc::new(
                    OpenAiLlmProvider::new(client, "scripted")
                        .with_transport(OpenAiLlmTransport::ChatCompletions),
                ),
                Arc::new(Lexical),
            ),
            model: model.clone(),
            user: TenantContext::new("org_answers", format!("u{}", Uuid::new_v4().simple()))
                .unwrap(),
        }
    };
    let add = || answer("Add", "null");
    let id = "\"{ID}\"";

    // Nothing lost, nothing changed: the wordings that used to lose the new memory, and an Update
    // or "Replace" that could only cut the old one down.
    for reply in [
        answer("Replace", id),
        answer("replace", id),
        answer("Update", id),
        answer("Update", "null"),
        answer("Update", &format!("\"{}\"", Uuid::new_v4())),
        answer("Delete", &format!("\"{}\"", Uuid::new_v4())),
        // Nobody asked to forget anything, and the old memory says something else.
        answer("Delete", id),
        answer("NoOp", id),
        answer("NoOp", "null"),
        answer("Replace", "\"the tea memory\""),
        answer("Supersede", id),
        answer("Archive", id),
        answer("", id),
        Some("I would replace the old memory.".into()),
        Some("{\"operation\": \"Update\", \"target_fact_id\": \"{ID}".into()),
        Some("{}".into()),
    ] {
        let w = world();
        w.say(OLD, add()).await.unwrap();
        let out = w.say(PART, reply.clone()).await.unwrap();
        assert_eq!(
            (out.added, out.updated, out.deleted),
            (1, 0, 0),
            "{reply:?}"
        );
        assert_eq!(w.stored().await, [PART, OLD], "{reply:?}");
        let found = w.found(PART).await;
        assert!(found.iter().any(|t| t == PART) && found.iter().any(|t| t == OLD));
    }

    // The same for a correction the default lookup finds no old memory for.
    for reply in [
        answer("Replace", "null"),
        answer("Archive", "null"),
        Some("?".into()),
    ] {
        let w = world();
        w.say("Maya lives in Lisbon.", add()).await.unwrap();
        let new = "The user's sister has not lived in Portugal since spring.";
        w.say(new, reply.clone()).await.unwrap();
        assert_eq!(
            w.stored().await,
            ["Maya lives in Lisbon.", new],
            "{reply:?}"
        );
        assert!(w.found(new).await.iter().any(|t| t == new));
    }

    // A Delete the user asked for. (The default lookup offers memories that contain the new text.)
    let w = world();
    let reminder = "Forget the blue tram ticket is what the note on the fridge says.";
    let request = "Forget the blue tram ticket";
    w.say(reminder, add()).await.unwrap();
    w.say(request, answer("DELETE", id)).await.unwrap();
    assert!(w.stored().await.is_empty() && w.found(request).await.is_empty());

    // A failing provider is an error, not an answer.
    let w = world();
    w.say(OLD, add()).await.unwrap();
    assert!(w.say(PART, None).await.is_err());
    assert_eq!(w.stored().await, [OLD]);
}

#[tokio::test]
async fn model_answers_on_sqlite() {
    let facts = SqliteFactStore::connect("sqlite::memory:").await.unwrap();
    scenario(Arc::new(facts), Arc::new(MockVectorStore::new())).await;
}

#[cfg(all(feature = "postgres", feature = "qdrant"))]
#[tokio::test]
async fn model_answers_on_postgres_and_qdrant() {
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
    let vectors = memquira_storage::QdrantVectorStore::connect(
        &qdrant,
        &collections.name("model_answers"),
        DIMS,
    )
    .await
    .unwrap();
    scenario(Arc::new(facts), Arc::new(vectors)).await;
}
