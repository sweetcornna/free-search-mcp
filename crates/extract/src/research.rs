//! Composed `web.research` workflow (port of `src/search_mcp/research.py`).
//!
//! Searches via `Arc<dyn SearchApi>`, fetches the top `depth` (`1..=8`, default `3`)
//! pages concurrently within `cx.remaining()`, computes the `date_note` (flagging undated
//! sources and ISO date spans > 365 days), and returns a `ResearchBrief`.

use crate::FetchService;
use crate::fetch::{MAX_BATCH_CONCURRENCY, fetch_page, outcome_to_page};
use fsm_core::text::estimate_tokens;
use fsm_core::url_canon::url_key;
use fsm_core::{
    CallCx, FetchOpts, FsmError, Hit, PageResult, ResearchBrief, ResearchOpts, SearchRequest,
    SearchResponse,
};
use fsm_search::{filters::Filters, lead::lead_snippet};
use futures::future::join_all;
use jiff::civil::Date;
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

pub const MIN_DEPTH: u8 = 1;
pub const MAX_DEPTH: u8 = MAX_BATCH_CONCURRENCY;
pub const DATE_SPREAD_WARN_DAYS: i32 = 365;

static ISO_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9])(\d{4})-(\d{2})-(\d{2})(?:$|[^0-9])").expect("iso date regex")
});

/// Build the human/LLM date provenance warning for a research brief.
///
/// Mirrors Python `research._date_note`:
/// - A fetched page's own `published_date` outranks the search hit's `date`.
/// - Reports count of undated sources when any lack a date.
/// - Reports a conflict-resolution warning whenever ISO dates across sources
///   span strictly more than 365 days.
pub fn compute_date_note(hits: &[Hit], pages_by_slot: &[Option<&PageResult>]) -> Option<String> {
    if hits.is_empty() {
        return None;
    }
    let mut stamps: Vec<Date> = Vec::new();
    let mut undated = 0usize;

    for (idx, hit) in hits.iter().enumerate() {
        let page_date = pages_by_slot
            .get(idx)
            .and_then(|opt| *opt)
            .and_then(|p| p.published_date.as_deref())
            .filter(|s| !s.trim().is_empty());
        let hit_date = hit.date.as_deref().filter(|s| !s.trim().is_empty());
        let value = page_date.or(hit_date);
        let Some(val) = value else {
            undated += 1;
            continue;
        };
        if let Some(c) = ISO_DATE_RE.captures(val)
            && let (Ok(y), Ok(m), Ok(d)) =
                (c[1].parse::<i16>(), c[2].parse::<i8>(), c[3].parse::<i8>())
            && let Ok(parsed) = Date::new(y, m, d)
        {
            stamps.push(parsed);
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if undated > 0 {
        parts.push(format!(
            "{undated} of {} sources carry no publish date, so their age is unknown. \
             Do not assume they are recent.",
            hits.len()
        ));
    }
    if stamps.len() >= 2
        && let (Some(&min_d), Some(&max_d)) = (stamps.iter().min(), stamps.iter().max())
        && let Ok(span) = min_d.until(max_d)
        && span.get_days() > DATE_SPREAD_WARN_DAYS
    {
        parts.push(format!(
            "Dated sources span {min_d} to {max_d}. \
             Where they disagree, prefer the newer one and say which you used."
        ));
    }

    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Reject a result only when the fetched page proves it is out of scope.
/// Keep failed reads in their slots so a later page never inherits their date or title.
fn filter_pages(
    search: &mut SearchResponse,
    slots: &mut Vec<Option<PageResult>>,
    filters: &Filters,
) {
    let today = jiff::ZonedDateTime::now().date();
    let mut excluded = HashSet::new();
    for (hit, slot) in search.results.iter().zip(slots.iter()) {
        if let Some(page) = slot
            && (!filters.allows_url(&page.url)
                || filters.outside_window(page.published_date.as_deref(), today))
        {
            excluded.insert(url_key(&hit.url));
            excluded.insert(url_key(&page.url));
        }
    }
    if excluded.is_empty() {
        return;
    }

    if let Some(note) = fsm_search::notes::freshness_note(&search.results, filters.freshness) {
        search.notes.retain(|s| *s != note);
    }
    // A redirect target can also have its own snippet below the fetch depth.
    let before = search.results.len();
    for index in (0..before).rev() {
        let page = slots.get(index).and_then(Option::as_ref);
        if excluded.contains(&url_key(&search.results[index].url))
            || page.is_some_and(|p| excluded.contains(&url_key(&p.url)))
        {
            search.results.remove(index);
            if index < slots.len() {
                slots.remove(index);
            }
        }
    }
    search.lead = lead_snippet(&search.query, &search.results, &HashSet::new());
    search.agent = None;
    search.cache_key = None;
    search.notes.extend(fsm_search::notes::freshness_note(
        &search.results,
        filters.freshness,
    ));
    search.notes.push(format!(
        "Excluded {} results after checking the final domain and publication date.",
        before - search.results.len()
    ));
}

/// Run `web.research`: search -> fetch top `depth` pages -> compute `date_note` & tokens.
pub async fn run_research(
    service: &FetchService,
    query: &str,
    opts: ResearchOpts,
    cx: &CallCx,
) -> Result<ResearchBrief, FsmError> {
    if query.trim().is_empty() {
        return Err(FsmError::invalid("research query must not be empty"));
    }

    let depth = opts.depth.clamp(MIN_DEPTH, MAX_DEPTH);
    let filters = Filters::new(opts.domains.as_deref().unwrap_or_default(), opts.freshness);

    let mut req = SearchRequest::new(query);
    if let Some(scope) = opts.scope {
        req.scope = scope;
    }
    req.sources = opts.sources;
    req.freshness = opts.freshness;
    req.domains = opts.domains;
    req.lang = opts.lang;
    req.limit = (u32::from(depth) * 2).max(u32::from(depth) + 3);
    req.max_age_hours = opts.max_age_hours;

    let mut search_resp = service.search.search(req, cx).await?;
    let top_hits = search_resp.results.iter().take(usize::from(depth));
    let fetch_futs = top_hits.map(|hit| async move {
        let url = &hit.url;
        let rem = cx.remaining();
        if rem.is_zero() || cx.cancel.is_cancelled() {
            return None;
        }
        let mut fetch_opts = FetchOpts::default();
        fetch_opts.max_age_hours = opts.max_age_hours;
        let fut = fetch_page(service, url, fetch_opts, cx);
        match tokio::time::timeout(rem, fut).await {
            Ok(Ok(outcome)) => {
                let mut page = outcome_to_page(outcome);
                if page.url != hit.url {
                    page.original_url = Some(hit.url.clone());
                }
                if page.title.is_empty() {
                    page.title.clone_from(&hit.title);
                }
                Some(page)
            }
            Ok(Err(e)) => {
                tracing::debug!("research skipped {url}: {e}");
                None
            }
            Err(_) => {
                tracing::debug!("research timed out reading {url}");
                None
            }
        }
    });

    let mut slot_results = join_all(fetch_futs).await;
    filter_pages(&mut search_resp, &mut slot_results, &filters);
    let top_hits = &search_resp.results[..slot_results.len()];
    let slot_refs: Vec<Option<&PageResult>> = slot_results.iter().map(Option::as_ref).collect();
    let date_note = compute_date_note(top_hits, &slot_refs);

    let pages: Vec<PageResult> = slot_results.into_iter().flatten().collect();
    let page_tokens: usize = pages.iter().map(|p| p.tokens_estimated).sum();
    let tokens_estimated = if page_tokens > 0 {
        page_tokens
    } else {
        let snippets = top_hits
            .iter()
            .map(|h| h.snippet.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        estimate_tokens(&snippets)
    };

    let mut brief = ResearchBrief::new(query, search_resp);
    brief.pages = pages;
    brief.date_note = date_note;
    brief.tokens_estimated = tokens_estimated;
    Ok(brief)
}
