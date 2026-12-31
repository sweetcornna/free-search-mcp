//! Search-cache key (`v6`) and TTLs (`SPEC.md` §5; ports of `_key` and
//! `_read_ttl`).

use fsm_core::scopes;
use fsm_core::{
    Config, Freshness, FsmError, SearchResponse, SourceDecl, StoreApi, TransportProfile,
};
use jiff::civil::Date;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

/// Version 6 separates explicit searches from automatically hedged searches
/// and keeps caller-specific source warnings out of shared responses.
pub const KEY_VERSION: u32 = 6;
/// Default TTL of a web search.
pub const WEB_TTL_S: u64 = 6 * 3600;
/// Academic searches (scholarly indexes move slowly).
pub const ACADEMIC_TTL_S: u64 = 12 * 3600;
/// A run on a thinned pool is replayed for an hour at most.
pub const DEGRADED_TTL_S: u64 = 3600;
/// News, software and security records move within hours.
pub const NEWS_TTL_S: u64 = 6 * 3600;

/// Serialize writes for overlapping refreshes of the same cache entry, while
/// allowing independent keys to complete in parallel.
#[derive(Clone, Default)]
pub struct CacheWrites {
    active: Arc<Mutex<ActiveWrites>>,
}

#[derive(Default)]
struct ActiveWrites {
    next_generation: u64,
    pending: BTreeSet<u64>,
    rows: HashMap<Arc<str>, CacheRow>,
}

#[derive(Default)]
struct CacheRow {
    users: usize,
    newest: u64,
    written: Arc<AsyncMutex<u64>>,
}

impl CacheRow {
    fn needed(&self, oldest_pending: Option<u64>) -> bool {
        self.users > 0 || oldest_pending.is_some_and(|oldest| oldest < self.newest)
    }
}

/// One request, including any later updates to its result.
pub struct RowWriter {
    owner: CacheWrites,
    key: Arc<str>,
    generation: u64,
    written: Arc<AsyncMutex<u64>>,
}

/// A lookup whose canonical cache key is only known after resolving aliases.
pub struct PendingWrite {
    owner: CacheWrites,
    generation: u64,
}

impl ActiveWrites {
    fn bind(&mut self, owner: CacheWrites, generation: u64, key: &str) -> RowWriter {
        let key: Arc<str> = key.into();
        let row = self.rows.entry(Arc::clone(&key)).or_default();
        row.users += 1;
        row.newest = row.newest.max(generation);
        RowWriter {
            owner,
            key,
            generation,
            written: Arc::clone(&row.written),
        }
    }
}

impl CacheWrites {
    /// Claim before the first asynchronous lookup. Dropping the last writer
    /// releases the key, even if the request was cancelled or only read a hit.
    pub fn claim_row(&self, key: &str) -> RowWriter {
        let mut active = self.active.lock().expect("cache writes mutex");
        active.next_generation += 1;
        let generation = active.next_generation;
        active.bind(self.clone(), generation, key)
    }

    /// Reserve the original request order while a canonical key is unknown.
    pub fn claim_pending(&self) -> PendingWrite {
        let mut active = self.active.lock().expect("cache writes mutex");
        active.next_generation += 1;
        let generation = active.next_generation;
        active.pending.insert(generation);
        PendingWrite {
            owner: self.clone(),
            generation,
        }
    }
}

impl PendingWrite {
    fn bind(&self, key: &str) -> RowWriter {
        self.owner.active.lock().expect("cache writes mutex").bind(
            self.owner.clone(),
            self.generation,
            key,
        )
    }

    /// Resolve the row after the lookup, retaining the original request order.
    pub async fn write(
        &self,
        key: &str,
        write: impl Future<Output = Result<(), FsmError>>,
    ) -> Result<(), FsmError> {
        self.bind(key).write(write).await
    }

    /// A redirect changes both the requested URL and its target in one
    /// transaction. Acquire both rows in a stable order, including for B -> A.
    pub async fn write_pair(
        &self,
        requested: &str,
        target: &str,
        write: impl Future<Output = Result<(), FsmError>>,
    ) -> Result<(), FsmError> {
        if requested == target {
            return self.write(target, write).await;
        }
        let first = self.bind(requested.min(target));
        let second = self.bind(requested.max(target));
        let mut left = first.written.lock().await;
        let mut right = second.written.lock().await;
        write_current(self.generation, [&mut *left, &mut *right], write).await
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        let mut active = self.owner.active.lock().expect("cache writes mutex");
        let oldest = active.pending.first() == Some(&self.generation);
        active.pending.remove(&self.generation);
        if oldest {
            let next = active.pending.first().copied();
            active.rows.retain(|_, row| row.needed(next));
        }
    }
}

impl Drop for RowWriter {
    fn drop(&mut self) {
        let mut active = self.owner.active.lock().expect("cache writes mutex");
        let oldest = active.pending.first().copied();
        let row = active.rows.get_mut(&self.key).expect("claimed cache row");
        row.users -= 1;
        if !row.needed(oldest) {
            active.rows.remove(&self.key);
        }
    }
}

async fn write_current<const N: usize>(
    generation: u64,
    mut rows: [&mut u64; N],
    write: impl Future<Output = Result<(), FsmError>>,
) -> Result<(), FsmError> {
    if rows.iter().any(|row| **row > generation) {
        return Ok(());
    }
    // A cancelled future may have already queued its write in SQLite.
    // Keep its generation unless the store explicitly reports failure.
    let previous = rows
        .each_mut()
        .map(|row| std::mem::replace(*row, generation));
    let result = write.await;
    if result.is_err() {
        for (row, old) in rows.into_iter().zip(previous) {
            *row = old;
        }
    }
    result
}

impl RowWriter {
    /// An older response cannot replace a newer refresh. Hold the per-key
    /// lock across both the generation check and the actual store operation.
    pub async fn write(
        &self,
        write: impl Future<Output = Result<(), FsmError>>,
    ) -> Result<(), FsmError> {
        let mut written = self.written.lock().await;
        write_current(self.generation, [&mut *written], write).await
    }

    /// The exact key for which this write was claimed.
    pub fn key(&self) -> &str {
        &self.key
    }

    pub(crate) async fn superseded(&self) -> bool {
        *self.written.lock().await > self.generation
    }

    pub(crate) async fn put(
        &self,
        store: &dyn StoreApi,
        resp: &SearchResponse,
        ttl: u64,
    ) -> Result<(), FsmError> {
        self.write(store.search_cache_put(self.key(), resp, ttl))
            .await
    }
}

/// Wire spelling of a freshness value.
pub fn freshness_str(f: Freshness) -> &'static str {
    match f {
        Freshness::Day => "day",
        Freshness::Week => "week",
        Freshness::Month => "month",
        _ => "year",
    }
}

/// What the key is computed from.
#[derive(Debug, Clone, Copy)]
pub struct KeyParts<'a> {
    pub query: &'a str,
    /// Canonical scope id.
    pub scope: &'a str,
    /// The nominal pool (or the named sources).
    pub sources: &'a [String],
    pub freshness: Option<Freshness>,
    pub domains: &'a [String],
    pub lang: Option<&'a str>,
    pub limit: u32,
}

/// Hash the effective source set, query and result-affecting settings. Instance
/// settings participate only when the request names that provider.
pub fn cache_key(p: &KeyParts<'_>, cfg: &Config) -> String {
    cache_key_on(p, cfg, jiff::ZonedDateTime::now().date())
}

pub(crate) fn cache_key_on(p: &KeyParts<'_>, cfg: &Config, today: Date) -> String {
    let mut sources: Vec<&str> = p.sources.iter().map(String::as_str).collect();
    sources.sort_unstable();
    sources.dedup();
    let mut domains: Vec<String> = p
        .domains
        .iter()
        .map(|d| d.trim().to_ascii_lowercase())
        .filter(|d| !d.is_empty())
        .collect();
    domains.sort_unstable();
    domains.dedup();
    let mut v = json!({
        "v": KEY_VERSION,
        "q": p.query,
        "scope": p.scope,
        "sources": sources,
        "freshness": p.freshness.map(freshness_str),
        "domains": domains,
        "lang": p.lang,
        "limit": p.limit,
        "region": cfg.region,
        "safesearch": cfg.safesearch.as_str(),
        "accept_language": cfg.accept_language,
        "coherence_guard": cfg.coherence_guard_enabled,
        "per_engine": cfg.max_results_per_engine,
    });
    if p.freshness.is_some() {
        // Freshness predicates use local calendar days, including at midnight.
        v["today"] = json!(today.to_string());
    }
    for (id, endpoint) in [
        ("searxng", &cfg.searxng_base_url),
        ("degoog", &cfg.degoog_base_url),
    ] {
        if sources.contains(&id) {
            v[id] = json!(endpoint);
        }
    }
    let canon = fsm_core::fixture::canonical_json(&v);
    hex::encode(Sha256::digest(canon.as_bytes()))
}

/// Cap of a freshness request (`_FRESHNESS_CACHE_TTL`).
pub fn freshness_ttl(f: Option<Freshness>) -> Option<u64> {
    match f? {
        Freshness::Day => Some(3600),
        Freshness::Week => Some(6 * 3600),
        Freshness::Month => Some(24 * 3600),
        _ => None,
    }
}

/// Cap of the scope token as the caller wrote it (synonyms such as
/// `weather` resolve to `reference`, so the raw token is consulted first).
pub fn token_ttl(token: &str) -> Option<u64> {
    let t = token.trim().to_ascii_lowercase();
    match t.as_str() {
        "weather" | "finance.fx" => return Some(3600),
        "calendar.clock" | "worldclock" => return Some(0),
        _ => {}
    }
    scope_ttl(scopes::resolve(&t)?.id)
}

fn scope_ttl(scope: &str) -> Option<u64> {
    match scopes::root(scope) {
        "news" | "code" | "security" => Some(NEWS_TTL_S),
        _ => None,
    }
}

/// Cap a participating source imposes: local computation is never cached,
/// a declared `cache_ttl_s` caps, and so do its scopes.
pub fn source_ttl(decl: &SourceDecl) -> Option<u64> {
    if decl.transport == TransportProfile::Local {
        return Some(0);
    }
    let declared = (decl.limits.cache_ttl_s > 0).then_some(decl.limits.cache_ttl_s);
    let by_scope = decl.scopes.iter().filter_map(|s| scope_ttl(s)).min();
    [declared, by_scope].into_iter().flatten().min()
}

/// The TTL of this search: the tightest of the configured cache TTL, the
/// scope's default (6 h, academic 12 h), freshness, the scope token and every
/// participating source; one hour when degraded. `0` = do not cache.
pub fn ttl(
    token: &str,
    scope: &str,
    freshness: Option<Freshness>,
    decls: &[&SourceDecl],
    degraded: bool,
    cfg: &Config,
) -> u64 {
    let base = if scopes::root(scope) == "academic" {
        ACADEMIC_TTL_S
    } else {
        WEB_TTL_S
    };
    let mut caps = vec![cfg.cache_ttl_s, base];
    caps.extend(freshness_ttl(freshness));
    caps.extend(token_ttl(token));
    caps.extend(decls.iter().filter_map(|d| source_ttl(d)));
    if degraded {
        caps.push(DEGRADED_TTL_S);
    }
    caps.into_iter().min().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsm_core::SourceLimits;

    fn cfg() -> Config {
        Config::defaults_without_home()
    }

    fn parts<'a>(q: &'a str, sources: &'a [String], domains: &'a [String]) -> KeyParts<'a> {
        KeyParts {
            query: q,
            scope: "web",
            sources,
            freshness: None,
            domains,
            lang: None,
            limit: 10,
        }
    }

    #[test]
    fn the_key_ignores_source_order_and_duplicates_but_not_content() {
        let c = cfg();
        let a = cache_key(
            &parts("rust", &["bing".into(), "duckduckgo".into()], &[]),
            &c,
        );
        let b = cache_key(
            &parts(
                "rust",
                &["duckduckgo".into(), "bing".into(), "bing".into()],
                &[],
            ),
            &c,
        );
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
        let d1 = cache_key(&parts("rust", &[], &["a.com".into(), "-b.com".into()]), &c);
        let d2 = cache_key(&parts("rust", &[], &["-B.com".into(), "a.com".into()]), &c);
        assert_eq!(d1, d2);
        assert_ne!(
            a,
            cache_key(
                &parts("rust lang", &["bing".into(), "duckduckgo".into()], &[]),
                &c
            )
        );
        let mut p = parts("rust", &[], &[]);
        let base = cache_key(&p, &c);
        p.limit = 5;
        assert_ne!(base, cache_key(&p, &c));
        p.limit = 10;
        p.scope = "code";
        assert_ne!(base, cache_key(&p, &c));
        p.scope = "web";
        p.freshness = Some(Freshness::Day);
        assert_ne!(base, cache_key(&p, &c));
        p.freshness = None;
        p.lang = Some("zh");
        assert_ne!(base, cache_key(&p, &c));
    }

    #[test]
    fn region_safesearch_and_accept_language_are_in_the_key() {
        // A server restarted with another region must not replay old answers.
        let mut c = cfg();
        let p = parts("rust", &[], &[]);
        let base = cache_key(&p, &c);
        c.region = "jp-ja".into();
        assert_ne!(base, cache_key(&p, &c));
        let mut c = cfg();
        c.accept_language = "de-DE".into();
        assert_ne!(base, cache_key(&p, &c));
    }

    #[test]
    fn ttls_follow_the_spec_table() {
        let c = cfg();
        assert_eq!(ttl("web", "web", None, &[], false, &c), 6 * 3600);
        assert_eq!(
            ttl("web", "web", Some(Freshness::Day), &[], false, &c),
            3600
        );
        assert_eq!(
            ttl("web", "web", Some(Freshness::Week), &[], false, &c),
            6 * 3600
        );
        assert_eq!(
            ttl("web", "web", Some(Freshness::Month), &[], false, &c),
            6 * 3600
        );
        assert_eq!(ttl("news", "news", None, &[], false, &c), 6 * 3600);
        assert_eq!(ttl("weather", "reference", None, &[], false, &c), 3600);
        assert_eq!(ttl("finance.fx", "finance", None, &[], false, &c), 3600);
        assert_eq!(
            ttl("software.python", "code", None, &[], false, &c),
            6 * 3600
        );
        assert_eq!(ttl("calendar.clock", "reference", None, &[], false, &c), 0);
        assert_eq!(ttl("web", "web", None, &[], true, &c), 3600);
        assert_eq!(ttl("academic", "academic", None, &[], false, &c), 12 * 3600);
        let mut small = cfg();
        small.cache_ttl_s = 60;
        assert_eq!(ttl("web", "web", None, &[], false, &small), 60);
    }

    #[test]
    fn participating_sources_cap_the_ttl() {
        let c = cfg();
        let mut clock = SourceDecl::new("worldclock", "World clock", "local time");
        clock.transport = TransportProfile::Local;
        assert_eq!(ttl("web", "web", None, &[&clock], false, &c), 0);
        let mut fx = SourceDecl::new("frankfurter", "FX", "rates");
        fx.limits = SourceLimits::new(1.0, 1, 1, 0, 1800);
        assert_eq!(ttl("web", "web", None, &[&fx], false, &c), 1800);
        let pypi = SourceDecl::new("pypi", "PyPI", "packages").with_scopes(&["code"]);
        assert_eq!(source_ttl(&pypi), Some(6 * 3600));
    }
}
