//! `GET /api/v1/users/{user}/memories`: current memories by default, history on request, complete
//! pages in both cases, and the state of every memory that is not current. Invented data, mock
//! providers.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, TimeZone, Utc};
use http_body_util::BodyExt;
use memquira_api::{AppState, create_app};
use memquira_config::Settings;
use memquira_core::ports::FactStore;
use memquira_core::{Fact, MemoryEngine, MemorySource, MemoryType, TenantContext};
use memquira_providers::{MockEmbeddingProvider, MockLlmProvider};
use memquira_storage::{MockFactStore, MockVectorStore};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

use common::authorization_header;

const ORG: &str = "org_list_lifecycle";
const USER: &str = "user_list_lifecycle";

struct World {
    app: axum::Router,
    facts: Arc<MockFactStore>,
}

fn world() -> World {
    let facts = Arc::new(MockFactStore::new());
    let engine = MemoryEngine::new(
        facts.clone(),
        Arc::new(MockVectorStore::new()),
        Arc::new(MockLlmProvider::new()),
        Arc::new(MockEmbeddingProvider::new(32)),
    );
    let app = create_app(AppState::with_memory_engine(
        Settings {
            rate_limit_enabled: false,
            ..Settings::default()
        },
        Arc::new(engine),
    ));
    World { app, facts }
}

impl World {
    async fn seed(&self, user: &str, minute: i64, change: impl FnOnce(&mut Fact)) -> Uuid {
        let at = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap() + Duration::minutes(minute);
        let mut fact = Fact::new(
            Uuid::new_v4(),
            ORG,
            user,
            MemoryType::Profile,
            format!("Fact number {minute}."),
            None,
            MemorySource::UserMessage,
            0.9,
            0.8,
            None,
            None,
            at,
            at,
            json!({}),
        )
        .unwrap();
        change(&mut fact);
        let id = fact.id;
        self.facts
            .insert_fact(&TenantContext::new(ORG, user).unwrap(), fact)
            .await
            .unwrap();
        id
    }

    async fn list(&self, query: &str) -> Value {
        let (name, value) = authorization_header();
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/users/{USER}/memories?{query}"))
                    .header("X-Organization-ID", ORG)
                    .header(name, value)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Every page; asserts that only the last one is short.
    async fn pages(&self, query: &str, limit: usize) -> Vec<Value> {
        let mut all = Vec::new();
        let mut cursor = String::new();
        loop {
            let page = self.list(&format!("{query}&limit={limit}{cursor}")).await;
            let memories = page["memories"].as_array().unwrap().clone();
            let next = page["next_cursor"].as_str().map(str::to_string);
            if next.is_some() {
                assert_eq!(memories.len(), limit, "a page before the last is full");
            }
            all.extend(memories);
            match next {
                Some(next) => cursor = format!("&cursor={next}"),
                None => return all,
            }
        }
    }
}

fn ids(memories: &[Value]) -> Vec<String> {
    memories
        .iter()
        .map(|memory| memory["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn only_current_memories_are_listed_unless_history_is_requested() {
    let world = world();
    let current = world.seed(USER, 1, |_| {}).await;
    let superseded = world
        .seed(USER, 2, |fact| {
            fact.superseded_at = Some(Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap());
            fact.superseded_by = Some(current);
        })
        .await;
    let ended = world
        .seed(USER, 3, |fact| {
            fact.invalid_at = Some(Utc.with_ymd_and_hms(2026, 1, 3, 0, 0, 0).unwrap());
        })
        .await;

    let page = world.list("").await;
    let memories = page["memories"].as_array().unwrap();
    assert_eq!(ids(memories), vec![current.to_string()]);
    assert!(memories[0].get("lifecycle").is_none(), "{page}");
    assert_eq!(memories[0]["recorded_at"], "2026-01-01T00:01:00Z");
    assert_eq!(memories[0]["updated_at"], "2026-01-01T00:01:00Z");

    let page = world.list("include_history=true").await;
    let memories = page["memories"].as_array().unwrap();
    assert_eq!(
        ids(memories),
        vec![
            ended.to_string(),
            superseded.to_string(),
            current.to_string()
        ]
    );
    assert_eq!(memories[0]["lifecycle"]["status"], "invalidated");
    assert_eq!(
        memories[0]["lifecycle"]["invalid_at"],
        "2026-01-03T00:00:00Z"
    );
    assert_eq!(memories[1]["lifecycle"]["status"], "superseded");
    assert_eq!(
        memories[1]["lifecycle"]["superseded_by"],
        current.to_string()
    );
    assert_eq!(
        memories[1]["lifecycle"]["superseded_at"],
        "2026-01-02T00:00:00Z"
    );
    assert!(memories[2].get("lifecycle").is_none());
}

#[tokio::test]
async fn pages_and_their_count_are_complete_with_history_between_the_current_memories() {
    let world = world();
    let mut current = Vec::new();
    // Runs of history longer than a page, between current memories.
    for minute in 0..60 {
        let is_current = minute % 7 == 0;
        let id = world
            .seed(USER, minute, |fact| {
                if !is_current {
                    fact.superseded_at = Some(fact.updated_at);
                }
            })
            .await;
        if is_current {
            current.insert(0, id.to_string());
        }
    }
    for limit in [1, 2, 3, 5, 9, 50] {
        assert_eq!(ids(&world.pages("", limit).await), current, "limit {limit}");
        assert_eq!(world.pages("include_history=true", limit).await.len(), 60);
    }
    // The other filters combine with it.
    assert_eq!(
        world.pages("q=number&memory_type=Profile", 4).await.len(),
        current.len()
    );
}

#[tokio::test]
async fn a_deleted_memory_is_marked_deleted_not_current() {
    let world = world();
    let tenant = TenantContext::new(ORG, USER).unwrap();
    let kept = world.seed(USER, 1, |_| {}).await;
    let deleted = world.seed(USER, 2, |_| {}).await;
    let deleted_history = world
        .seed(USER, 3, |fact| fact.superseded_at = Some(fact.updated_at))
        .await;
    for id in [deleted, deleted_history] {
        world.facts.soft_delete_fact(&tenant, id).await.unwrap();
    }

    let page = world.list("include_deleted=true").await;
    let memories = page["memories"].as_array().unwrap();
    assert_eq!(ids(memories), vec![deleted.to_string(), kept.to_string()]);
    assert_eq!(memories[0]["lifecycle"]["status"], "deleted");
    assert!(memories[0]["lifecycle"]["deleted_at"].is_string());
    assert!(memories[1].get("lifecycle").is_none());

    let page = world
        .list("include_deleted=true&include_history=true")
        .await;
    assert_eq!(page["memories"].as_array().unwrap().len(), 3);
    assert_eq!(page["memories"][0]["lifecycle"]["status"], "deleted");
    assert!(page["memories"][0]["lifecycle"]["superseded_at"].is_string());

    let page = world.list("include_history=true").await;
    assert_eq!(
        ids(page["memories"].as_array().unwrap()),
        vec![kept.to_string()]
    );
}

#[tokio::test]
async fn history_is_listed_for_the_requested_user_only() {
    let world = world();
    let mine = world.seed(USER, 1, |_| {}).await;
    world
        .seed("someone_else", 2, |fact| {
            fact.superseded_at = Some(fact.updated_at);
        })
        .await;
    let page = world.list("include_history=true").await;
    assert_eq!(
        ids(page["memories"].as_array().unwrap()),
        vec![mine.to_string()]
    );
}
