//! `fsm-catalog` — zero-network catalog search over registered sources, protocol adapters,
//! and the `exec` host API (`SPEC.md` §4, owner: lane `W2c`).
//!
//! Combines Okapi BM25 (`bm25` 2.3) with Snowball English stemming, CJK bigrams, ~90 EN/ZH
//! domain synonym groups, ID/name/alias exact & prefix boosting, and `rapidfuzz` typo recovery.

mod index;
mod synonyms;
mod tokenizer;

use crate::index::CatalogIndex;
use fsm_core::{CatalogDetail, CatalogHit, CatalogQuery, FsmError, HostFn, Registry, StoreApi};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// Catalog index over the registry and the host API table (delegated to by
/// `fsm-server`'s `SourcesApi`).
pub struct CatalogService {
    reg: Arc<Registry>,
    host_api: &'static [HostFn],
    store: Arc<dyn StoreApi>,
    index: Arc<OnceLock<CatalogIndex>>,
}

impl CatalogService {
    pub fn new(reg: Arc<Registry>, host_api: &'static [HostFn], store: Arc<dyn StoreApi>) -> Self {
        Self {
            reg,
            host_api,
            store,
            index: Arc::default(),
        }
    }

    // Indexing and edit-distance comparisons must not block the async runtime.
    // Keep the shared build even when the caller that started it is cancelled.
    async fn with_index<T: Send + 'static>(
        &self,
        f: impl FnOnce(&CatalogIndex, &Registry) -> T + Send + 'static,
    ) -> Result<T, FsmError> {
        let reg = Arc::clone(&self.reg);
        let host_api = self.host_api;
        let index = Arc::clone(&self.index);
        tokio::task::spawn_blocking(move || {
            let catalog = index.get_or_init(|| CatalogIndex::build(&reg, host_api));
            f(catalog, &reg)
        })
        .await
        .map_err(|e| FsmError::internal("catalog", e.to_string()))
    }

    async fn apply_health(&self, hits: &mut [CatalogHit]) {
        // Empty results, protocols and host APIs have no circuit breaker.
        if !hits.iter().any(|hit| hit.kind == "source") {
            return;
        }
        let records = match self.store.health_load_all().await {
            Ok(records) => records,
            Err(e) => {
                tracing::warn!(error = %e, "catalog health store load failed; defaulting to healthy");
                return;
            }
        };
        let health: HashMap<_, _> = records
            .into_iter()
            .map(|r| (r.source_id, r.state))
            .collect();
        for hit in hits.iter_mut().filter(|hit| hit.kind == "source") {
            // Operation details have a fully qualified canonical source.op ID.
            let id = hit.id.split_once('.').map_or(hit.id.as_str(), |(id, _)| id);
            if let Some(state) = health.get(id).filter(|s| !s.trim().is_empty()) {
                hit.health.clone_from(state);
            }
        }
    }

    pub async fn search(&self, q: CatalogQuery) -> Result<Vec<CatalogHit>, FsmError> {
        let mut hits = self.with_index(move |index, _| index.search(&q)).await?;
        self.apply_health(&mut hits).await;
        Ok(hits)
    }

    pub async fn describe(&self, id: &str) -> Result<CatalogDetail, FsmError> {
        let id = id.to_owned();
        let mut detail = self
            .with_index(move |index, reg| index.describe(&id, reg))
            .await??;
        self.apply_health(std::slice::from_mut(&mut detail.hit))
            .await;
        Ok(detail)
    }

    /// Number of host functions exposed in the catalog.
    pub fn host_api_len(&self) -> usize {
        self.host_api.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synonyms::SynonymMap;
    use crate::tokenizer::CatalogTokenizer;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn catalog_service_is_send_and_sync() {
        assert_send_sync::<CatalogService>();
    }

    #[test]
    fn synonym_table_has_at_least_80_groups() {
        let tok = CatalogTokenizer::new();
        let map = SynonymMap::build(&tok);
        assert!(
            map.group_count() >= 80,
            "expected >= 80 synonym groups, got {}",
            map.group_count()
        );
        let zh_journal = map.expand("期刊");
        assert!(zh_journal.iter().any(|t| t == "journal"), "{zh_journal:?}");
        let seismic = map.expand("seismic");
        assert!(seismic.iter().any(|t| t == "earthquak"), "{seismic:?}");
    }
}
