//! Side-by-side URL comparison (`web.compare`, port of `src/search_mcp/compare.py`).
//!
//! Enforces:
//! - 2–5 URLs (`InvalidInput` outside `[2, 5]`).
//! - 6,000-character excerpt budget per URL (preserving upstream `truncated: true`).
//! - Per-URL error capture into `CompareItem.error` so partial results still return.

use crate::FetchService;
use crate::fetch::{canonical_cache_key, fetch_page, outcome_to_page};
use fsm_core::text::{BOUNDARY_MARKER, clip_chars, smart_truncate};
use fsm_core::{CallCx, CompareItem, FetchOpts, FsmError};
use fsm_search::coherence::{coherence_terms, is_cjk, lead_query_terms};
use futures::future::join_all;

pub const MIN_COMPARE_URLS: usize = 2;
pub const MAX_COMPARE_URLS: usize = 5;
pub const COMPARE_CHAR_BUDGET: usize = 6_000;

fn comparison_terms(query: &str) -> Vec<String> {
    let query = query.trim();
    // Keep every overlapping bigram in an unsegmented question. For mixed
    // scripts the search tokenizer also removes stop words and stems English.
    let mut terms = if query.chars().all(is_cjk) {
        lead_query_terms(query)
    } else {
        let (mut first, rest) = coherence_terms(query);
        first.extend(rest);
        first
    };
    let phrase = query.to_lowercase();
    if phrase.chars().any(char::is_alphanumeric) && !terms.contains(&phrase) {
        terms.push(phrase);
    }
    terms
}

fn comparison_excerpt(content: String, terms: &[String]) -> (String, bool) {
    if clip_chars(&content, COMPARE_CHAR_BUDGET).len() == content.len() {
        return (content, false);
    }

    // Overlap windows so headings and their answers can straddle a boundary.
    // More distinct terms beat repetition. On ties prefer the earlier passage.
    const STEP: usize = 500;
    let mut start = 0;
    let mut best = (0, 0);
    if !terms.is_empty() {
        for (offset, _) in content.char_indices().step_by(STEP) {
            let window = clip_chars(&content[offset..], 2 * STEP).to_lowercase();
            let mut distinct = 0;
            let mut matches = 0;
            for term in terms {
                let count = if term.is_ascii() && term.len() <= 3 {
                    window
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .filter(|w| *w == term)
                        .count()
                } else {
                    window.matches(term.as_str()).count()
                };
                distinct += usize::from(count > 0);
                matches += count;
            }
            if (distinct, matches) > best {
                best = (distinct, matches);
                start = offset;
            }
        }
    }

    let prefix = if start == 0 { "" } else { "… " };
    let budget = COMPARE_CHAR_BUDGET - prefix.chars().count() - BOUNDARY_MARKER.chars().count();
    let (mut excerpt, _) = smart_truncate(&content[start..], budget);
    excerpt.insert_str(0, prefix);
    (excerpt, true)
}

/// Fetch 2–5 URLs concurrently and return per-URL excerpts capped at 6,000 chars each.
pub async fn compare_urls(
    service: &FetchService,
    query: &str,
    urls: Vec<String>,
    cx: &CallCx,
) -> Result<Vec<CompareItem>, FsmError> {
    if !(MIN_COMPARE_URLS..=MAX_COMPARE_URLS).contains(&urls.len()) {
        return Err(FsmError::invalid(format!(
            "compare expects {MIN_COMPARE_URLS}-{MAX_COMPARE_URLS} URLs, got {}",
            urls.len()
        )));
    }

    let terms = comparison_terms(query);
    let terms = terms.as_slice();
    let futs = urls.into_iter().map(|url| async move {
        match fetch_page(service, &url, FetchOpts::default(), cx).await {
            Ok(outcome) => {
                let page = outcome_to_page(outcome);
                let (excerpt, soft_trunc) = comparison_excerpt(page.content, terms);
                let resolved_url = if page.url.is_empty() || page.url == canonical_cache_key(&url) {
                    url
                } else {
                    page.url
                };
                let mut item = CompareItem::new(resolved_url);
                item.title = (!page.title.is_empty()).then_some(page.title);
                item.published_date = page.published_date;
                item.excerpt = Some(excerpt);
                item.truncated = Some(soft_trunc || page.truncated);
                item
            }
            Err(e) => {
                let mut item = CompareItem::new(url);
                item.error = Some(e.to_string());
                item
            }
        }
    });

    Ok(join_all(futs).await)
}
