//! Vector search over current facts.
//!
//! A vector point does not say whether its fact was superseded; only the SQL row does. Removing
//! historical hits after a top-k search would let history use up the limit: with enough superseded
//! versions of a statement near the query, current facts would never be read. This search asks the
//! vector store for more until it has the requested number of hits that are not history, or the
//! store returns no more. Without history among the hits it is exactly one search, as before; with
//! it, the next searches grow towards the most that can be needed (the limit plus the user's
//! historical facts), which takes one more search unless the history is large. As complete as the
//! store's own search: an approximate index may still miss a point.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::{Duration, Instant};

use memquira_common::MemquiraResult;
use uuid::Uuid;

use crate::observability::record_stage_duration;
use crate::ports::{FactLifecycle, FactStore, VectorSearchQuery, VectorSearchResult, VectorStore};
use crate::{Fact, TenantContext};

/// A vector hit with the tenant's live row of its fact (`None`: no such row). The caller still
/// decides whether the row backs the hit (`dedup::vector_hit_rejection`).
#[derive(Debug, Clone)]
pub(crate) struct VectorHit {
    pub hit: VectorSearchResult,
    pub fact: Option<Fact>,
}

#[derive(Debug, Default)]
pub(crate) struct VectorHits {
    /// In the store's order, at most the query's limit.
    pub hits: Vec<VectorHit>,
    /// Historical hits that were left out, in the store's order. Empty with
    /// [`FactLifecycle::All`].
    pub history: Vec<Fact>,
}

/// Larger searches start here and grow by [`WIDEN_FACTOR`]: a small history is covered at once, a
/// very large one is not read in full when fewer hits are enough.
const WIDEN_FROM: usize = 1_000;
const WIDEN_FACTOR: usize = 8;

pub(crate) struct VectorFactSearch<'a> {
    pub fact_store: &'a dyn FactStore,
    pub vector_store: &'a dyn VectorStore,
    /// Hits scoring below this are dropped unread, and end the search.
    pub floor: Option<f32>,
    /// `All`, or `Current` to leave history out.
    pub lifecycle: FactLifecycle,
    /// The path to record stage durations under.
    pub stage_path: Option<&'static str>,
}

impl VectorFactSearch<'_> {
    pub(crate) async fn run(&self, query: VectorSearchQuery) -> MemquiraResult<VectorHits> {
        let (mut searching, mut reading) = (Duration::ZERO, Duration::ZERO);
        let found = self.search(query, &mut searching, &mut reading).await?;
        // One sample per request, however many searches it took.
        if let Some(path) = self.stage_path {
            record_stage_duration(path, "fact_vector_search", searching);
            record_stage_duration(path, "fact_sql_fetch", reading);
        }
        Ok(found)
    }

    async fn search(
        &self,
        query: VectorSearchQuery,
        searching: &mut Duration,
        reading: &mut Duration,
    ) -> MemquiraResult<VectorHits> {
        let wanted = query.limit;
        let mut limit = wanted;
        // The most hits that can be needed, once history was met.
        let mut enough: Option<usize> = None;
        let mut rows: HashMap<Uuid, Option<Fact>> = HashMap::new();
        loop {
            let started = Instant::now();
            let mut hits = self
                .vector_store
                .search_vectors(VectorSearchQuery {
                    limit,
                    ..query.clone()
                })
                .await?;
            *searching += started.elapsed();
            let returned = hits.len();
            if let Some(floor) = self.floor {
                hits.retain(|hit| hit.score >= floor);
            }
            // Fewer hits than asked for, or the rest is below the floor: nothing more to find.
            let exhausted = returned < limit || hits.len() < returned;

            let started = Instant::now();
            self.read_rows(&query.tenant, &hits, &mut rows, limit == wanted)
                .await?;
            *reading += started.elapsed();

            let mut found = VectorHits::default();
            for hit in hits {
                let fact = rows.get(&hit.fact_id).cloned().flatten();
                match fact {
                    Some(fact) if self.lifecycle == FactLifecycle::Current && !fact.is_active() => {
                        found.history.push(fact);
                    }
                    fact => found.hits.push(VectorHit { hit, fact }),
                }
            }
            if exhausted || found.history.is_empty() || found.hits.len() >= wanted {
                found.hits.truncate(wanted);
                return Ok(found);
            }
            let enough = match enough {
                Some(enough) => enough,
                None => {
                    let historical = self
                        .fact_store
                        .count_historical_facts(&query.tenant)
                        .await?;
                    *enough.insert(wanted.saturating_add(historical))
                }
            };
            let larger = limit.saturating_mul(WIDEN_FACTOR).max(WIDEN_FROM);
            // Beyond `enough` only points without a current row are left in the way; keep growing.
            limit = if limit < enough {
                larger.min(enough)
            } else {
                larger
            };
        }
    }

    /// Adds the rows of the hits that were not read yet: one read per hit in the usual single
    /// round, batched when history forced a larger one.
    async fn read_rows(
        &self,
        tenant: &TenantContext,
        hits: &[VectorSearchResult],
        rows: &mut HashMap<Uuid, Option<Fact>>,
        first: bool,
    ) -> MemquiraResult<()> {
        if first {
            for hit in hits {
                if let Entry::Vacant(row) = rows.entry(hit.fact_id) {
                    let fact = self.fact_store.get_fact(tenant, hit.fact_id).await?;
                    row.insert(fact.filter(|fact| owned_by(fact, tenant)));
                }
            }
            return Ok(());
        }
        let mut missing: Vec<Uuid> = Vec::new();
        for hit in hits {
            if let Entry::Vacant(row) = rows.entry(hit.fact_id) {
                row.insert(None);
                missing.push(hit.fact_id);
            }
        }
        for fact in self.fact_store.get_facts(tenant, &missing).await? {
            if owned_by(&fact, tenant) {
                rows.insert(fact.id, Some(fact));
            }
        }
        Ok(())
    }
}

fn owned_by(fact: &Fact, tenant: &TenantContext) -> bool {
    fact.org_id == tenant.org_id && fact.user_id == tenant.user_id
}
