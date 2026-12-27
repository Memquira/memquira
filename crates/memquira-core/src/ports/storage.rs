use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memquira_common::MemquiraResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::pagination::PageCursor;
use crate::search::FulltextQuery;
use crate::{Fact, MemoryType, TenantContext};

/// What a vector write claims about points that may already exist for its fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorWriteIntent {
    /// The fact was created by this same operation with a newly allocated fact id, and this
    /// record's point id was allocated once for it: no other point of this fact can exist.
    FreshFact,
    /// The point id equals the fact id (episodes): an upsert overwrites the only point the fact
    /// can have.
    StablePointId,
    /// The fact may already have vectors (update, re-embed, import, anything unproven): every
    /// existing vector of the fact is replaced.
    Replace,
}

/// A ranked full-text query over one tenant's active facts.
#[derive(Debug, Clone)]
pub struct FactFulltextQuery {
    pub tenant: TenantContext,
    pub memory_types: Option<Vec<MemoryType>>,
    pub query: FulltextQuery,
    pub limit: usize,
    /// Which facts the limit applies to; the store filters before it ranks and truncates.
    pub lifecycle: FactLifecycle,
}

/// Which stored facts a read covers, by whether they are current ([`Fact::is_active`]: neither
/// superseded nor invalidated). Decided by the row alone, never by the engine's configuration, and
/// applied by the store before any limit or cursor, so a page or a top-k is never short because
/// history was removed from it afterwards. Soft-deleted rows are a separate choice
/// ([`FactSearchQuery::include_deleted`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactLifecycle {
    /// Every stored row: exports, maintenance and requests that ask for history.
    #[default]
    All,
    /// Current facts only.
    Current,
    /// Superseded and invalidated facts only.
    Historical,
}

impl FactLifecycle {
    /// What a request that may ask for history reads.
    pub fn for_request(include_history: bool) -> Self {
        if include_history {
            Self::All
        } else {
            Self::Current
        }
    }

    pub fn covers(self, fact: &Fact) -> bool {
        match self {
            Self::All => true,
            Self::Current => fact.is_active(),
            Self::Historical => !fact.is_active(),
        }
    }
}

/// A fact with its full-text relevance; higher is better. Scores are only comparable within one
/// query on one backend (SQLite BM25, Postgres `ts_rank_cd`, or term overlap in the mock).
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredFact {
    pub fact: Fact,
    pub score: f32,
}

/// Result of a fact retention prune operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPruneResult {
    /// Number of facts matched (dry-run) or soft-deleted (apply).
    pub count: usize,
    /// Fact IDs soft-deleted on apply; empty on dry-run.
    pub fact_ids: Vec<Uuid>,
}

/// Per-user aggregate for organization admin listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgUserSummary {
    pub user_id: String,
    pub memory_count: usize,
    pub last_memory_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactSearchQuery {
    pub tenant: TenantContext,
    pub memory_types: Option<Vec<MemoryType>>,
    pub query_text: Option<String>,
    pub limit: usize,
    pub cursor: Option<PageCursor>,
    pub include_deleted: bool,
    #[serde(default)]
    pub lifecycle: FactLifecycle,
}

impl FactSearchQuery {
    /// Every stored, undeleted row of the tenant, history included.
    pub fn new(tenant: TenantContext, limit: usize) -> Self {
        Self {
            tenant,
            memory_types: None,
            query_text: None,
            limit,
            cursor: None,
            include_deleted: false,
            lifecycle: FactLifecycle::All,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorRecord {
    pub id: Uuid,
    pub fact_id: Uuid,
    pub org_id: String,
    pub user_id: String,
    pub embedding: Vec<f32>,
    pub content: String,
    pub memory_type: MemoryType,
    pub metadata: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorSearchQuery {
    pub tenant: TenantContext,
    pub embedding: Vec<f32>,
    pub limit: usize,
    pub memory_types: Option<Vec<MemoryType>>,
    pub metadata_filter: Option<Value>,
}

/// One stored vector point of a fact, as a store reports it (write verification).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorPointState {
    pub point_id: String,
    pub content: String,
    pub memory_type: MemoryType,
}

/// `verify-vectors`: which points a verification scroll or count covers.
#[derive(Debug, Clone, PartialEq)]
pub enum PointScope {
    /// Points whose payload names exactly this organization and user.
    Tenant(TenantContext),
    /// The tenant's points whose payload entity id (`fact_id`; the episode id for episodes) is
    /// this id.
    TenantEntity(TenantContext, Uuid),
    /// Points with no usable tenant payload (`org_id` or `user_id` missing or empty). Maintenance
    /// discovery only: the caller learns point ids, never content.
    Unattributed,
}

/// One point as a verification scroll reports it. Payload fields are optional because a damaged
/// or foreign point may lack them; nothing is inferred. `content` is `None` for
/// [`PointScope::Unattributed`] (metadata only).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredPoint {
    /// The store's point id as text: a lowercase UUID or a decimal number.
    pub point_id: String,
    /// The payload `fact_id` as stored (it may not parse).
    pub entity_id: Option<String>,
    pub org_id: Option<String>,
    pub user_id: Option<String>,
    pub content: Option<String>,
    /// `None` when the payload type is missing or unknown.
    pub memory_type: Option<MemoryType>,
}

/// One page of a verification scroll; `next_cursor` is `None` after the last page.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PointPage {
    pub points: Vec<StoredPoint>,
    pub next_cursor: Option<String>,
}

/// What is known about a collection's embedding identity, read without any
/// write and (in dry runs) without any embedding call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorIdentityStatus {
    /// A recorded identity equals the configured provider's (and, when probed, its fingerprint).
    Verified,
    /// No identity record (a legacy, D-L3 store): re-embedding into it cannot be proven safe.
    Unrecorded,
    /// The record, the vector size or the fingerprint disagrees with the configured provider.
    Mismatch,
    /// Not determined (no provider configured, the collection is absent, or the check failed).
    Unavailable,
}

impl VectorIdentityStatus {
    /// Only a verified identity allows writing newly embedded vectors.
    pub fn allows_embedding(self) -> bool {
        self == Self::Verified
    }
}

/// The point-id order of the Qdrant store's replacement (`replace_reusing_point`): numeric ids
/// (zero-padded) before UUIDs (lowercase). Used to keep "the smallest id" consistently.
pub fn point_id_order_key(point_id: &str) -> String {
    match point_id.parse::<u64>() {
        Ok(num) => format!("n:{num:020}"),
        Err(_) => format!("u:{}", point_id.to_ascii_lowercase()),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorSearchResult {
    pub fact_id: Uuid,
    pub content: String,
    pub score: f32,
    pub memory_type: MemoryType,
    pub metadata: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgUserListQuery {
    pub org_id: String,
    pub limit: usize,
    pub cursor: Option<PageCursor>,
}

/// A fact row of one tenant read regardless of soft deletion, with its deletion state
/// (`FactStore::get_fact_including_deleted`).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredFactState {
    pub fact: Fact,
    /// True when the row is soft-deleted (`deleted_at` set).
    pub deleted: bool,
}

/// What [`FactStore::replace_fact`] puts in the target's place.
#[derive(Debug, Clone, PartialEq)]
pub enum FactReplacement {
    /// A new fact, stored with its exact-dedup key.
    New { fact: Box<Fact>, dedup_key: String },
    /// A current fact of the same tenant.
    Existing(Uuid),
}

/// The outcome of [`FactStore::replace_fact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceFactOutcome {
    Applied,
    /// No live fact of this tenant has the target's id.
    TargetMissing,
    /// The target is already superseded or invalid.
    TargetNotCurrent,
    /// A current fact already holds the new fact's dedup key.
    Duplicate {
        existing_fact_id: Uuid,
    },
    /// The existing replacement is no longer current.
    ReplacementNotCurrent,
}

/// The outcome of [`FactStore::insert_fact_deduplicated`].
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum DedupInsert {
    Inserted(Fact),
    /// An active fact (not deleted, superseded or invalid) of the same tenant already holds the key
    /// (e.g. a concurrent equivalent addition committed first); nothing was written.
    Duplicate {
        existing_fact_id: Uuid,
    },
}

#[async_trait]
pub trait FactStore: Send + Sync {
    async fn insert_fact(&self, tenant: &TenantContext, fact: Fact) -> MemquiraResult<Fact>;

    /// Inserts `fact` recording `dedup_key` (`dedup::exact_dedup_key` under the
    /// calling ingestion mode's `ExactDedupRule`) unless an
    /// active fact (not deleted, superseded or invalid) of the same tenant already holds that key. The SQL stores decide this
    /// atomically (a partial unique index, migration 15), so concurrent equivalent additions from
    /// any number of API processes store one fact. Only ingestion ADDs write a key; imports and
    /// `update_fact` never leave one on a row. The default (stores without the column, test
    /// wrappers) is a plain [`Self::insert_fact`].
    async fn insert_fact_deduplicated(
        &self,
        tenant: &TenantContext,
        fact: Fact,
        dedup_key: &str,
    ) -> MemquiraResult<DedupInsert> {
        let _ = dedup_key;
        self.insert_fact(tenant, fact)
            .await
            .map(DedupInsert::Inserted)
    }

    async fn update_fact(&self, tenant: &TenantContext, fact: Fact) -> MemquiraResult<Fact>;

    /// [`Self::update_fact`], only while the stored row is still current (not superseded or
    /// invalid): `Conflict` otherwise. For a write decided from an earlier read of a current fact,
    /// so it never makes a memory that was corrected meanwhile current again. The default (test
    /// wrappers) is a plain [`Self::update_fact`].
    async fn update_current_fact(
        &self,
        tenant: &TenantContext,
        fact: Fact,
    ) -> MemquiraResult<Fact> {
        self.update_fact(tenant, fact).await
    }

    /// Replaces the current fact `target` with `replacement` at `at`: the target is marked
    /// superseded and linked, and a new replacement is stored, all in one transaction that applies
    /// only while the target is current. Every outcome other than `Applied` writes nothing. The
    /// default (test wrappers) makes the same writes one by one.
    async fn replace_fact(
        &self,
        tenant: &TenantContext,
        target: Uuid,
        at: DateTime<Utc>,
        replacement: FactReplacement,
    ) -> MemquiraResult<ReplaceFactOutcome> {
        let Some(mut old) = self.get_fact(tenant, target).await? else {
            return Ok(ReplaceFactOutcome::TargetMissing);
        };
        if !old.is_active() {
            return Ok(ReplaceFactOutcome::TargetNotCurrent);
        }
        let before = old.clone();
        // The target gives up its dedup key first: the new text may differ only in case.
        old.superseded_at = Some(at);
        old.updated_at = at;
        let id = match replacement {
            FactReplacement::New { fact, dedup_key } => {
                self.update_fact(tenant, old.clone()).await?;
                match self
                    .insert_fact_deduplicated(tenant, *fact, &dedup_key)
                    .await?
                {
                    DedupInsert::Inserted(fact) => fact.id,
                    DedupInsert::Duplicate { existing_fact_id } => {
                        self.update_fact(tenant, before).await?;
                        return Ok(ReplaceFactOutcome::Duplicate { existing_fact_id });
                    }
                }
            }
            FactReplacement::Existing(id) => {
                let current = self.get_fact(tenant, id).await?;
                if !current.is_some_and(|fact| fact.is_active()) {
                    return Ok(ReplaceFactOutcome::ReplacementNotCurrent);
                }
                id
            }
        };
        old.superseded_by = Some(id);
        self.update_fact(tenant, old).await?;
        Ok(ReplaceFactOutcome::Applied)
    }

    /// The tenant's undeleted facts of `lifecycle` that cite any of `message_ids` in their
    /// `source_message_ids`. The default (test wrappers, stores without provenance) finds none.
    async fn facts_citing_messages(
        &self,
        tenant: &TenantContext,
        message_ids: &[String],
        lifecycle: FactLifecycle,
    ) -> MemquiraResult<Vec<Fact>> {
        let _ = (tenant, message_ids, lifecycle);
        Ok(Vec::new())
    }

    async fn get_fact(&self, tenant: &TenantContext, fact_id: Uuid)
    -> MemquiraResult<Option<Fact>>;

    /// The tenant's live facts among `fact_ids`, in no particular order; an unknown, deleted or
    /// other tenant's id is absent. The SQL stores read them in batches.
    async fn get_facts(
        &self,
        tenant: &TenantContext,
        fact_ids: &[Uuid],
    ) -> MemquiraResult<Vec<Fact>> {
        let mut facts = Vec::with_capacity(fact_ids.len());
        for id in fact_ids {
            facts.extend(self.get_fact(tenant, *id).await?);
        }
        Ok(facts)
    }

    /// The tenant's fact with this
    /// id whether or not it is soft-deleted, with its deletion state; `None` when no row of THIS
    /// tenant (organization and user) has the id, so another tenant's row is indistinguishable
    /// from an absent one. Only the delete and import paths use it: search, list, context,
    /// candidates and GET keep the live-only `get_fact`.
    async fn get_fact_including_deleted(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
    ) -> MemquiraResult<Option<StoredFactState>>;

    /// One page of the tenant's fact rows, live and soft-deleted, with their
    /// state, in ascending id order and strictly after `after` (keyset pagination; at most `limit`).
    async fn list_fact_states(
        &self,
        tenant: &TenantContext,
        after: Option<Uuid>,
        limit: usize,
    ) -> MemquiraResult<Vec<StoredFactState>>;

    /// Maintenance only (never reachable from an API route): whether ANY
    /// tenant has a fact row (live or deleted) with this id. Fact ids are global keys, so a vector
    /// that looks orphaned for one tenant may name another tenant's fact; the verifier must not
    /// delete it then. Answers existence only, never content or the owning tenant.
    async fn fact_id_exists_in_any_tenant(&self, fact_id: Uuid) -> MemquiraResult<bool>;

    async fn search_facts(&self, query: FactSearchQuery) -> MemquiraResult<Vec<Fact>>;

    /// Undeleted facts of `query.lifecycle` matching any term of `query`, best first, at most
    /// `query.limit`. An empty query returns no facts.
    async fn fulltext_search_facts(
        &self,
        query: FactFulltextQuery,
    ) -> MemquiraResult<Vec<ScoredFact>>;

    async fn soft_delete_fact(&self, tenant: &TenantContext, fact_id: Uuid) -> MemquiraResult<()>;

    /// Which of `message_ids` a soft-deleted fact of THIS tenant cites in its
    /// `source_message_ids`. Episode retrieval leaves those source messages out, so information a
    /// deleted memory was extracted from does not come back through its message. Other tenants'
    /// rows never match; live facts never match. The default (test wrappers, stores without
    /// provenance) matches nothing.
    async fn message_ids_cited_by_deleted_facts(
        &self,
        tenant: &TenantContext,
        message_ids: &[String],
    ) -> MemquiraResult<std::collections::HashSet<String>> {
        let _ = (tenant, message_ids);
        Ok(std::collections::HashSet::new())
    }

    /// Appends `message_ids` that the live fact does not cite yet to its `source_message_ids`
    /// (provenance only: content, times, dedup key and vector are unchanged). Used when a message
    /// restates a stored fact and ingestion stores nothing new (a duplicate or no-op), so deleting
    /// the fact later also withholds that message. A deleted or unknown fact is left alone. The
    /// default (test wrappers) records nothing.
    async fn add_fact_source_message_ids(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
        message_ids: &[String],
    ) -> MemquiraResult<()> {
        let _ = (tenant, fact_id, message_ids);
        Ok(())
    }

    /// Records that the user has now stated a live fact that so far only the assistant had, or that
    /// could be attributed to nobody (`system`): its
    /// source becomes the user's message. One conditional write of that field alone, so nothing a
    /// concurrent request changed is overwritten. A fact from any other source, or a deleted or
    /// unknown one, is left alone. The default (test wrappers) records nothing.
    async fn mark_fact_stated_by_user(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
    ) -> MemquiraResult<()> {
        let _ = (tenant, fact_id);
        Ok(())
    }

    /// When each of `fact_ids` that THIS tenant holds soft-deleted was deleted. Live, unknown and
    /// other tenants' ids are absent. Exports use it to mark deleted facts and imports to keep a
    /// deletion the target already holds. The default (test wrappers) reads each id and, lacking
    /// the stored time, reports the fact's `updated_at`.
    async fn deleted_fact_times(
        &self,
        tenant: &TenantContext,
        fact_ids: &[Uuid],
    ) -> MemquiraResult<std::collections::HashMap<Uuid, DateTime<Utc>>> {
        let mut times = std::collections::HashMap::new();
        for id in fact_ids {
            if let Some(state) = self.get_fact_including_deleted(tenant, *id).await?
                && state.deleted
            {
                times.insert(*id, state.fact.updated_at);
            }
        }
        Ok(times)
    }

    /// Stores `fact` already soft-deleted at `deleted_at` (an import of a deleted fact): it is
    /// never live. The SQL stores and the mock write it in one statement; the default (test
    /// wrappers) inserts it and then soft-deletes it.
    async fn insert_deleted_fact(
        &self,
        tenant: &TenantContext,
        fact: Fact,
        deleted_at: DateTime<Utc>,
    ) -> MemquiraResult<()> {
        let _ = deleted_at;
        let id = fact.id;
        self.insert_fact(tenant, fact).await?;
        self.soft_delete_fact(tenant, id).await
    }

    async fn delete_user_data(&self, tenant: &TenantContext) -> MemquiraResult<()>;

    /// Soft-deletes active facts with `updated_at` older than `cutoff` for the tenant.
    /// When `dry_run` is true, counts matches without deleting.
    async fn delete_facts_older_than(
        &self,
        tenant: &TenantContext,
        cutoff: DateTime<Utc>,
        dry_run: bool,
    ) -> MemquiraResult<RetentionPruneResult>;

    /// Counts stored (non-deleted) facts for an organization: the capacity count quotas use
    /// . Invalidated and superseded facts are included; they still take storage.
    async fn count_facts_by_org(&self, org_id: &str) -> MemquiraResult<usize>;

    /// Counts active facts for an organization: not deleted, and neither `invalid_at` nor
    /// `superseded_at` set. Never used for quotas.
    async fn count_active_facts_by_org(&self, org_id: &str) -> MemquiraResult<usize>;

    /// Counts active (non-deleted) facts for one tenant user.
    async fn count_facts_by_user(&self, tenant: &TenantContext) -> MemquiraResult<usize>;

    /// Counts the tenant's superseded and invalidated facts (not deleted): how many hits of a
    /// search over current facts history can take. The SQL stores count; the default (test
    /// wrappers) reads them.
    async fn count_historical_facts(&self, tenant: &TenantContext) -> MemquiraResult<usize> {
        Ok(self
            .search_facts(FactSearchQuery {
                lifecycle: FactLifecycle::Historical,
                ..FactSearchQuery::new(tenant.clone(), 1_000_000)
            })
            .await?
            .len())
    }

    /// Counts distinct users with at least one active fact in the organization.
    async fn count_users_by_org(&self, org_id: &str) -> MemquiraResult<usize>;

    /// Lists users with memory aggregates for an organization.
    async fn list_users_by_org(
        &self,
        query: OrgUserListQuery,
    ) -> MemquiraResult<Vec<OrgUserSummary>>;
}

#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Writes `record` so that it is the only vector of `record.fact_id` for the tenant (stores
    /// that key points by fact replace; others insert by point id).
    async fn upsert_vector(
        &self,
        tenant: &TenantContext,
        record: VectorRecord,
    ) -> MemquiraResult<()>;

    /// Writes `record` with an explicit claim about existing points of its fact. The
    /// default keeps the earlier behaviour of every store: `Replace` deletes the fact's vectors
    /// (a missing one is fine) and upserts; the other intents upsert. A store may only use the
    /// claim to skip work that cannot change the result.
    async fn write_vector(
        &self,
        tenant: &TenantContext,
        record: VectorRecord,
        intent: VectorWriteIntent,
    ) -> MemquiraResult<()> {
        if intent == VectorWriteIntent::Replace {
            match self.delete_by_fact_id(tenant, record.fact_id).await {
                Ok(()) | Err(memquira_common::MemquiraError::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        self.upsert_vector(tenant, record).await
    }

    async fn search_vectors(
        &self,
        query: VectorSearchQuery,
    ) -> MemquiraResult<Vec<VectorSearchResult>>;

    async fn delete_by_fact_id(&self, tenant: &TenantContext, fact_id: Uuid) -> MemquiraResult<()>;

    async fn delete_by_user(&self, tenant: &TenantContext) -> MemquiraResult<()>;

    /// Every point the tenant has for `fact_id` (an UPDATE verifies the shared
    /// store after writing). `None` = this store cannot report points, so no verification runs.
    async fn fact_vector_points(
        &self,
        _tenant: &TenantContext,
        _fact_id: Uuid,
    ) -> MemquiraResult<Option<Vec<VectorPointState>>> {
        Ok(None)
    }

    /// One page (at most `limit` points, ascending point id) of the points in
    /// `scope`, continuing after `cursor`; read-only. A store that cannot enumerate fails closed,
    /// so a verification is reported blocked, never clean.
    async fn scroll_points(
        &self,
        _scope: &PointScope,
        _cursor: Option<String>,
        _limit: usize,
    ) -> MemquiraResult<PointPage> {
        Err(memquira_common::MemquiraError::ValidationError(
            "this vector store cannot enumerate points for verification".to_string(),
        ))
    }

    /// The exact number of points in `scope` (the completeness check of a
    /// scroll); read-only.
    async fn count_points(&self, _scope: &PointScope) -> MemquiraResult<u64> {
        Err(memquira_common::MemquiraError::ValidationError(
            "this vector store cannot count points for verification".to_string(),
        ))
    }

    /// Deletes exactly these points, and only those of them whose payload
    /// names `tenant` (a point of any other tenant, or without tenant payload, is never touched).
    async fn delete_points(
        &self,
        _tenant: &TenantContext,
        _point_ids: &[String],
    ) -> MemquiraResult<()> {
        Err(memquira_common::MemquiraError::ValidationError(
            "this vector store cannot delete points by id".to_string(),
        ))
    }
}
