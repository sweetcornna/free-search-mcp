//! Source pool selection and the deadline-bounded fan-out (SPEC.md §6
//! "Keyless Pool & Enrichment Budget").
//!
//! * Default keyless pool: exactly [`DEFAULT_POOL`], by id (never by scope:
//!   CORE declares `academic` too and must not join without a key).
//! * Keyed joiners ([`KEYED_POOL`]): OpenAlex, Semantic Scholar and CORE
//!   search join only when their key is configured.
//! * Sub-scopes add specialists ([`SUBSCOPE_SOURCES`], RRF weight 2.0);
//!   sub-scopes without an entry add up to three registered sources of that
//!   scope that can search.
//! * An explicit `sources` list replaces the pool.
//!
//! Every source is called with op `search` and only the parameters that op
//! declares. `SrcCx.api_key` is filled here because this
//! path bypasses the dispatcher. The fan-out returns at the 2.5 s soft
//! deadline once any source has a matching result, at the 6 s hard
//! deadline (or the caller's deadline) otherwise; stragglers are dropped.

use fsm_core::scopes::{self, ScopeDef};
use fsm_core::{
    AuthMode, Availability, CallCx, Capability, Config, FsmError, Hit, HitKind, PoolRole, Registry,
    ScholarQuery, ScholarlyWork, Source, SrcCx, SrcOutput,
};
use fsm_search::filters::{Filters, age_in_days, freshness_max_days};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// The keyless default pool (W2a seeds).
pub const DEFAULT_POOL: [&str; 4] = ["arxiv", "crossref", "openaire", "europepmc"];

/// Sources that join the pool only with a key: (source ids tried, key env vars).
pub const KEYED_POOL: [(&[&str], &[&str]); 3] = [
    (&["openalex"], &crate::lookup::OPENALEX_KEY_ENVS),
    (&["semanticscholar", "s2"], &crate::lookup::S2_KEY_ENVS),
    (&["core_ac", "core"], &["SEARCH_MCP_CORE_API_KEY"]),
];

/// Specialists a sub-scope adds (SPEC.md §6).
pub const SUBSCOPE_SOURCES: [(&str, &[&str]); 7] = [
    ("academic.cs", &["dblp", "openreview"]),
    // No biorxiv: its API has no keyword search (lookup / fulltext only);
    // Europe PMC already indexes bioRxiv / medRxiv preprints.
    ("academic.biomed", &["pubmed", "clinicaltrials"]),
    ("academic.trial", &["clinicaltrials", "pubmed"]),
    ("academic.math", &["zbmath"]),
    ("academic.physics", &["inspire"]),
    ("academic.openaccess", &["doaj"]),
    ("dataset", &["datacite", "zenodo"]),
];

/// RRF weight of a sub-scope specialist (the web kernel's native-scope weight).
pub const SUBSCOPE_WEIGHT: f64 = 2.0;

const CORE_IDS: [&str; 2] = ["core_ac", "core"];

/// One source to call.
#[derive(Clone)]
pub(crate) struct PoolMember {
    pub src: Arc<dyn Source>,
    pub weight: f64,
}

impl PoolMember {
    pub(crate) fn id(&self) -> &str {
        &self.src.decl().id
    }
}

fn env_value<'c>(cfg: &'c Config, env: &str) -> Option<&'c str> {
    cfg.api_keys
        .get(env)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
}

fn has_key(cfg: &Config, envs: &[&str]) -> bool {
    envs.iter().any(|e| env_value(cfg, e).is_some())
}

/// The key a source should be called with: its declared env var(s) (all
/// set, comma-joined for OAuth2 pairs), else the [`KEYED_POOL`] alias for
/// its id (`SEARCH_MCP_S2_API_KEY` for `semanticscholar`).
pub(crate) fn resolve_source_key(cfg: &Config, src: &dyn Source) -> Option<String> {
    let decl = src.decl();
    let envs = decl.key_envs();
    if !envs.is_empty() {
        let vals: Option<Vec<&str>> = envs.iter().map(|e| env_value(cfg, e)).collect();
        if let Some(v) = vals {
            return Some(v.join(","));
        }
    }
    KEYED_POOL
        .iter()
        .find(|(ids, _)| ids.contains(&decl.id.as_str()))
        .and_then(|(_, aliases)| aliases.iter().find_map(|e| env_value(cfg, e)))
        .map(str::to_owned)
}

/// Keyless-capable sources that may only be AUTO-routed with a key
/// (`auth.mode = "optional"` + `route_requires_key`: OpenAlex, S2, CORE,
/// Google Books, ...), and CORE whatever its manifest says.
fn needs_key_to_route(cfg: &Config, src: &dyn Source) -> bool {
    let d = src.decl();
    let declared = matches!(
        d.auth,
        AuthMode::OptionalKey {
            route_requires_key: true,
            ..
        }
    );
    (declared || CORE_IDS.contains(&d.id.as_str())) && resolve_source_key(cfg, src).is_none()
}

/// Resolve a `subscope` ("cs", "academic.cs", "ai", "oa", "data", ...).
pub(crate) fn resolve_subscope(raw: &str) -> Option<&'static ScopeDef> {
    let s = raw.trim().to_ascii_lowercase();
    let ok = |d: &&'static ScopeDef| d.id == "dataset" || scopes::root(d.id) == "academic";
    scopes::resolve(&s)
        .filter(ok)
        .or_else(|| scopes::resolve(&format!("academic.{s}")).filter(ok))
}

/// `None` for no subscope, the scope for a known one, `InvalidInput`
/// (listing the valid ones) otherwise.
pub(crate) fn checked_subscope(raw: Option<&str>) -> Result<Option<&'static ScopeDef>, FsmError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(r) => resolve_subscope(r).map(Some).ok_or_else(|| {
            FsmError::invalid(format!(
                "unknown subscope '{r}'; use one of: {}",
                valid_subscopes()
            ))
        }),
    }
}

fn valid_subscopes() -> String {
    let mut v: Vec<&str> = scopes::children("academic")
        .map(|d| d.id.trim_start_matches("academic."))
        .collect();
    v.push("data");
    v.join(", ")
}

fn can_search(src: &dyn Source) -> bool {
    let d = src.decl();
    d.ops.is_empty() || d.op("search").is_some()
}

/// Pick the sources for `q`. Returns the members and diagnostics.
pub(crate) fn select(
    reg: &Registry,
    cfg: &Config,
    q: &ScholarQuery,
) -> Result<(Vec<PoolMember>, Vec<String>), FsmError> {
    let mut notes = Vec::new();
    let mut out: Vec<PoolMember> = Vec::new();
    let mut seen = HashSet::new();
    // Returns whether the source was added.
    let mut push =
        |out: &mut Vec<PoolMember>, notes: &mut Vec<String>, src: Arc<dyn Source>, w: f64| {
            let id = &src.decl().id;
            if !seen.insert(id.clone()) {
                return false;
            }
            match src.availability(cfg) {
                Availability::Available => {}
                Availability::NeedsKey { env } => {
                    notes.push(format!("{id}: skipped, needs {env}"));
                    return false;
                }
                Availability::Disabled(why) => {
                    notes.push(format!("{id}: skipped, disabled ({why})"));
                    return false;
                }
                _ => {
                    notes.push(format!("{id}: skipped, unavailable"));
                    return false;
                }
            }
            if !can_search(src.as_ref()) {
                notes.push(format!("{id}: skipped, it has no search op"));
                return false;
            }
            out.push(PoolMember { src, weight: w });
            true
        };

    if let Some(ids) = q.sources.as_ref().filter(|v| !v.is_empty()) {
        let mut unknown = Vec::new();
        for id in ids {
            match reg.find_source(id) {
                Ok(Some(src)) => {
                    push(&mut out, &mut notes, src, 1.0);
                }
                Ok(None) => unknown.push(id.trim().to_lowercase()),
                Err(FsmError::InvalidInput(message)) => notes.push(message),
                Err(e) => return Err(e),
            }
        }
        if !unknown.is_empty() {
            notes.push(format!(
                "unknown source(s) {}; find scholarly sources with catalog.search(\"papers\")",
                unknown.join(", ")
            ));
        }
        if out.is_empty() {
            return Err(FsmError::invalid(format!(
                "none of the requested sources can search right now ({})",
                notes.join("; ")
            )));
        }
        return Ok((out, notes));
    }

    for id in DEFAULT_POOL {
        match reg.get(id) {
            Some(src) => {
                push(&mut out, &mut notes, src, 1.0);
            }
            None => notes.push(format!("{id}: not registered")),
        }
    }
    for (ids, envs) in KEYED_POOL {
        if has_key(cfg, envs)
            && let Some(src) = ids.iter().find_map(|id| reg.get(id))
        {
            push(&mut out, &mut notes, src, 1.0);
        }
    }
    if let Some(def) = checked_subscope(q.subscope.as_deref())? {
        if let Some((_, ids)) = SUBSCOPE_SOURCES.iter().find(|(s, _)| *s == def.id) {
            for id in *ids {
                if let Some(src) = reg.get(id) {
                    if needs_key_to_route(cfg, src.as_ref()) {
                        notes.push(format!("{id}: skipped, routes only with its key"));
                        continue;
                    }
                    push(&mut out, &mut notes, src, SUBSCOPE_WEIGHT);
                }
            }
        } else if def.id != "academic" {
            // Up to three more sources of that scope that can search and
            // may be auto-routed; only sources actually added count.
            let mut added = 0usize;
            for src in reg.by_scope(def.id) {
                if added >= 3 {
                    break;
                }
                let d = src.decl();
                if d.pool_role == PoolRole::Explicit
                    || needs_key_to_route(cfg, src.as_ref())
                    || !(d.has_cap(Capability::Search) || d.op("search").is_some())
                {
                    continue;
                }
                if push(&mut out, &mut notes, src, SUBSCOPE_WEIGHT) {
                    added += 1;
                }
            }
        }
    }
    if out.is_empty() {
        return Err(FsmError::invalid(format!(
            "no scholarly source is available ({})",
            notes.join("; ")
        )));
    }
    Ok((out, notes))
}

/// The parameters a source's `search` op declares, filled from the query.
fn params_for(src: &dyn Source, query: &str, limit: u32, scx: &SrcCx) -> Value {
    let mut p = Map::new();
    let op = src.decl().op("search");
    if op.is_none_or(|o| o.params.is_empty() || o.param("query").is_some()) {
        p.insert("query".into(), Value::from(query));
    }
    if let Some(limit) = src.decl().result_limit("search", limit) {
        p.insert("limit".into(), Value::from(limit));
    }
    if let Some(lang) = scx.lang.as_deref()
        && let Some(param) = op.and_then(|op| op.param("lang"))
        && let Some(tag) =
            fsm_search::locale::source_language(&src.decl().id, lang, param.enum_values.as_deref())
    {
        p.insert("lang".into(), Value::from(tag));
    }
    if let Some(freshness) = scx.freshness.map(fsm_search::cache::freshness_str)
        && let Some(param) = op.and_then(|op| op.param("freshness"))
        && param
            .enum_values
            .as_ref()
            .is_none_or(|values| values.iter().any(|value| value == freshness))
    {
        p.insert("freshness".into(), Value::from(freshness));
    }
    Value::Object(p)
}

/// Academic sources expose structured dates. An unknown date is kept, and
/// an incomplete date is measured from the end of the known month or year.
pub(crate) struct WorkFilters {
    domains: Filters,
    window: Option<(jiff::civil::Date, f64)>,
}

impl WorkFilters {
    pub(crate) fn new(q: &ScholarQuery, now: i64) -> Self {
        let window = q.freshness.and_then(|f| {
            let time = jiff::Timestamp::from_second(now).ok()?;
            let today = jiff::tz::TimeZone::UTC.to_datetime(time).date();
            Some((today, freshness_max_days(f)))
        });
        Self {
            domains: Filters::new(q.domains.as_deref().unwrap_or_default(), q.freshness),
            window,
        }
    }

    pub(crate) fn allows(&self, w: &ScholarlyWork) -> bool {
        if !self.domains.allows_url(&w.url) {
            return false;
        }
        let Some((today, days)) = self.window else {
            return true;
        };
        w.published_date
            .as_deref()
            .and_then(|date| age_in_days(date, today))
            .or_else(|| {
                w.year
                    .and_then(|year| age_in_days(&year.to_string(), today))
            })
            .is_none_or(|age| age <= days)
    }
}

/// The works in a source's output (hits and records are converted).
pub(crate) fn works_of(out: SrcOutput, id: &str) -> Vec<ScholarlyWork> {
    let tag = |mut w: ScholarlyWork| {
        w = crate::merge::prepare(w, Some(id));
        (!w.title.is_empty()).then_some(w)
    };
    match out {
        SrcOutput::Works(ws) => ws.into_iter().filter_map(tag).collect(),
        SrcOutput::Records { items, hits, .. } => {
            // A manifest can omit either projection for an item. Match by
            // URL, never by position, and prefer a complete work over its hit.
            let hits = hits.unwrap_or_default();
            let mut works = Vec::with_capacity(items.len());
            let mut full = HashSet::<&str>::new();
            let mut records = HashMap::new();
            for item in &items {
                let url = item
                    .get("url")
                    .and_then(Value::as_str)
                    .filter(|u| !u.is_empty());
                if item.get("ids").is_some()
                    && let Ok(w) = ScholarlyWork::deserialize(item)
                    && let Some(w) = tag(w)
                {
                    full.extend(url);
                    works.push(w);
                } else if hits.is_empty() {
                    if let Some(h) = Hit::from_record(item, id, HitKind::Record)
                        && let Some(w) = tag(hit_work(h, id, Some(item)))
                    {
                        works.push(w);
                    }
                } else if let Some(url) = url {
                    records.insert(url, item);
                }
            }
            works.extend(hits.into_iter().filter_map(|h| {
                if full.contains(h.url.as_str()) {
                    return None;
                }
                let record = records.get(h.url.as_str()).copied();
                tag(hit_work(h, id, record))
            }));
            works
        }
        SrcOutput::Hits(hits) => hits
            .into_iter()
            .filter_map(|h| tag(hit_work(h, id, None)))
            .collect(),
        _ => Vec::new(),
    }
}

fn record_type(item: &Value) -> Option<&str> {
    [
        "workType",
        "type",
        "mediatype",
        "mediaType",
        "objectType",
        "entity",
    ]
    .into_iter()
    .filter_map(|k| item.get(k).and_then(Value::as_str))
    .map(str::trim)
    .find(|t| !t.is_empty())
}

// Only these search operations have a known, single record kind. A source
// with the book or dataset capability can also return images or species.
fn search_record_type(id: &str) -> &'static str {
    match id {
        "arxiv" => "preprint",
        "f1000_research" | "wellcome_open_research" => "article",
        "crossref_journals" => "journal",
        "crossref_funders" => "funder",
        "cordis" | "openaire_projects" | "worldbank_projects" | "nci_gdc" => "project",
        "arc_grants_au" | "nih_reporter" | "nsf_awards" | "nwo_grants_nl" | "snf_grants_ch"
        | "ukri" => "grant",
        "grants_gov_us" => "funding-opportunity",
        "clinicaltrials" | "isrctn_trials" => "clinical-trial",
        "hf_spaces" => "application",
        "rsd_software" => "software",
        "huggingface" | "obis" | "uci_ml" | "kaggle_datasets" | "openml_benchmarks" => "dataset",
        "re3data" => "repository",
        "orcid" => "author",
        "ror" => "organization",
        "gutendex" => "book",
        "tib_av_portal" => "video",
        _ => "record",
    }
}

fn hit_work(h: Hit, id: &str, record: Option<&Value>) -> ScholarlyWork {
    let mut w = ScholarlyWork::new(h.title, h.url);
    w.published_date = h.date;
    w.work_type = record
        .and_then(record_type)
        .or_else(|| h.extra.as_ref().and_then(record_type))
        .unwrap_or_else(|| search_record_type(id))
        .to_owned();
    if w.work_type == "article" {
        w.ids.doi = record
            .and_then(|r| r.get("doi"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if !h.snippet.trim().is_empty() {
        w.abstract_text = Some(h.snippet);
    }
    w
}

/// What the fan-out produced.
pub(crate) struct FanOut {
    pub lists: Vec<SourceList>,
    pub notes: Vec<String>,
    /// Sources that answered HTTP 429: `(id, upstream_certain)`.
    /// A local wait on a shared bucket only suppresses this call's enrichment.
    pub rate_limited: Vec<(String, bool)>,
    /// Every member answered (no error, no timeout, nobody cut off).
    pub complete: bool,
}

/// One source's answer.
pub(crate) struct SourceList {
    pub id: String,
    pub weight: f64,
    pub works: Vec<ScholarlyWork>,
}

/// Fan-out timing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Deadlines {
    pub soft: Duration,
    pub hard: Duration,
}

/// Call every member concurrently under the deadlines.
pub(crate) async fn fan_out(
    members: &[PoolMember],
    q: &ScholarQuery,
    per_source: u32,
    cfg: &Config,
    cx: &CallCx,
    d: Deadlines,
    filters: &WorkFilters,
) -> Result<FanOut, FsmError> {
    let start = tokio::time::Instant::now();
    let hard = d.hard.min(cx.remaining());
    let soft_at = start + d.soft.min(hard);
    let hard_at = start + hard;
    let cancel = cx.cancel.child_token();
    let mut pending: Vec<String> = members.iter().map(|m| m.id().to_owned()).collect();
    let mut futs = FuturesUnordered::new();
    // Cancel child requests before dropping their futures, even if the
    // caller stops waiting while this fan-out is still pending.
    let _cancel_on_drop = cancel.clone().drop_guard();
    let query = q.query.trim();
    let lang = q
        .lang
        .clone()
        .or_else(|| fsm_search::locale::query_language(query));
    for m in members {
        let decl = m.src.decl();
        let per_src = Duration::from_millis(decl.limits.timeout_ms)
            .min(hard)
            .max(Duration::from_millis(1));
        let timeout = if decl.limits.timeout_ms == 0 {
            hard
        } else {
            per_src
        };
        let mut scx = SrcCx::from_config(cfg, cancel.child_token(), timeout);
        scx.api_key = resolve_source_key(cfg, m.src.as_ref());
        scx.lang.clone_from(&lang);
        scx.freshness = q.freshness;
        scx.domains = q.domains.clone().unwrap_or_default();
        let params = params_for(m.src.as_ref(), query, per_source, &scx);
        let src = Arc::clone(&m.src);
        let (id, weight, rps) = (decl.id.clone(), m.weight, decl.limits.rps);
        futs.push(async move {
            let r = tokio::time::timeout(timeout, src.call("search", params, &scx)).await;
            let upstream = scx.upstream_rate_limit.get().copied().unwrap_or_else(|| {
                // Native and third-party sources can omit the origin. Preserve
                // their old behavior when one token interval can fill the budget.
                !matches!(
                    r,
                    Ok(Err(FsmError::RateLimited {
                        retry_after_s: Some(_),
                        ..
                    }))
                ) || (rps > 0.0 && timeout.as_secs_f64() > 2.0 / rps)
            });
            (id, weight, timeout, upstream, r)
        });
    }
    let mut lists: Vec<SourceList> = Vec::new();
    let mut notes = Vec::new();
    let mut rate_limited = Vec::new();
    let mut failed = false;
    let mut soft_passed = false;
    let mut has_match = false;
    loop {
        tokio::select! {
            biased;
            () = cx.cancel.cancelled() => return Err(FsmError::Timeout(0)),
            next = futs.next() => {
                let Some((id, weight, timeout, upstream, r)) = next else { break };
                pending.retain(|p| *p != id);
                match r {
                    Ok(Ok(out)) => {
                        let mut works = works_of(out, &id);
                        let before = works.len();
                        works.retain(|work| filters.allows(work));
                        if works.len() < before {
                            notes.push(format!("{id}: {} result(s) outside the requested domains or freshness window were dropped", before - works.len()));
                        }
                        // A missing year or OA link may be filled by another
                        // source. Keep those works for merging, but only end
                        // the wait early for an already usable result.
                        has_match = has_match || works.iter().any(|w| crate::passes_filters(w, q));
                        lists.push(SourceList { id, weight, works });
                    }
                    Ok(Err(e)) => {
                        failed = true;
                        match &e {
                            FsmError::RateLimited { .. } => {
                                rate_limited.push((id.clone(), upstream));
                            }
                            FsmError::Upstream { status: Some(429), .. } => {
                                rate_limited.push((id.clone(), true));
                            }
                            _ => {}
                        }
                        notes.push(format!("{id}: {e}"));
                    }
                    Err(_) => {
                        failed = true;
                        notes.push(format!("{id}: timed out after {} ms", timeout.as_millis()));
                    }
                }
                if soft_passed && has_match {
                    break;
                }
            }
            () = tokio::time::sleep_until(soft_at), if !soft_passed => {
                soft_passed = true;
                if has_match {
                    break;
                }
            }
            () = tokio::time::sleep_until(hard_at) => break,
        }
    }
    if !pending.is_empty() {
        let waited = start.elapsed().as_millis();
        notes.push(format!(
            "{}: no answer within {waited} ms; skipped",
            pending.join(", ")
        ));
    }
    let complete = !failed && pending.is_empty();
    Ok(FanOut {
        lists,
        notes,
        rate_limited,
        complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscopes_resolve_by_short_name_and_synonym() {
        for (raw, id) in [
            ("cs", "academic.cs"),
            ("academic.cs", "academic.cs"),
            ("AI", "academic.cs"),
            ("biomed", "academic.biomed"),
            ("trial", "academic.trial"),
            ("oa", "academic.openaccess"),
            ("data", "dataset"),
            ("physics", "academic.physics"),
            ("academic", "academic"),
        ] {
            assert_eq!(resolve_subscope(raw).map(|d| d.id), Some(id), "{raw}");
        }
        assert!(resolve_subscope("law").is_none());
        assert!(resolve_subscope("nonsense").is_none());
        assert!(valid_subscopes().contains("cs"));
    }
}
