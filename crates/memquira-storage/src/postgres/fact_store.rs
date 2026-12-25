use async_trait::async_trait;
use chrono::{DateTime, Utc};
use memquira_common::{MemquiraError, MemquiraResult};
use memquira_core::{Fact, MemorySource, TenantContext};
use sqlx::postgres::PgPool;
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

use memquira_core::ports::{
    DedupInsert, FactFulltextQuery, FactLifecycle, FactReplacement, FactSearchQuery, FactStore,
    ReplaceFactOutcome, RetentionPruneResult, ScoredFact, StoredFactState,
};

/// The SQL condition of a current row (neither superseded nor invalid).
const IS_CURRENT: &str = " AND superseded_at IS NULL AND invalid_at IS NULL";
/// The partial unique index of migration 15; the conflict target must match it.
const DEDUP_CONFLICT: &str = "ON CONFLICT (org_id, user_id, dedup_key) WHERE dedup_key IS NOT NULL AND deleted_at IS NULL AND superseded_at IS NULL AND invalid_at IS NULL DO NOTHING";

use super::conversions::{
    StructureColumns, memory_source_to_str, memory_type_to_str, row_to_fact,
    structure_from_columns, structure_to_columns,
};

fn storage_error(context: impl Into<String>, error: impl std::fmt::Display) -> MemquiraError {
    MemquiraError::StorageError(format!("{}: {error}", context.into()))
}

/// Compare-and-set attempts for a provenance append before it reports a conflict.
const PROVENANCE_WRITE_ATTEMPTS: usize = 5;

fn ensure_fact_tenant(fact: &Fact, tenant: &TenantContext) -> MemquiraResult<()> {
    if fact.org_id == tenant.org_id && fact.user_id == tenant.user_id {
        Ok(())
    } else {
        Err(MemquiraError::Forbidden)
    }
}

fn parse_row(row: &sqlx::postgres::PgRow) -> MemquiraResult<Fact> {
    let fact = row_to_fact(
        row.try_get("id")
            .map_err(|error| storage_error("row id", error))?,
        row.try_get("org_id")
            .map_err(|error| storage_error("row org_id", error))?,
        row.try_get("user_id")
            .map_err(|error| storage_error("row user_id", error))?,
        row.try_get("memory_type")
            .map_err(|error| storage_error("row memory_type", error))?,
        row.try_get("content")
            .map_err(|error| storage_error("row content", error))?,
        row.try_get("summary")
            .map_err(|error| storage_error("row summary", error))?,
        row.try_get("source")
            .map_err(|error| storage_error("row source", error))?,
        row.try_get("confidence")
            .map_err(|error| storage_error("row confidence", error))?,
        row.try_get("importance")
            .map_err(|error| storage_error("row importance", error))?,
        row.try_get("valid_at")
            .map_err(|error| storage_error("row valid_at", error))?,
        row.try_get("invalid_at")
            .map_err(|error| storage_error("row invalid_at", error))?,
        row.try_get("recorded_at")
            .map_err(|error| storage_error("row recorded_at", error))?,
        row.try_get("updated_at")
            .map_err(|error| storage_error("row updated_at", error))?,
        row.try_get("metadata")
            .map_err(|error| storage_error("row metadata", error))?,
    )?;
    let structure = structure_from_columns(StructureColumns {
        subject: row
            .try_get("subject")
            .map_err(|error| storage_error("row subject", error))?,
        event_time_start: row
            .try_get("event_time_start")
            .map_err(|error| storage_error("row event_time_start", error))?,
        event_time_end: row
            .try_get("event_time_end")
            .map_err(|error| storage_error("row event_time_end", error))?,
        event_time_granularity: row
            .try_get("event_time_granularity")
            .map_err(|error| storage_error("row event_time_granularity", error))?,
        event_time_text: row
            .try_get("event_time_text")
            .map_err(|error| storage_error("row event_time_text", error))?,
        observed_at: row
            .try_get("observed_at")
            .map_err(|error| storage_error("row observed_at", error))?,
        session_id: row
            .try_get("session_id")
            .map_err(|error| storage_error("row session_id", error))?,
        source_message_ids: row
            .try_get("source_message_ids")
            .map_err(|error| storage_error("row source_message_ids", error))?,
    })?;
    let mut fact = fact.with_structure(structure);
    fact.superseded_at = row
        .try_get("superseded_at")
        .map_err(|error| storage_error("row superseded_at", error))?;
    fact.superseded_by = row
        .try_get("superseded_by")
        .map_err(|error| storage_error("row superseded_by", error))?;
    Ok(fact)
}

/// Fact ids per batched read.
const FACT_READ_CHUNK: usize = 500;

/// `Fact::is_active` in SQL. `prefix` qualifies the columns ("" or "f.").
fn push_lifecycle_filter(
    builder: &mut QueryBuilder<Postgres>,
    prefix: &'static str,
    lifecycle: FactLifecycle,
) {
    match lifecycle {
        FactLifecycle::All => {}
        FactLifecycle::Current => {
            builder.push(format!(
                " AND {prefix}superseded_at IS NULL AND {prefix}invalid_at IS NULL"
            ));
        }
        FactLifecycle::Historical => {
            builder.push(format!(
                " AND ({prefix}superseded_at IS NOT NULL OR {prefix}invalid_at IS NOT NULL)"
            ));
        }
    }
}

#[derive(Clone, Debug)]
pub struct PostgresFactStore {
    pool: PgPool,
}

impl PostgresFactStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub async fn connect(database_url: &str) -> MemquiraResult<Self> {
        let pool = PgPool::connect(database_url)
            .await
            .map_err(|error| storage_error("failed to connect postgres database", error))?;

        crate::migrations::postgres::run_postgres_migrations(&pool).await?;

        Ok(Self::new(pool))
    }

    pub fn pool(&self) -> PgPool {
        self.pool.clone()
    }

    async fn fetch_fact_row(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
        include_deleted: bool,
    ) -> MemquiraResult<Option<Fact>> {
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, user_id, memory_type, content, summary, source, confidence, importance, valid_at, invalid_at, recorded_at, updated_at, metadata, subject, event_time_start, event_time_end, event_time_granularity, event_time_text, observed_at, session_id, source_message_ids, superseded_at, superseded_by FROM facts WHERE id = ",
        );
        query.push_bind(fact_id);
        query.push(" AND org_id = ");
        query.push_bind(&tenant.org_id);
        query.push(" AND user_id = ");
        query.push_bind(&tenant.user_id);

        if !include_deleted {
            query.push(" AND deleted_at IS NULL");
        }

        let row = query
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| storage_error("failed to fetch fact", error))?;

        row.as_ref().map(parse_row).transpose()
    }

    /// One tenant-scoped row regardless of soft deletion, with its state.
    async fn fetch_fact_state(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
    ) -> MemquiraResult<Option<StoredFactState>> {
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, user_id, memory_type, content, summary, source, confidence, importance, valid_at, invalid_at, recorded_at, updated_at, metadata, subject, event_time_start, event_time_end, event_time_granularity, event_time_text, observed_at, session_id, source_message_ids, superseded_at, superseded_by, (deleted_at IS NOT NULL) AS is_deleted FROM facts WHERE id = ",
        );
        query.push_bind(fact_id);
        query.push(" AND org_id = ");
        query.push_bind(&tenant.org_id);
        query.push(" AND user_id = ");
        query.push_bind(&tenant.user_id);

        let Some(row) = query
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| storage_error("failed to fetch fact", error))?
        else {
            return Ok(None);
        };
        let deleted: bool = row
            .try_get("is_deleted")
            .map_err(|error| storage_error("failed to read fact deletion state", error))?;
        Ok(Some(StoredFactState {
            fact: parse_row(&row)?,
            deleted,
        }))
    }
}

impl PostgresFactStore {
    /// Inserts the row (with `dedup_key`, or NULL); returns the number of rows written (0 = an
    /// active fact of the tenant already holds the key).
    async fn insert_row(
        &self,
        tenant: &TenantContext,
        fact: &Fact,
        dedup_key: Option<&str>,
        deleted_at: Option<DateTime<Utc>>,
    ) -> MemquiraResult<u64> {
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|error| storage_error("failed to insert fact", error))?;
        Self::insert_row_on(&mut conn, tenant, fact, dedup_key, deleted_at).await
    }

    /// [`Self::insert_row`] on the caller's connection (or transaction).
    async fn insert_row_on(
        conn: &mut sqlx::PgConnection,
        tenant: &TenantContext,
        fact: &Fact,
        dedup_key: Option<&str>,
        deleted_at: Option<DateTime<Utc>>,
    ) -> MemquiraResult<u64> {
        ensure_fact_tenant(fact, tenant)?;

        let exists = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(1) FROM facts WHERE id = $1 AND org_id = $2 AND user_id = $3",
        )
        .bind(fact.id)
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(|error| storage_error("failed to check existing fact", error))?;

        if exists > 0 {
            return Err(MemquiraError::Conflict(format!(
                "fact already exists: {}",
                fact.id
            )));
        }

        let structure = structure_to_columns(&fact.structure);
        // Only a keyed (ingestion) insert names `dedup_key`; every other insert
        // (imports included) keeps the statement of the schema before migration 15.
        let (key_column, key_value, conflict) = match dedup_key {
            Some(_) => (", dedup_key", ", $26", DEDUP_CONFLICT),
            None => ("", "", ""),
        };
        let sql = format!(
            r#"
            INSERT INTO facts (
                id, org_id, user_id, memory_type, content, summary, source,
                confidence, importance, valid_at, invalid_at, recorded_at, updated_at,
                metadata, deleted_at,
                subject, event_time_start, event_time_end, event_time_granularity,
                event_time_text, observed_at, session_id, source_message_ids,
                superseded_at, superseded_by{key_column}
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $25,
                $15, $16, $17, $18, $19, $20, $21, $22, $23, $24{key_value}
            )
            {conflict}
            "#
        );
        let mut query = sqlx::query(&sql)
            .bind(fact.id)
            .bind(&fact.org_id)
            .bind(&fact.user_id)
            .bind(memory_type_to_str(fact.memory_type))
            .bind(&fact.content)
            .bind(&fact.summary)
            .bind(memory_source_to_str(fact.source))
            .bind(fact.confidence)
            .bind(fact.importance)
            .bind(fact.valid_at)
            .bind(fact.invalid_at)
            .bind(fact.recorded_at)
            .bind(fact.updated_at)
            .bind(&fact.metadata)
            .bind(structure.subject)
            .bind(structure.event_time_start)
            .bind(structure.event_time_end)
            .bind(structure.event_time_granularity)
            .bind(structure.event_time_text)
            .bind(structure.observed_at)
            .bind(structure.session_id)
            .bind(structure.source_message_ids)
            .bind(fact.superseded_at)
            .bind(fact.superseded_by)
            .bind(deleted_at);
        if let Some(key) = dedup_key {
            query = query.bind(key);
        }
        let result = query
            .execute(&mut *conn)
            .await
            .map_err(|error| storage_error("failed to insert fact", error))?;

        Ok(result.rows_affected())
    }

    /// Writes every column of the live row `fact.id`, clearing its dedup key; returns the rows
    /// written. `condition` is a fixed extra SQL condition.
    async fn update_row(
        &self,
        tenant: &TenantContext,
        fact: &Fact,
        condition: &'static str,
    ) -> MemquiraResult<u64> {
        ensure_fact_tenant(fact, tenant)?;

        let structure = structure_to_columns(&fact.structure);
        let sql = format!(
            r#"
            UPDATE facts SET
                memory_type = $1,
                content = $2,
                summary = $3,
                source = $4,
                confidence = $5,
                importance = $6,
                valid_at = $7,
                invalid_at = $8,
                recorded_at = $9,
                updated_at = $10,
                metadata = $11,
                subject = $15,
                event_time_start = $16,
                event_time_end = $17,
                event_time_granularity = $18,
                event_time_text = $19,
                observed_at = $20,
                session_id = $21,
                source_message_ids = $22,
                superseded_at = $23,
                superseded_by = $24,
                dedup_key = NULL
            WHERE id = $12 AND org_id = $13 AND user_id = $14 AND deleted_at IS NULL{condition}
            "#
        );
        let result = sqlx::query(&sql)
            .bind(memory_type_to_str(fact.memory_type))
            .bind(&fact.content)
            .bind(&fact.summary)
            .bind(memory_source_to_str(fact.source))
            .bind(fact.confidence)
            .bind(fact.importance)
            .bind(fact.valid_at)
            .bind(fact.invalid_at)
            .bind(fact.recorded_at)
            .bind(fact.updated_at)
            .bind(&fact.metadata)
            .bind(fact.id)
            .bind(&tenant.org_id)
            .bind(&tenant.user_id)
            .bind(structure.subject)
            .bind(structure.event_time_start)
            .bind(structure.event_time_end)
            .bind(structure.event_time_granularity)
            .bind(structure.event_time_text)
            .bind(structure.observed_at)
            .bind(structure.session_id)
            .bind(structure.source_message_ids)
            .bind(fact.superseded_at)
            .bind(fact.superseded_by)
            .execute(&self.pool)
            .await
            .map_err(|error| storage_error("failed to update fact", error))?;

        Ok(result.rows_affected())
    }

    async fn fact_holding_dedup_key(
        &self,
        tenant: &TenantContext,
        dedup_key: &str,
    ) -> MemquiraResult<Option<Uuid>> {
        sqlx::query_scalar(
            "SELECT id FROM facts WHERE org_id = $1 AND user_id = $2 AND dedup_key = $3 AND deleted_at IS NULL AND superseded_at IS NULL AND invalid_at IS NULL LIMIT 1",
        )
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .bind(dedup_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| storage_error("failed to read fact dedup key", error))
    }
}

#[async_trait]
impl FactStore for PostgresFactStore {
    async fn insert_fact(&self, tenant: &TenantContext, fact: Fact) -> MemquiraResult<Fact> {
        self.insert_row(tenant, &fact, None, None).await?;
        Ok(fact)
    }

    async fn insert_fact_deduplicated(
        &self,
        tenant: &TenantContext,
        fact: Fact,
        dedup_key: &str,
    ) -> MemquiraResult<DedupInsert> {
        // Under READ COMMITTED the conflict waits for a concurrent holder to commit or roll back;
        // the read-back then sees the committed holder. A holder deleted in between frees the key.
        for _ in 0..3 {
            if self
                .insert_row(tenant, &fact, Some(dedup_key), None)
                .await?
                > 0
            {
                return Ok(DedupInsert::Inserted(fact));
            }
            if let Some(existing_fact_id) = self.fact_holding_dedup_key(tenant, dedup_key).await? {
                return Ok(DedupInsert::Duplicate { existing_fact_id });
            }
        }
        Err(MemquiraError::Conflict(
            "fact dedup key contended; retry the request".to_string(),
        ))
    }

    async fn update_fact(&self, tenant: &TenantContext, fact: Fact) -> MemquiraResult<Fact> {
        if self.update_row(tenant, &fact, "").await? == 0 {
            return Err(MemquiraError::NotFound(format!(
                "fact not found: {}",
                fact.id
            )));
        }
        Ok(fact)
    }

    async fn update_current_fact(
        &self,
        tenant: &TenantContext,
        fact: Fact,
    ) -> MemquiraResult<Fact> {
        if self.update_row(tenant, &fact, IS_CURRENT).await? == 0 {
            return Err(MemquiraError::Conflict(
                "the memory was changed by another request; retry the request".to_string(),
            ));
        }
        Ok(fact)
    }

    async fn replace_fact(
        &self,
        tenant: &TenantContext,
        target: Uuid,
        at: DateTime<Utc>,
        replacement: FactReplacement,
    ) -> MemquiraResult<ReplaceFactOutcome> {
        let failed = |error| storage_error("failed to replace fact", error);
        // Dropped without a commit (every early return), the transaction rolls back.
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // Both rows are locked in id order, so two replacements never deadlock and the second one
        // sees what the first committed.
        let mut ids = vec![target];
        if let FactReplacement::Existing(id) = &replacement {
            ids.push(*id);
        }
        let current: Vec<Uuid> = sqlx::query_scalar(&format!(
            "SELECT id FROM facts WHERE id = ANY($1) AND org_id = $2 AND user_id = $3 \
             AND deleted_at IS NULL{IS_CURRENT} ORDER BY id FOR UPDATE"
        ))
        .bind(&ids)
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(failed)?;
        let superseded = current.contains(&target);
        if superseded {
            sqlx::query(&format!(
                "UPDATE facts SET superseded_at = $1, updated_at = $2 \
                 WHERE id = $3 AND org_id = $4 AND user_id = $5 AND deleted_at IS NULL{IS_CURRENT}"
            ))
            .bind(at)
            .bind(at)
            .bind(target)
            .bind(&tenant.org_id)
            .bind(&tenant.user_id)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        }
        if !superseded {
            drop(tx);
            return Ok(match self.get_fact(tenant, target).await? {
                Some(_) => ReplaceFactOutcome::TargetNotCurrent,
                None => ReplaceFactOutcome::TargetMissing,
            });
        }
        let replacement_id = match &replacement {
            FactReplacement::New { fact, dedup_key } => {
                let inserted =
                    Self::insert_row_on(&mut tx, tenant, fact, Some(dedup_key), None).await?;
                if inserted == 0 {
                    tx.rollback().await.map_err(failed)?;
                    return match self.fact_holding_dedup_key(tenant, dedup_key).await? {
                        Some(existing_fact_id) => {
                            Ok(ReplaceFactOutcome::Duplicate { existing_fact_id })
                        }
                        None => Err(MemquiraError::Conflict(
                            "fact dedup key contended; retry the request".to_string(),
                        )),
                    };
                }
                fact.id
            }
            FactReplacement::Existing(id) => {
                if !current.contains(id) {
                    return Ok(ReplaceFactOutcome::ReplacementNotCurrent);
                }
                *id
            }
        };
        sqlx::query("UPDATE facts SET superseded_by = $1 WHERE id = $2")
            .bind(replacement_id)
            .bind(target)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(ReplaceFactOutcome::Applied)
    }

    async fn facts_citing_messages(
        &self,
        tenant: &TenantContext,
        message_ids: &[String],
        lifecycle: FactLifecycle,
    ) -> MemquiraResult<Vec<Fact>> {
        if message_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, user_id, memory_type, content, summary, source, confidence, importance, valid_at, invalid_at, recorded_at, updated_at, metadata, subject, event_time_start, event_time_end, event_time_granularity, event_time_text, observed_at, session_id, source_message_ids, superseded_at, superseded_by FROM facts WHERE org_id = ",
        );
        builder.push_bind(&tenant.org_id);
        builder.push(" AND user_id = ");
        builder.push_bind(&tenant.user_id);
        builder.push(
            " AND deleted_at IS NULL AND jsonb_typeof(source_message_ids) = 'array' \
             AND source_message_ids ?| ",
        );
        builder.push_bind(message_ids);
        push_lifecycle_filter(&mut builder, "", lifecycle);
        builder.push(" ORDER BY recorded_at, id");
        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|error| storage_error("failed to read facts of messages", error))?;
        rows.iter().map(parse_row).collect()
    }

    async fn get_fact(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
    ) -> MemquiraResult<Option<Fact>> {
        self.fetch_fact_row(tenant, fact_id, false).await
    }

    async fn get_facts(
        &self,
        tenant: &TenantContext,
        fact_ids: &[Uuid],
    ) -> MemquiraResult<Vec<Fact>> {
        let mut facts = Vec::with_capacity(fact_ids.len());
        for chunk in fact_ids.chunks(FACT_READ_CHUNK) {
            let mut builder = QueryBuilder::<Postgres>::new(
                "SELECT id, org_id, user_id, memory_type, content, summary, source, confidence, importance, valid_at, invalid_at, recorded_at, updated_at, metadata, subject, event_time_start, event_time_end, event_time_granularity, event_time_text, observed_at, session_id, source_message_ids, superseded_at, superseded_by FROM facts WHERE org_id = ",
            );
            builder.push_bind(&tenant.org_id);
            builder.push(" AND user_id = ");
            builder.push_bind(&tenant.user_id);
            builder.push(" AND deleted_at IS NULL AND id IN (");
            let mut separated = builder.separated(", ");
            for id in chunk {
                separated.push_bind(*id);
            }
            separated.push_unseparated(")");
            let rows = builder
                .build()
                .fetch_all(&self.pool)
                .await
                .map_err(|error| storage_error("failed to fetch facts", error))?;
            for row in &rows {
                facts.push(parse_row(row)?);
            }
        }
        Ok(facts)
    }

    async fn get_fact_including_deleted(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
    ) -> MemquiraResult<Option<StoredFactState>> {
        self.fetch_fact_state(tenant, fact_id).await
    }

    async fn list_fact_states(
        &self,
        tenant: &TenantContext,
        after: Option<Uuid>,
        limit: usize,
    ) -> MemquiraResult<Vec<StoredFactState>> {
        let mut query = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, user_id, memory_type, content, summary, source, confidence, importance, valid_at, invalid_at, recorded_at, updated_at, metadata, subject, event_time_start, event_time_end, event_time_granularity, event_time_text, observed_at, session_id, source_message_ids, superseded_at, superseded_by, (deleted_at IS NOT NULL) AS is_deleted FROM facts WHERE org_id = ",
        );
        query.push_bind(&tenant.org_id);
        query.push(" AND user_id = ");
        query.push_bind(&tenant.user_id);
        if let Some(after) = after {
            query.push(" AND id > ");
            query.push_bind(after);
        }
        query.push(" ORDER BY id ASC LIMIT ");
        query.push_bind(
            i64::try_from(limit)
                .map_err(|error| storage_error("fact state page limit out of range", error))?,
        );
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|error| storage_error("failed to list fact states", error))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let deleted: bool = row
                .try_get("is_deleted")
                .map_err(|error| storage_error("failed to read fact deletion state", error))?;
            out.push(StoredFactState {
                fact: parse_row(row)?,
                deleted,
            });
        }
        Ok(out)
    }

    async fn fact_id_exists_in_any_tenant(&self, fact_id: Uuid) -> MemquiraResult<bool> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM facts WHERE id = ");
        query.push_bind(fact_id);
        query.push(" LIMIT 1");
        let row = query
            .build()
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| storage_error("failed to check fact id", error))?;
        Ok(row.is_some())
    }

    async fn search_facts(&self, query: FactSearchQuery) -> MemquiraResult<Vec<Fact>> {
        use crate::keyword_search::push_postgres_fact_keyword_filter;
        use crate::pagination::{fetch_limit, push_postgres_desc_cursor_uuid};

        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, user_id, memory_type, content, summary, source, confidence, importance, valid_at, invalid_at, recorded_at, updated_at, metadata, subject, event_time_start, event_time_end, event_time_granularity, event_time_text, observed_at, session_id, source_message_ids, superseded_at, superseded_by FROM facts WHERE org_id = ",
        );
        builder.push_bind(&query.tenant.org_id);
        builder.push(" AND user_id = ");
        builder.push_bind(&query.tenant.user_id);

        if !query.include_deleted {
            builder.push(" AND deleted_at IS NULL");
        }
        push_lifecycle_filter(&mut builder, "", query.lifecycle);

        if let Some(memory_types) = &query.memory_types
            && !memory_types.is_empty()
        {
            builder.push(" AND memory_type IN (");
            let mut separated = builder.separated(", ");
            for memory_type in memory_types {
                separated.push_bind(memory_type_to_str(*memory_type));
            }
            separated.push_unseparated(") ");
        }

        if let Some(query_text) = &query.query_text {
            push_postgres_fact_keyword_filter(&mut builder, query_text);
        }

        if let Some(cursor) = &query.cursor {
            push_postgres_desc_cursor_uuid(&mut builder, "updated_at", "id", cursor);
        }

        builder.push(" ORDER BY updated_at DESC, id DESC LIMIT ");
        builder.push_bind(i64::try_from(fetch_limit(query.limit)).map_err(|error| {
            storage_error("fact search limit out of range for postgres", error)
        })?);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|error| storage_error("failed to search facts", error))?;

        rows.iter().map(parse_row).collect()
    }

    /// `websearch_to_tsquery` over the weighted `fts` column (migration 0011), ranked by
    /// `ts_rank_cd`. Terms are letters and digits only (`FulltextQuery`), joined with `or`.
    ///
    /// Ties follow the same stable order as SQLite: content in byte order (`COLLATE "C"`,
    /// matching SQLite's binary collation), then source message ids, then subject; the id only
    /// separates facts identical in all three.
    async fn fulltext_search_facts(
        &self,
        query: FactFulltextQuery,
    ) -> MemquiraResult<Vec<ScoredFact>> {
        if query.query.is_empty() || query.limit == 0 {
            return Ok(Vec::new());
        }
        let websearch = query.query.to_websearch();
        let mut builder = QueryBuilder::<Postgres>::new(
            "SELECT id, org_id, user_id, memory_type, content, summary, source, confidence, importance, valid_at, invalid_at, recorded_at, updated_at, metadata, subject, event_time_start, event_time_end, event_time_granularity, event_time_text, observed_at, session_id, source_message_ids, superseded_at, superseded_by, ts_rank_cd(fts, websearch_to_tsquery('english', ",
        );
        builder.push_bind(websearch.clone());
        builder.push(")) AS fts_rank FROM facts WHERE org_id = ");
        builder.push_bind(&query.tenant.org_id);
        builder.push(" AND user_id = ");
        builder.push_bind(&query.tenant.user_id);
        builder.push(" AND deleted_at IS NULL AND fts @@ websearch_to_tsquery('english', ");
        builder.push_bind(websearch);
        builder.push(")");
        push_lifecycle_filter(&mut builder, "", query.lifecycle);
        if let Some(memory_types) = &query.memory_types
            && !memory_types.is_empty()
        {
            builder.push(" AND memory_type IN (");
            let mut separated = builder.separated(", ");
            for memory_type in memory_types {
                separated.push_bind(memory_type_to_str(*memory_type));
            }
            separated.push_unseparated(") ");
        }
        builder.push(
            " ORDER BY fts_rank DESC, content COLLATE \"C\" ASC, \
             COALESCE(source_message_ids::text, '') COLLATE \"C\" ASC, \
             COALESCE(subject, '') COLLATE \"C\" ASC, id ASC LIMIT ",
        );
        builder.push_bind(i64::try_from(query.limit).map_err(|error| {
            storage_error("full-text search limit out of range for postgres", error)
        })?);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|error| storage_error("failed to run full-text fact search", error))?;
        rows.iter()
            .map(|row| {
                let rank: f32 = row
                    .try_get("fts_rank")
                    .map_err(|error| storage_error("row fts_rank", error))?;
                Ok(ScoredFact {
                    fact: parse_row(row)?,
                    score: rank,
                })
            })
            .collect()
    }

    async fn soft_delete_fact(&self, tenant: &TenantContext, fact_id: Uuid) -> MemquiraResult<()> {
        let deleted_at = Utc::now();
        let result = sqlx::query(
            "UPDATE facts SET deleted_at = $1 WHERE id = $2 AND org_id = $3 AND user_id = $4 AND deleted_at IS NULL",
        )
        .bind(deleted_at)
        .bind(fact_id)
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .execute(&self.pool)
        .await
        .map_err(|error| storage_error("failed to soft delete fact", error))?;

        if result.rows_affected() == 0 {
            return Err(MemquiraError::NotFound(format!(
                "fact not found: {fact_id}"
            )));
        }

        Ok(())
    }

    async fn message_ids_cited_by_deleted_facts(
        &self,
        tenant: &TenantContext,
        message_ids: &[String],
    ) -> MemquiraResult<std::collections::HashSet<String>> {
        if message_ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let rows = sqlx::query(
            "SELECT DISTINCT j.value AS message_id FROM facts f \
             CROSS JOIN LATERAL jsonb_array_elements_text(CASE WHEN jsonb_typeof(f.source_message_ids) = 'array' THEN f.source_message_ids ELSE '[]'::jsonb END) AS j(value) \
             WHERE f.org_id = $1 AND f.user_id = $2 AND f.deleted_at IS NOT NULL \
             AND f.source_message_ids IS NOT NULL AND j.value = ANY($3)",
        )
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .bind(message_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| storage_error("failed to read deleted fact provenance", error))?;
        rows.into_iter()
            .map(|row| {
                row.try_get::<String, _>("message_id")
                    .map_err(|error| storage_error("row message_id", error))
            })
            .collect()
    }

    async fn deleted_fact_times(
        &self,
        tenant: &TenantContext,
        fact_ids: &[Uuid],
    ) -> MemquiraResult<std::collections::HashMap<Uuid, DateTime<Utc>>> {
        if fact_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows = sqlx::query(
            "SELECT id, deleted_at FROM facts              WHERE org_id = $1 AND user_id = $2 AND deleted_at IS NOT NULL AND id = ANY($3)",
        )
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .bind(fact_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| storage_error("failed to read fact deletion times", error))?;
        rows.into_iter()
            .map(|row| {
                let id: Uuid = row
                    .try_get("id")
                    .map_err(|error| storage_error("row id", error))?;
                let deleted_at: DateTime<Utc> = row
                    .try_get("deleted_at")
                    .map_err(|error| storage_error("row deleted_at", error))?;
                Ok((id, deleted_at))
            })
            .collect()
    }

    async fn insert_deleted_fact(
        &self,
        tenant: &TenantContext,
        fact: Fact,
        deleted_at: DateTime<Utc>,
    ) -> MemquiraResult<()> {
        // One statement: the row is never live.
        self.insert_row(tenant, &fact, None, Some(deleted_at))
            .await
            .map(|_| ())
    }

    async fn mark_fact_stated_by_user(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
    ) -> MemquiraResult<()> {
        sqlx::query(
            "UPDATE facts SET source = $1 WHERE id = $2 AND org_id = $3 AND user_id = $4 AND deleted_at IS NULL AND source IN ($5, $6)",
        )
        .bind(memory_source_to_str(MemorySource::UserMessage))
        .bind(fact_id)
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .bind(memory_source_to_str(MemorySource::AssistantMessage))
        .bind(memory_source_to_str(MemorySource::System))
        .execute(&self.pool)
        .await
        .map_err(|error| storage_error("failed to update fact source", error))?;
        Ok(())
    }

    async fn add_fact_source_message_ids(
        &self,
        tenant: &TenantContext,
        fact_id: Uuid,
        message_ids: &[String],
    ) -> MemquiraResult<()> {
        // Compare-and-set on the column, so a concurrent provenance write is retried, not lost.
        for _ in 0..PROVENANCE_WRITE_ATTEMPTS {
            let row = sqlx::query(
                "SELECT source_message_ids FROM facts WHERE id = $1 AND org_id = $2 AND user_id = $3 AND deleted_at IS NULL",
            )
            .bind(fact_id)
            .bind(&tenant.org_id)
            .bind(&tenant.user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| storage_error("failed to read fact provenance", error))?;
            let Some(row) = row else {
                return Ok(());
            };
            let current: Option<serde_json::Value> = row
                .try_get("source_message_ids")
                .map_err(|error| storage_error("row source_message_ids", error))?;
            let existing: Vec<String> = match &current {
                Some(value) => serde_json::from_value(value.clone()).map_err(|error| {
                    MemquiraError::StorageError(format!("invalid source_message_ids: {error}"))
                })?,
                None => Vec::new(),
            };
            let before = existing.len();
            let mut merged = existing;
            for id in message_ids {
                if !merged.contains(id) {
                    merged.push(id.clone());
                }
            }
            if merged.len() == before {
                return Ok(());
            }
            let result = sqlx::query(
                "UPDATE facts SET source_message_ids = $1 WHERE id = $2 AND org_id = $3 AND user_id = $4 AND deleted_at IS NULL AND source_message_ids IS NOT DISTINCT FROM $5",
            )
            .bind(serde_json::Value::from(merged))
            .bind(fact_id)
            .bind(&tenant.org_id)
            .bind(&tenant.user_id)
            .bind(current)
            .execute(&self.pool)
            .await
            .map_err(|error| storage_error("failed to update fact provenance", error))?;
            if result.rows_affected() == 1 {
                return Ok(());
            }
        }
        Err(MemquiraError::Conflict(
            "the memory's provenance changed concurrently; retry the request".to_string(),
        ))
    }

    async fn delete_user_data(&self, tenant: &TenantContext) -> MemquiraResult<()> {
        sqlx::query("DELETE FROM facts WHERE org_id = $1 AND user_id = $2")
            .bind(&tenant.org_id)
            .bind(&tenant.user_id)
            .execute(&self.pool)
            .await
            .map_err(|error| storage_error("failed to delete user data", error))?;

        Ok(())
    }

    async fn delete_facts_older_than(
        &self,
        tenant: &TenantContext,
        cutoff: DateTime<Utc>,
        dry_run: bool,
    ) -> MemquiraResult<RetentionPruneResult> {
        let rows = sqlx::query(
            "SELECT id FROM facts WHERE org_id = $1 AND user_id = $2 AND deleted_at IS NULL AND updated_at < $3",
        )
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| storage_error("failed to list facts for retention", error))?;

        let fact_ids: Vec<Uuid> = rows
            .iter()
            .map(|row| {
                row.try_get("id")
                    .map_err(|error| storage_error("row id", error))
            })
            .collect::<Result<Vec<_>, _>>()?;

        if dry_run {
            return Ok(RetentionPruneResult {
                count: fact_ids.len(),
                fact_ids: Vec::new(),
            });
        }

        if fact_ids.is_empty() {
            return Ok(RetentionPruneResult {
                count: 0,
                fact_ids: Vec::new(),
            });
        }

        let deleted_at = Utc::now();
        let result = sqlx::query(
            "UPDATE facts SET deleted_at = $1 WHERE org_id = $2 AND user_id = $3 AND deleted_at IS NULL AND updated_at < $4",
        )
        .bind(deleted_at)
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .bind(cutoff)
        .execute(&self.pool)
        .await
        .map_err(|error| storage_error("failed to soft delete facts for retention", error))?;

        Ok(RetentionPruneResult {
            count: result.rows_affected() as usize,
            fact_ids,
        })
    }

    async fn count_facts_by_org(&self, org_id: &str) -> MemquiraResult<usize> {
        let row = sqlx::query(
            "SELECT COUNT(*)::bigint AS count FROM facts WHERE org_id = $1 AND deleted_at IS NULL",
        )
        .bind(org_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| storage_error("failed to count facts by org", error))?;

        let count: i64 = row
            .try_get("count")
            .map_err(|error| storage_error("row count", error))?;
        Ok(count as usize)
    }

    async fn count_active_facts_by_org(&self, org_id: &str) -> MemquiraResult<usize> {
        let row = sqlx::query(
            "SELECT COUNT(*)::bigint AS count FROM facts WHERE org_id = $1 AND deleted_at IS NULL \
             AND invalid_at IS NULL AND superseded_at IS NULL",
        )
        .bind(org_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| storage_error("failed to count active facts by org", error))?;

        let count: i64 = row
            .try_get("count")
            .map_err(|error| storage_error("row count", error))?;
        Ok(count as usize)
    }

    async fn count_facts_by_user(&self, tenant: &TenantContext) -> MemquiraResult<usize> {
        let row = sqlx::query(
            "SELECT COUNT(*)::bigint AS count FROM facts WHERE org_id = $1 AND user_id = $2 AND deleted_at IS NULL",
        )
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| storage_error("failed to count facts by user", error))?;

        let count: i64 = row
            .try_get("count")
            .map_err(|error| storage_error("row count", error))?;
        Ok(count as usize)
    }

    async fn count_historical_facts(&self, tenant: &TenantContext) -> MemquiraResult<usize> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM facts WHERE org_id = $1 AND user_id = $2 \
             AND deleted_at IS NULL AND (superseded_at IS NOT NULL OR invalid_at IS NOT NULL)",
        )
        .bind(&tenant.org_id)
        .bind(&tenant.user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| storage_error("failed to count historical facts", error))?;
        Ok(count as usize)
    }

    async fn count_users_by_org(&self, org_id: &str) -> MemquiraResult<usize> {
        let row = sqlx::query(
            "SELECT COUNT(DISTINCT user_id)::bigint AS count FROM facts WHERE org_id = $1 AND deleted_at IS NULL",
        )
        .bind(org_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| storage_error("failed to count users by org", error))?;

        let count: i64 = row
            .try_get("count")
            .map_err(|error| storage_error("row count", error))?;
        Ok(count as usize)
    }

    async fn list_users_by_org(
        &self,
        query: memquira_core::ports::OrgUserListQuery,
    ) -> MemquiraResult<Vec<memquira_core::ports::OrgUserSummary>> {
        use memquira_core::ports::OrgUserSummary;

        use crate::pagination::fetch_limit;

        let fetch = i64::try_from(fetch_limit(query.limit)).map_err(|error| {
            storage_error("org users list limit out of range for postgres", error)
        })?;

        let rows = if let Some(cursor) = &query.cursor {
            sqlx::query(
                r#"
                SELECT user_id, COUNT(*)::bigint AS memory_count, MAX(updated_at) AS last_memory_at
                FROM facts
                WHERE org_id = $1 AND deleted_at IS NULL
                GROUP BY user_id
                HAVING (MAX(updated_at) < $2 OR (MAX(updated_at) = $2 AND user_id < $3))
                ORDER BY MAX(updated_at) DESC, user_id DESC
                LIMIT $4
                "#,
            )
            .bind(&query.org_id)
            .bind(cursor.last_sort_value)
            .bind(cursor.last_sort_value)
            .bind(&cursor.last_id)
            .bind(fetch)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query(
                r#"
                SELECT user_id, COUNT(*)::bigint AS memory_count, MAX(updated_at) AS last_memory_at
                FROM facts
                WHERE org_id = $1 AND deleted_at IS NULL
                GROUP BY user_id
                ORDER BY MAX(updated_at) DESC, user_id DESC
                LIMIT $2
                "#,
            )
            .bind(&query.org_id)
            .bind(fetch)
            .fetch_all(&self.pool)
            .await
        }
        .map_err(|error| storage_error("failed to list users by org", error))?;

        rows.iter()
            .map(|row| {
                let user_id: String = row
                    .try_get("user_id")
                    .map_err(|error| storage_error("row user_id", error))?;
                let memory_count: i64 = row
                    .try_get("memory_count")
                    .map_err(|error| storage_error("row memory_count", error))?;
                let last_memory_at: Option<DateTime<Utc>> = row
                    .try_get("last_memory_at")
                    .map_err(|error| storage_error("row last_memory_at", error))?;

                Ok(OrgUserSummary {
                    user_id,
                    memory_count: memory_count as usize,
                    last_memory_at,
                })
            })
            .collect()
    }
}
