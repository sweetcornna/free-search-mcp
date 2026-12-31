//! Fast-mode `ask` pipeline (no LLM, always available, ruling R5 Deliverable 1).
//!
//! 1. Classify the question and check direct-answer claimants (`Source::claims >= 0.8`, R1).
//!    If a direct claimant answers with structured records/hits, render directly.
//! 2. Otherwise run web search (~8 results, short deadline) and read the top 3 unique
//!    pages in parallel through the existing `FetchApi` pipeline & cache.
//! 3. Select the best passages answering the question via CJK-aware sentence-window
//!    ranking (`bm25` + `rapidfuzz`).
//! 4. Bound the entire call by a hard deadline (~8 s by default) returning partial
//!    results cleanly on timeout.

use crate::passage::{
    CandidateDoc, PassageTokenizer, is_near_duplicate, rank_passages, unescape_markdown_punctuation,
};
use fsm_core::ext::w7::is_builtin_agent_engine;
use fsm_core::url_canon::{host_of, url_key};
use fsm_core::{
    AskOpts, AskPassage, AskResponse, AskSource, CallCx, Config, FetchApi, FetchOpts, FetchOutcome,
    FsmError, Hit, HitKind, PageResult, Registry, SearchApi, SearchRequest, SearchResponse, SrcCx,
    SrcOutput,
};
use fsm_engines_claims::appstore::app_name;
use fsm_engines_claims::facts::{
    clip_query, ecosystem_hints, find_ascii_letter_bounded, package_matches, runtime_products,
    version_package_names,
};
use fsm_extract::research::compute_date_note;
pub use fsm_search::plan::DIRECT_CLAIM_THRESHOLD;
use fsm_search::{filters, kernel, locale, plan};
use futures::FutureExt;
use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default hard deadline for fast `ask` (~8 s per ruling R5).
pub const DEFAULT_FAST_DEADLINE: Duration = Duration::from_secs(8);
/// Target web search result count for fast mode.
pub const FAST_SEARCH_LIMIT: u32 = 8;
/// Number of top search result URLs read in parallel.
pub const FAST_READ_TOP_N: usize = 3;
/// Maximum passages returned in the compact answer block.
pub const FAST_MAX_PASSAGES: usize = 5;

/// Knobs for testing and tuning the fast pipeline.
#[derive(Debug, Clone)]
pub struct FastConfig {
    pub hard_deadline: Duration,
    pub direct_timeout: Duration,
    pub search_timeout: Duration,
    pub read_top_n: usize,
    pub max_passages: usize,
}

impl Default for FastConfig {
    fn default() -> Self {
        Self {
            hard_deadline: DEFAULT_FAST_DEADLINE,
            // Allow 2-hop direct claimants (e.g. openmeteo geocode + forecast ~3.6s)
            // and cold-TLS exchange-rate lookups to succeed in direct mode.
            direct_timeout: Duration::from_millis(4500),
            // Exceed search's 4.0s soft deadline so search always returns fused hits
            // while still leaving >=3.5s for parallel page reading inside the 8s budget.
            search_timeout: Duration::from_millis(4500),
            read_top_n: FAST_READ_TOP_N,
            max_passages: FAST_MAX_PASSAGES,
        }
    }
}

/// Format current UTC wall-clock timestamp in RFC 3339 (`2026-11-25T14:00:00Z`).
pub fn now_utc_rfc3339() -> String {
    let ts = Timestamp::now();
    // Truncate subsecond nanoseconds to clean whole seconds.
    Timestamp::from_second(ts.as_second())
        .map(|t| t.to_string())
        .unwrap_or_else(|_| ts.to_string())
}

/// Evidence bundle gathered by the fast pipeline (reused by agent mode too).
pub struct FastEvidence {
    pub response: AskResponse,
    pub search: Option<SearchResponse>,
    pub pages: Vec<PageResult>,
}

/// Execute fast-mode `ask` (no LLM).
#[allow(clippy::too_many_arguments)]
pub async fn run_fast_ask(
    question: &str,
    opts: &AskOpts,
    search: &Arc<dyn SearchApi>,
    fetch: &Arc<dyn FetchApi>,
    registry: &Arc<Registry>,
    cfg: &Arc<Config>,
    fast_cfg: &FastConfig,
    cx: &CallCx,
) -> Result<FastEvidence, FsmError> {
    let q = question.trim();
    if q.is_empty() {
        return Err(FsmError::invalid("question must not be empty"));
    }

    let started = Instant::now();
    let total_budget = fast_cfg.hard_deadline.min(cx.remaining());
    let deadline = started + total_budget;
    let mut resp = AskResponse::new(q, "fast");
    let timed_out = |mut response: AskResponse, reason: &str| {
        response.retrieved_at = now_utc_rfc3339();
        response.elapsed_ms = started.elapsed().as_millis() as u64;
        response.partial = true;
        response.notes.push(reason.to_owned());
        FastEvidence {
            response,
            search: None,
            pages: Vec::new(),
        }
    };

    if cx.cancel.is_cancelled() {
        return Err(FsmError::Timeout(0));
    }
    if opts.domains.is_empty() {
        try_direct_claimants(&mut resp, opts, registry, cfg, fast_cfg, deadline, cx).await;
        if !resp.passages.is_empty() {
            resp.elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(FastEvidence {
                response: resp,
                search: None,
                pages: Vec::new(),
            });
        }
    }

    // Keep the search kernel's deadline inside the outer timeout even if a slow
    // direct lookup consumed most of the budget. This lets it merge partial hits.
    let now = Instant::now();
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() || fast_cfg.search_timeout.is_zero() {
        return Ok(timed_out(
            resp,
            "Deadline exceeded before search could complete.",
        ));
    }
    let grace = Duration::from_millis(250).min(remaining / 2);
    let budget = fast_cfg.search_timeout.min(remaining - grace);
    let search_cx = sub_call_cx(cx, now + budget);
    let req = search_request(q, opts, FAST_SEARCH_LIMIT);
    let search_res = tokio::select! {
        biased;
        () = cx.cancel.cancelled() => return Err(FsmError::Timeout(0)),
        res = tokio::time::timeout_at((now + budget + grace).into(), search.search(req, &search_cx)) => res,
    };
    let mut search_resp = match search_res {
        Ok(Ok(sr)) => sr,
        Ok(Err(FsmError::Timeout(_))) | Err(_) => {
            return Ok(timed_out(
                resp,
                "Web search timed out; no results arrived in time.",
            ));
        }
        Ok(Err(err)) => return Err(err),
    };

    let hits = &mut search_resp.results;
    // Search may also seat the same claimants after the direct lookup failed.
    retain_matching_records(hits, q, &version_package_names(q));
    let filters = filters::Filters::new(&opts.domains, opts.freshness);
    let today = jiff::ZonedDateTime::now().date();
    let mut targets = page_targets(hits, fast_cfg.read_top_n);
    let mut pages = vec![None; hits.len()];
    let mut excluded = HashSet::new();
    let mut timed_out_fetches = 0;
    let mut failed_fetches = 0;
    // Reserve the final 150 ms for ranking. Count source-level timeouts as
    // well as requests still in flight when the shared deadline expires.
    let fetch_deadline = deadline - Duration::from_millis(150);
    if fetch_deadline > Instant::now() {
        let fetch_cx = sub_call_cx(cx, fetch_deadline);
        let mut pending = FuturesUnordered::new();
        for &rank in &targets {
            let read = fetch.fetch(&hits[rank].url, FetchOpts::default(), &fetch_cx);
            pending.push(async move { (rank, read.await) });
        }
        loop {
            let next = tokio::select! {
                biased;
                () = cx.cancel.cancelled() => return Err(FsmError::Timeout(0)),
                next = tokio::time::timeout_at(fetch_deadline.into(), pending.next()) => next,
            };
            let Ok(Some((rank, result))) = next else {
                break;
            };
            match result {
                Ok(FetchOutcome::Page(mut page)) => {
                    if !filters.allows_url(&page.url)
                        || filters.outside_window(page.published_date.as_deref(), today)
                    {
                        excluded.insert(url_key(&hits[rank].url));
                        excluded.insert(url_key(&page.url));
                        continue;
                    }
                    if page.title.trim().is_empty() {
                        page.title.clone_from(&hits[rank].title);
                    }
                    pages[rank] = Some(page);
                }
                Err(FsmError::Timeout(_)) => timed_out_fetches += 1,
                _ => failed_fetches += 1,
            }
        }
        timed_out_fetches += pending.len();
    } else {
        timed_out_fetches = targets.len();
    }

    let notes = &mut resp.notes;
    if timed_out_fetches > 0 {
        notes.push(format!(
            "Timed out reading {timed_out_fetches} of {} pages within the {:.1}s budget; returning best passages from completed pages and search snippets.",
            targets.len(),
            total_budget.as_secs_f64()
        ));
    }
    if failed_fetches > 0 {
        notes.push(format!(
            "Could not read {failed_fetches} of {} pages; search snippets may be used.",
            targets.len()
        ));
    }
    if !excluded.is_empty() {
        // Drop both the original snippet and any alias of an excluded page
        // before building fallback citations or the agent's seed evidence.
        let before = hits.len();
        for rank in (0..hits.len()).rev() {
            if excluded.contains(&url_key(&hits[rank].url))
                || pages[rank]
                    .as_ref()
                    .is_some_and(|p| excluded.contains(&url_key(&p.url)))
            {
                hits.remove(rank);
                pages.remove(rank);
            }
        }
        targets = page_targets(hits, fast_cfg.read_top_n);
        notes.push(format!(
            "Excluded {} results after checking the final domain and publication date.",
            before - hits.len()
        ));
    }
    for note in &search_resp.notes {
        let timeout = note.contains("deadline") || note.contains("timed out");
        resp.partial |= timeout;
        if timeout || hits.is_empty() {
            notes.push(note.clone());
        }
    }

    // A search snippet and its fetched page compete for the same citation.
    // Use the final URL and the page's own publication date for both, while
    // keeping each excerpt's actual cache age.
    let mut candidates = Vec::with_capacity(hits.len() + targets.len());
    for (rank, hit) in hits.iter_mut().enumerate() {
        let page = pages[rank].as_ref();
        // The agent joins seed hits and pages by URL, including after redirects.
        if let Some(p) = page
            && p.url != hit.url
        {
            hit.url.clone_from(&p.url);
        }
        let date = page
            .and_then(|p| p.published_date.as_deref())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| hit.date.as_deref().filter(|s| !s.trim().is_empty()));
        let candidate = |title: &str, text: &str, cache_age_s, is_full_page| CandidateDoc {
            title: title.to_owned(),
            url: hit.url.clone(),
            date: date.map(str::to_owned),
            source: (!hit.source.is_empty()).then(|| hit.source.clone()),
            cache_age_s,
            rank,
            is_full_page,
            text: text.to_owned(),
        };
        if let Some(p) = page {
            candidates.push(candidate(&p.title, &p.content, p.cache_age_s, true));
        }
        if !hit.snippet.trim().is_empty() {
            candidates.push(candidate(
                &hit.title,
                &hit.snippet,
                search_resp.cache_age_s,
                false,
            ));
        }
    }
    let (passages, competing_editions) = rank_passages(q, &candidates, fast_cfg.max_passages);
    if !competing_editions.is_empty() {
        for rank in (0..hits.len())
            .rev()
            .filter(|rank| competing_editions.contains(rank))
        {
            hits.remove(rank);
            pages.remove(rank);
        }
        targets = page_targets(hits, fast_cfg.read_top_n);
    }
    let mut sources = Vec::new();
    for p in &passages {
        if !p.url.is_empty() {
            let mut s = AskSource::new(&p.title, &p.url);
            s.date = p.date.clone();
            s.source = p.source.clone();
            s.cache_age_s = p.cache_age_s;
            sources.push(s);
        }
    }
    if sources.is_empty() {
        for &rank in &targets {
            let hit = &hits[rank];
            let mut s = AskSource::new(&hit.title, &hit.url);
            s.date = hit.date.clone();
            s.source = (!hit.source.is_empty()).then(|| hit.source.clone());
            s.cache_age_s = search_resp.cache_age_s;
            sources.push(s);
        }
    }

    resp.date_note = cited_date_note(&sources);
    resp.cache_age_s = search_resp
        .cache_age_s
        .max(sources.iter().filter_map(|s| s.cache_age_s).max());
    resp.passages = passages;
    resp.sources = sources;
    resp.retrieved_at = now_utc_rfc3339();
    resp.elapsed_ms = started.elapsed().as_millis() as u64;
    resp.partial |= timed_out_fetches > 0;

    Ok(FastEvidence {
        response: resp,
        search: Some(search_resp),
        pages: pages.into_iter().flatten().collect(),
    })
}

pub(crate) fn search_request(query: &str, opts: &AskOpts, limit: u32) -> SearchRequest {
    let mut req = SearchRequest::new(query);
    req.limit = limit;
    req.freshness = opts.freshness;
    req.lang = opts.lang.clone();
    req.domains = (!opts.domains.is_empty()).then(|| opts.domains.clone());
    req
}

/// Report dates for the passages actually cited, including snippets below the read cutoff.
pub(crate) fn cited_date_note(sources: &[AskSource]) -> Option<String> {
    let dates: Vec<_> = sources
        .iter()
        .map(|s| {
            let mut hit = Hit::default();
            hit.date = s.date.clone();
            hit
        })
        .collect();
    compute_date_note(&dates, &[])
}

fn page_targets(hits: &[Hit], limit: usize) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut unique = (0..hits.len()).filter(|&rank| {
        let url = hits[rank].url.trim();
        (url.starts_with("http://") || url.starts_with("https://")) && seen.insert(url_key(url))
    });
    let mut targets: Vec<_> = unique.by_ref().take(limit).collect();
    // Make room for an official reference in the top six when none was selected.
    let is_reference = |&rank: &usize| {
        let h = host_of(&hits[rank].url);
        h.ends_with(".org")
            || h.ends_with(".gov")
            || h.ends_with(".edu")
            || h.starts_with("docs.")
            || h == "github.com"
    };
    if targets.len() >= 2
        && !targets.iter().any(is_reference)
        && let Some(rank) = unique.take_while(|r| *r < 6).find(is_reference)
    {
        targets.pop();
        targets.push(rank);
    }
    targets
}

/// Attempt to answer directly from high-confidence (`claims() >= 0.8`) sources (RULINGS R1).
async fn try_direct_claimants(
    resp: &mut AskResponse,
    opts: &AskOpts,
    registry: &Arc<Registry>,
    cfg: &Arc<Config>,
    fast_cfg: &FastConfig,
    deadline: Instant,
    cx: &CallCx,
) {
    let question = resp.question.as_str();
    let lang = opts
        .lang
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .or_else(|| locale::query_language(question));
    // Use the same source eligibility, key requirements and claim limit as search.
    let mut direct = plan::claimants(registry, question, lang.as_deref(), cfg, None);
    direct
        .retain(|(src, score)| plan::is_direct(*score) && !is_builtin_agent_engine(&src.decl().id));
    if direct.is_empty() {
        return;
    }
    let package_names = version_package_names(question);
    let pypi_query = package_names.join(" ");
    // For a package version, don't spend a registry seat on support cycles
    // for its language. This leaves room for all three registries by default.
    if !package_names.is_empty() && direct.iter().any(|(s, _)| is_registry(&s.decl().id)) {
        direct.retain(|(s, _)| s.decl().id != "endoflife");
    }
    let expanded_ambiguous_pkg = !package_names.is_empty()
        && direct.iter().any(|(s, _)| s.decl().id == "pypi")
        && ecosystem_hints(clip_query(question)).is_empty();
    if expanded_ambiguous_pkg {
        for sibling_id in ["crates", "npm"] {
            if usize::try_from(cfg.claim_engine_limit).is_ok_and(|n| direct.len() >= n) {
                break;
            }
            if !direct.iter().any(|(s, _)| s.decl().id == sibling_id)
                && let Some(src) = registry.get(sibling_id)
                && plan::auto_ok(src.as_ref(), cfg)
            {
                direct.push((src, DIRECT_CLAIM_THRESHOLD));
            }
        }
    }

    let now = Instant::now();
    let timeout = deadline
        .saturating_duration_since(now)
        .min(fast_cfg.direct_timeout);
    if timeout.is_zero() {
        return;
    }
    let end = tokio::time::Instant::from_std(now + timeout);
    let calls = direct.iter().map(|(src, score)| {
        // PyPI also accepts literal package names such as "vs". The other
        // registries use the version question to distinguish comparisons
        // from a single multi-word free-text search.
        let query = if src.decl().id == "pypi" && !pypi_query.is_empty() {
            pypi_query.as_str()
        } else {
            question
        };
        let mut scx = SrcCx::from_config(cfg, cx.cancel.clone(), timeout);
        scx.lang = lang.clone();
        scx.freshness = opts.freshness;
        if let [env] = src.decl().key_envs().as_slice() {
            scx.api_key = cfg.api_key(env).map(str::to_owned);
        }
        async move {
            let (op, params) = plan::direct_lookup(src.decl(), query).unwrap_or_else(|| {
                (
                    "search",
                    json!({"query": query, "limit": fast_cfg.max_passages}),
                )
            });
            let call = AssertUnwindSafe(src.call(op, params, &scx)).catch_unwind();
            let res = tokio::time::timeout_at(end, call).await;
            (&src.decl().id, *score, res)
        }
    });

    let filters = filters::Filters::new(&[], opts.freshness);
    let today = jiff::ZonedDateTime::now().date();
    let mut hits = Vec::new();
    let mut timed_out = Vec::new();
    // Keep the source precedence stable even when a lower-priority request finishes first.
    let replies = tokio::select! {
        biased;
        () = cx.cancel.cancelled() => return,
        replies = join_all(calls) => replies,
    };
    for (src_id, score, res) in replies {
        let out = match res {
            Ok(Ok(Ok(out))) => out,
            Err(_) | Ok(Ok(Err(FsmError::Timeout(_)))) => {
                timed_out.push(src_id.as_str());
                continue;
            }
            _ => continue,
        };
        let list = match out {
            SrcOutput::Records { items, hits, .. } if hits.as_ref().is_none_or(Vec::is_empty) => {
                items
                    .iter()
                    .filter_map(|item| record_to_hit(src_id, item))
                    .collect()
            }
            out => kernel::to_hits(out, src_id),
        };
        let (kept, _) = filters::apply(list, &filters, None, today);
        for mut h in kept {
            if h.source.is_empty() {
                h.source.clone_from(src_id);
            }
            h.score = f64::from(score);
            hits.push(h);
        }
    }

    if !timed_out.is_empty() {
        resp.partial = true;
        resp.notes.push(format!(
            "Direct lookups timed out for {}. Results may be incomplete.",
            timed_out.join(", ")
        ));
    }
    if hits.is_empty() {
        return;
    }

    retain_matching_records(&mut hits, question, &package_names);
    if expanded_ambiguous_pkg {
        hits = prioritize_packages(hits, &package_names);
    }

    let tok = std::sync::LazyLock::new(PassageTokenizer::new);
    let mut passages = Vec::new();
    let mut sources = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut seen_texts: Vec<(String, Vec<char>, HashSet<String>)> = Vec::new();

    for hit in hits {
        if passages.len() >= fast_cfg.max_passages {
            break;
        }
        let raw_body = if !hit.snippet.trim().is_empty() {
            hit.snippet.trim()
        } else {
            hit.title.trim()
        };
        let body = unescape_markdown_punctuation(raw_body);
        if body.is_empty() {
            continue;
        }
        let key = url_key(&hit.url);
        if !key.is_empty() && !seen_urls.insert(key) {
            continue;
        }
        // Structured answers often share a template. Different IDs may even
        // have identical values (two cities in the same time zone).
        if hit.kind != HitKind::Record || hit.url.is_empty() {
            let lower_body = body.to_lowercase();
            let lower_chars: Vec<char> = lower_body.chars().collect();
            let body_toks: HashSet<String> = tok.tokenize_terms(&body, true).into_iter().collect();
            if seen_texts.iter().any(|(pt, pc, pk)| {
                is_near_duplicate(pt, pc, pk, &lower_body, &lower_chars, &body_toks)
            }) {
                continue;
            }
            seen_texts.push((lower_body, lower_chars, body_toks));
        }

        let mut p = AskPassage::new(body, &hit.title, &hit.url);
        p.date = hit.date.clone();
        p.source = (!hit.source.is_empty()).then(|| hit.source.clone());
        p.score = hit.score;
        passages.push(p);

        if !hit.url.is_empty() {
            let mut s = AskSource::new(&hit.title, &hit.url);
            s.date = hit.date.clone();
            s.source = (!hit.source.is_empty()).then(|| hit.source.clone());
            sources.push(s);
        }
    }

    if passages.is_empty() {
        return;
    }

    let requested: Vec<&str> = if direct.iter().any(|(src, _)| is_registry(&src.decl().id)) {
        package_names.iter().map(String::as_str).collect()
    } else if direct.iter().any(|(src, _)| {
        src.decl().id == "endoflife" || plan::release_product(&src.decl().id).is_some()
    }) {
        runtime_products(clip_query(question))
    } else {
        Vec::new()
    };
    if requested.len() > 1 {
        let missing: Vec<_> = requested
            .into_iter()
            .filter(|name| {
                !passages.iter().any(|p| match p.source.as_deref() {
                    Some("endoflife") => {
                        p.url.trim_end_matches('/').rsplit('/').next() == Some(*name)
                    }
                    Some(id) if plan::release_product(id) == Some(*name) => true,
                    Some(id) if is_registry(id) => p
                        .title
                        .split_whitespace()
                        .next()
                        .is_some_and(|package| package_matches(id, package, name)),
                    _ => false,
                })
            })
            .collect();
        if !missing.is_empty() {
            resp.partial = true;
            resp.notes.push(format!(
                "No matching version returned for {}.",
                missing.join(", ")
            ));
        }
    }

    resp.mode = "direct".to_owned();
    resp.date_note = cited_date_note(&sources);
    resp.passages = passages;
    resp.sources = sources;
    resp.retrieved_at = now_utc_rfc3339();
}

fn parse_iso_year(date: Option<&str>) -> Option<u32> {
    let d = date?.trim();
    if d.len() < 4 || !d.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    d[..4].parse().ok()
}

fn is_registry(source: &str) -> bool {
    matches!(source, "crates" | "npm" | "pypi")
}

fn package_index(hit: &Hit, names: &[String]) -> Option<usize> {
    let package = hit.title.split_whitespace().next()?;
    names
        .iter()
        .position(|name| package_matches(&hit.source, package, name))
}

/// Compare release dates only between namesakes. Cover every requested
/// package before using remaining slots for alternative registries.
fn prioritize_packages(hits: Vec<Hit>, names: &[String]) -> Vec<Hit> {
    let mut groups = vec![Vec::new(); names.len()];
    let mut primary = Vec::new();
    for hit in hits {
        if is_registry(&hit.source)
            && let Some(i) = package_index(&hit, names)
        {
            groups[i].push(hit);
        } else {
            primary.push(hit);
        }
    }
    let mut alternatives = Vec::new();
    for mut group in groups {
        if let Some(newest) = group
            .iter()
            .filter_map(|h| parse_iso_year(h.date.as_deref()))
            .max()
        {
            group.retain(|h| {
                parse_iso_year(h.date.as_deref())
                    .is_some_and(|year| newest.saturating_sub(year) <= 2)
            });
        }
        group.sort_by(|a, b| b.date.cmp(&a.date));
        let mut sorted = group.into_iter();
        primary.extend(sorted.next());
        alternatives.extend(sorted);
    }
    primary.extend(alternatives);
    primary
}

/// Apply entity checks to fuzzy lookups, never to unrelated multi-entity
/// records like cities, country indicators, or exchange-rate pairs.
fn retain_matching_records(hits: &mut Vec<Hit>, question: &str, names: &[String]) {
    if hits.iter().any(|h| h.source == "wikidata") {
        // Wikidata searches a single combined name, even for comparisons.
        // Keep each named entity, but don't pad more precise answers with
        // fuzzy matches whose labels include unrelated words.
        let query = question.to_lowercase();
        let named = |h: &Hit| {
            let label = h.title.trim().to_lowercase();
            find_ascii_letter_bounded(&query, &label).is_some()
        };
        if hits.iter().any(|h| h.source != "wikidata" || named(h)) {
            hits.retain(|h| h.source != "wikidata" || named(h));
        }
    }
    if !names.is_empty() {
        hits.retain(|hit| match hit.source.as_str() {
            "crates" | "npm" | "pypi" => package_index(hit, names).is_some(),
            "endoflife" => {
                hit.url.rsplit('/').next().is_some_and(|product| {
                    names.iter().any(|name| product.eq_ignore_ascii_case(name))
                })
            }
            _ => true,
        });
    }
    if hits.iter().any(|h| h.source == "appstore") {
        let app = app_name(question).to_lowercase();
        // Prefer an exact app name, then a title with a subtitle. Another
        // product from the same developer (e.g. Notion Calendar) is distinct.
        let best = hits
            .iter()
            .filter(|h| h.source == "appstore")
            .filter_map(|h| {
                let title = h
                    .title
                    .strip_suffix(" on the App Store")
                    .and_then(|t| t.rsplit_once(' '))
                    .map_or(h.title.as_str(), |(name, _)| name)
                    .to_lowercase();
                let suffix = title.strip_prefix(&app)?.trim_start();
                (suffix.is_empty() || suffix.starts_with([':', '：', '-', '–', '—', '·', '|', '•']))
                    .then_some((!suffix.is_empty(), &h.url))
            })
            .min_by_key(|(subtitle, _)| *subtitle)
            .map(|(_, url)| url.clone());
        hits.retain(|h| h.source != "appstore" || best.as_ref() == Some(&h.url));
    }
}

fn record_to_hit(source_id: &str, item: &Value) -> Option<Hit> {
    let obj = item.as_object()?;
    let field = |keys: &[&str]| {
        keys.iter().find_map(|key| {
            obj.get(*key)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
    };
    let title = field(&["title", "name", "label", "id"]).unwrap_or(source_id);
    let url = field(&["url", "homepage", "link", "html_url", "href"]).unwrap_or("");
    let snippet = field(&["snippet", "summary", "description", "abstract"])
        .map(str::to_owned)
        .unwrap_or_else(|| compact_record_fields(obj));
    if snippet.is_empty() {
        return None;
    }
    let mut h = Hit::new(title, url);
    h.kind = HitKind::Record;
    h.snippet = snippet;
    h.date = field(&[
        "date",
        "updated_at",
        "published_at",
        "published",
        "published_date",
        "publishedDate",
        "updated",
        "modified",
    ])
    .map(str::to_owned);
    h.date_source = h.date.as_ref().map(|_| "api".to_owned());
    h.source = source_id.to_owned();
    h.sources = vec![source_id.to_owned()];
    Some(h)
}

fn compact_record_fields(obj: &serde_json::Map<String, Value>) -> String {
    let mut parts = Vec::new();
    for (k, v) in obj {
        if matches!(k.as_str(), "url" | "link" | "raw") {
            continue;
        }
        let val_s = match v {
            Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        parts.push(format!("{k}: {val_s}"));
        if parts.len() >= 8 {
            break;
        }
    }
    parts.join(" · ")
}

pub(crate) fn sub_call_cx(parent: &CallCx, deadline: Instant) -> CallCx {
    let mut sub = CallCx::new(parent.session_id.clone(), deadline.min(parent.deadline));
    sub.nonce = parent.nonce.clone();
    sub.cancel = parent.cancel.clone();
    sub.host_calls = Arc::clone(&parent.host_calls);
    sub.max_host_calls = parent.max_host_calls;
    sub.downloads_used = Arc::clone(&parent.downloads_used);
    sub.local_doc_tainted = Arc::clone(&parent.local_doc_tainted);
    sub
}
