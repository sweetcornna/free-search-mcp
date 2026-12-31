//! Web fetch and batch fetch (`web.fetch`, `web.fetchBatch`, port of `src/search_mcp/fetcher.py`).
//!
//! Enforces:
//! - `http(s)://` URLs ONLY.
//! - Offline SSRF layers 1–3 BEFORE every cache hit and BEFORE every network call.
//! - Explicit `render: "browser"` rejected BEFORE Google News resolution.
//! - Google News `batchexecute` URL resolution (single-flight + 2048 memo), skipped when tainted.
//! - Canonical + requested URL cache keys so bare domains and redirects hit cache reliably.
//! - Global fetch rate limiter (`cfg.fetch_rate_limit_rpm`) on network paths only (never cache hits).
//! - 50,000-char default content cap (`cfg.max_content_chars`); full text persisted in cache.
//! - PDF/Office URL & Content-Type delegation to `Arc<dyn DocApi>` for the first slice +
//!   `doc.read` / `doc.outline` hint (truncated slices are not stored as full pages in page cache).
//! - Binary/image asset description (`FetchMethod::Asset`) with opt-in `inline_image: true`
//!   returning `FetchOutcome::InlineImage { meta, binary }`, rejecting truncated bodies and
//!   bounding per-exec inline image count/bytes.
//! - Verbatim return for non-HTML/XML content types (`application/json`, `text/plain`, etc.).
//! - `fetch_batch` cap: ≤ 20 URLs, ≤ 8 concurrent, returning one `PageResult` per input in order.

use crate::FetchService;
use crate::charset::decode_body;
use crate::downloads::sha256_hex;
use crate::gnews::is_google_news_url;
use crate::html::{extract_html, run_html_blocking};
use crate::request::{
    check_http_url_offline, check_tainted_host, parse_retry_after, send_get_with_redirects,
};
use fsm_core::text::{estimate_tokens, truncated_prefix};
pub use fsm_core::url_canon::canonical_cache_key;
use fsm_core::url_canon::host_of;
use fsm_core::{
    BinaryHandle, CallCx, FetchMethod, FetchOpts, FetchOutcome, FsmError, HttpBytes,
    InlineImageMeta, PageResult, RenderMode, SourceDeps, StoreApi, TransportProfile,
};
use fsm_search::cache::PendingWrite;
use futures::{StreamExt, stream};
use jiff::Timestamp;
use std::collections::HashMap;
use std::time::Instant;
use url::Url;

pub const MAX_BATCH_URLS: usize = 20;
pub const MAX_BATCH_CONCURRENCY: u8 = 8;

/// Maximum single inline image size (5 MiB); larger images must use `web.download`.
pub const MAX_INLINE_IMAGE_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum number of distinct inline images held in `CallCx.images` per exec.
pub const MAX_INLINE_IMAGES_PER_EXEC: usize = 8;
/// Maximum aggregate bytes across all inline images in `CallCx.images` per exec (20 MiB).
pub const MAX_INLINE_IMAGE_TOTAL_BYTES: u64 = 20 * 1024 * 1024;

const DOC_URL_SUFFIXES: [&str; 6] = [".pdf", ".docx", ".xlsx", ".xlsm", ".pptx", ".epub"];
const DOC_CTYPES: [&str; 6] = [
    "application/pdf",
    "wordprocessingml",
    "application/msword",
    "spreadsheetml",
    "presentationml",
    "application/epub+zip",
];

const ASSET_IMAGE_EXTS: [&str; 11] = [
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tiff", ".tif", ".ico", ".avif", ".heic",
];
const ASSET_CTYPE_PREFIXES: [&str; 4] = ["image/", "video/", "audio/", "font/"];
const ASSET_CTYPES: [&str; 7] = [
    "application/octet-stream",
    "application/zip",
    "application/x-tar",
    "application/gzip",
    "application/x-7z-compressed",
    "application/x-rar",
    "application/wasm",
];

/// Read the same full page for cache.getPage and web.fetch. A refresh
/// through another spelling takes precedence over a legacy exact match.
pub async fn cached_page(
    store: &dyn StoreApi,
    requested: &str,
    max_age_s: Option<u64>,
) -> Result<Option<PageResult>, FsmError> {
    let canonical = canonical_cache_key(requested);
    let hit = store.get_page(&canonical, max_age_s).await?;
    if hit.is_none() && canonical != requested {
        return store.get_page(requested, max_age_s).await;
    }
    Ok(hit)
}

/// Current UTC timestamp formatted as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn now_rfc3339() -> String {
    let now = Timestamp::now();
    Timestamp::from_second(now.as_second())
        .unwrap_or(now)
        .to_string()
}

/// Compute elapsed seconds since an RFC 3339 `retrieved_at` timestamp, if parseable.
pub fn cache_age_from_rfc3339(retrieved_at: &str) -> Option<u64> {
    let ts: Timestamp = retrieved_at.trim().parse().ok()?;
    let diff = Timestamp::now().as_second().saturating_sub(ts.as_second());
    Some(diff.max(0) as u64)
}

/// True for URLs whose path ends in a PDF or Office document extension.
pub fn is_document_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    DOC_URL_SUFFIXES.iter().any(|ext| path.ends_with(ext))
}

/// True for PDF or Office document `Content-Type` values.
pub fn is_document_ctype(ctype: &str) -> bool {
    let c = ctype.to_ascii_lowercase();
    DOC_CTYPES.iter().any(|t| c.contains(t))
}

/// True for HTML/XML content types, or an empty header (recoverable).
pub fn ctype_is_markup(ctype: &str) -> bool {
    let c = ctype.to_ascii_lowercase();
    c.is_empty() || c.contains("html") || c.contains("xml")
}

/// True for opaque binary/media content types (excluding SVG, which is readable XML markup).
pub fn is_asset_ctype(ctype: &str) -> bool {
    let c = ctype
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if c.is_empty() || c.starts_with("image/svg") {
        return false;
    }
    ASSET_CTYPE_PREFIXES.iter().any(|p| c.starts_with(p))
        || ASSET_CTYPES.iter().any(|t| c.contains(t))
}

/// True for URLs whose path ends in a raster image extension (excluding `.svg`).
pub fn is_asset_url(url: &str) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    if path.ends_with(".svg") {
        return false;
    }
    ASSET_IMAGE_EXTS.iter().any(|ext| path.ends_with(ext))
}

/// Read `(width, height)` from an image header without decoding pixels.
/// Returns `(None, None)` for unrecognized or malformed bytes.
pub fn image_dimensions(blob: &[u8]) -> (Option<u32>, Option<u32>) {
    imagesize::blob_size(blob)
        .ok()
        .and_then(|sz| {
            Some((
                u32::try_from(sz.width).ok()?,
                u32::try_from(sz.height).ok()?,
            ))
        })
        .map_or((None, None), |(w, h)| (Some(w), Some(h)))
}

fn human_size(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} GB")
}

fn format_doc_pagination_hint(url: &str, next_start: usize, full_total: usize) -> String {
    format!(
        "\n\n[Document truncated ({next_start}/{full_total} chars). \
         Use `doc.read({url:?}, {{start: {next_start}}})` to paginate or `doc.outline({url:?})` for structure.]"
    )
}

async fn record_fetched_host(url: &str, cx: &CallCx) {
    if !cx.is_tainted() {
        let host = host_of(url);
        if !host.is_empty() {
            cx.fetched_hosts.lock().await.insert(host);
        }
    }
}

async fn update_page_cache(
    requested: &str,
    target: &str,
    page: Option<&PageResult>,
    deps: &SourceDeps,
    writer: &PendingWrite,
) {
    let canonical = canonical_cache_key(requested);
    // Fragments are local anchors. Keep a bare origin readable by its original
    // spelling without storing one alias per anchor.
    let original = requested
        .split_once('#')
        .map_or(requested, |(base, _)| base);
    let mut aliases = Vec::with_capacity(2);
    for url in [original, &canonical] {
        if url != target && !aliases.contains(&url) {
            aliases.push(url);
        }
    }
    let update = async {
        if let Some(page) = page {
            deps.store
                .put_page_with_aliases(page, &aliases, deps.cfg.cache_ttl_s)
                .await
        } else {
            // A binary response or partial document supersedes any previous
            // full page, but cannot be indexed as the complete new version.
            aliases.push(target);
            deps.store.invalidate_pages(&aliases).await
        }
    };
    if let Err(e) = writer.write_pair(&canonical, target, update).await {
        tracing::warn!(url = %target, "could not update page cache: {e}");
    }
}

/// The cache keeps the complete text. Clip only the returned page and keep
/// document offsets in consumed source characters, before hint/marker text.
fn limit_page(page: &mut PageResult, max_chars: usize, doc_offset: Option<usize>) {
    let clipped = truncated_prefix(&page.content, max_chars);
    let mut changed = clipped.is_some();
    let offset = clipped.map(|(content, consumed)| {
        page.content = content;
        page.truncated = true;
        consumed
    });
    if page.method == FetchMethod::Document && page.truncated && !page.content.contains("doc.read")
    {
        let consumed = offset
            .or(doc_offset)
            .unwrap_or_else(|| page.content.chars().count());
        page.content.push_str(&format_doc_pagination_hint(
            &page.url,
            consumed.min(page.total_chars),
            page.total_chars,
        ));
        changed = true;
    }
    if changed {
        page.tokens_estimated = estimate_tokens(&page.content);
    }
}

async fn build_asset_outcome(
    url: &str,
    resp: HttpBytes,
    inline_image: bool,
    max_response_bytes: u64,
    cx: &CallCx,
) -> Result<FetchOutcome, FsmError> {
    if resp.truncated {
        return Err(FsmError::MaxBytesExceeded(max_response_bytes));
    }
    let media_type = resp
        .media_type()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let bytes_len = resp.body.len() as u64;
    let hash = sha256_hex(&resp.body);
    let (width, height) = if media_type.starts_with("image/") {
        image_dimensions(&resp.body)
    } else {
        (None, None)
    };

    if inline_image && media_type.starts_with("image/") {
        if bytes_len > MAX_INLINE_IMAGE_BYTES {
            return Err(FsmError::BudgetExceeded(format!(
                "image is {} ({bytes_len} bytes), exceeding the {} inline image cap; use web.download instead",
                human_size(bytes_len),
                human_size(MAX_INLINE_IMAGE_BYTES)
            )));
        }
        let handle_id = format!("img-{}", &hash[..12]);
        let binary = BinaryHandle::new(handle_id.clone(), media_type.clone(), resp.body);
        {
            let mut images = cx.images.lock().await;
            if !images.contains_key(&handle_id) {
                if images.len() >= MAX_INLINE_IMAGES_PER_EXEC {
                    return Err(FsmError::BudgetExceeded(format!(
                        "inline image limit of {MAX_INLINE_IMAGES_PER_EXEC} per exec reached; use web.download instead"
                    )));
                }
                let current_total: u64 = images.values().map(|h| h.bytes.len() as u64).sum();
                if current_total.saturating_add(bytes_len) > MAX_INLINE_IMAGE_TOTAL_BYTES {
                    return Err(FsmError::BudgetExceeded(format!(
                        "inline image total budget of {} per exec exceeded; use web.download instead",
                        human_size(MAX_INLINE_IMAGE_TOTAL_BYTES)
                    )));
                }
                images.insert(handle_id, binary.clone());
            }
        }
        let mut meta = InlineImageMeta::new(url, media_type, bytes_len, hash);
        meta.width = width;
        meta.height = height;
        return Ok(FetchOutcome::InlineImage { meta, binary });
    }

    let name = Url::parse(url)
        .ok()
        .and_then(|u| {
            u.path()
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| url.to_owned());

    let mut bits = vec![
        format!("**{name}**"),
        media_type.clone(),
        human_size(bytes_len),
    ];
    if let (Some(w), Some(h)) = (width, height) {
        bits.push(format!("{w}×{h}px"));
    }
    let mut summary = bits.join(" · ");
    if !inline_image && media_type.starts_with("image/") {
        summary.push_str(
            "\n\nBytes not included. Call `web.fetch` again with `{inlineImage: true}` to \
             pass the image itself to a vision-capable model.",
        );
    }

    let mut page = PageResult::new(url, name, summary, FetchMethod::Asset);
    page.media_type = Some(media_type);
    page.bytes = Some(bytes_len);
    page.width = width;
    page.height = height;
    page.sha256 = Some(hash);
    page.retrieved_at = now_rfc3339();
    Ok(FetchOutcome::Page(page))
}

async fn fetch_as_document(
    service: &FetchService,
    requested: &str,
    response: Option<(HttpBytes, Instant)>,
    max_age_s: Option<u64>,
    writer: &PendingWrite,
    cx: &CallCx,
) -> Result<FetchOutcome, FsmError> {
    let deps = &service.deps;
    let max_chars = deps.cfg.max_content_chars;
    let slice = service
        .docs
        .read_for_fetch(requested, max_chars, response, max_age_s, cx)
        .await?;
    let destination = canonical_cache_key(slice.final_url.as_deref().unwrap_or(requested));
    let mut page = PageResult::new(
        destination,
        slice.title.unwrap_or_default(),
        slice.content,
        FetchMethod::Document,
    );
    page.total_chars = page.total_chars.max(slice.total_chars);
    page.truncated = slice.truncated;
    page.retrieved_at = now_rfc3339();
    update_page_cache(
        requested,
        &page.url,
        (!page.truncated).then_some(&page),
        deps,
        writer,
    )
    .await;
    limit_page(&mut page, max_chars, Some(slice.returned_chars));
    record_fetched_host(&page.url, cx).await;
    Ok(FetchOutcome::Page(page))
}

/// Core `web.fetch` implementation.
pub async fn fetch_page(
    service: &FetchService,
    raw_url: &str,
    opts: FetchOpts,
    cx: &CallCx,
) -> Result<FetchOutcome, FsmError> {
    let deps = &service.deps;
    // 1. Validate scheme (http(s) ONLY) + offline SSRF layers 1–3 BEFORE gnews or cache.
    check_http_url_offline(raw_url, deps)?;
    let mut url = raw_url.trim().to_owned();

    // 2. Explicit browser mode: 1.0 ships P1 stub only (check BEFORE spending gnews requests).
    if opts.render == RenderMode::Browser {
        return Err(FsmError::BrowserUnavailable(
            "Browser rendering is not available in 1.0 (planned for P1). \
             Retry with render: \"http\" or \"auto\"."
                .into(),
        ));
    }

    let writer = service.page_writes.claim_pending();

    // 3. Best-effort Google News batchexecute URL resolution (single-flight + 2048 memo).
    //    Skipped when tainted under M6 so no batchexecute RPC or arbitrary publisher host is hit.
    if !cx.is_tainted()
        && is_google_news_url(&url)
        && let Some(resolved) = service.gnews.resolve(&url, deps, cx).await
    {
        url = resolved;
        // Re-check offline SSRF layers 1–3 on the resolved publisher URL BEFORE cache lookup!
        check_http_url_offline(&url, deps)?;
    }

    let req_key = url.as_str();

    // 4. Page cache lookup (skipped when force_refresh, inline_image, or max_age_hours <= 0).
    let max_age_s = if opts.force_refresh {
        Some(0)
    } else {
        opts.max_age_hours.map(fsm_core::max_age_seconds)
    };
    if !opts.inline_image
        && max_age_s != Some(0)
        && let Some(mut cached) = cx
            .wait_for(cached_page(deps.store.as_ref(), req_key, max_age_s))
            .await??
    {
        if cached.url != req_key {
            check_http_url_offline(&cached.url, deps)?;
        }
        limit_page(&mut cached, deps.cfg.max_content_chars, None);
        cached.method = FetchMethod::Cache;
        if cached.cache_age_s.is_none() && !cached.retrieved_at.is_empty() {
            cached.cache_age_s = cache_age_from_rfc3339(&cached.retrieved_at);
        }
        record_fetched_host(&cached.url, cx).await;
        return Ok(FetchOutcome::Page(cached));
    }

    // 5. Enforce M6 taint rule BEFORE acquiring fetch limiter or starting any outbound transfer.
    check_tainted_host(&url, cx).await?;

    // 6. Global outbound fetch pacing (never applied to cache hits or rejected URLs).
    if let Some(limiter) = &service.fetch_limiter {
        limiter.acquire("fetch", cx).await?;
    }

    // 7. Route PDF/Office URLs to DocApi before downloading as text.
    if is_document_url(&url) {
        return fetch_as_document(service, req_key, None, max_age_s, &writer, cx).await;
    }

    // 8. Use the plain profile for image URLs, Chrome for web pages.
    let asset = is_asset_url(&url);
    let headers = [
        (
            "Accept".to_owned(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_owned(),
        ),
        (
            "Accept-Language".to_owned(),
            deps.cfg.accept_language.clone(),
        ),
    ];
    let started = Instant::now();
    let (final_url, resp) = send_get_with_redirects(
        &url,
        if asset { &[] } else { &headers },
        if asset {
            TransportProfile::Plain
        } else {
            TransportProfile::Chrome
        },
        deps.cfg.max_response_bytes,
        "fetch",
        deps,
        cx,
    )
    .await?;

    if resp.status == 429 {
        return Err(FsmError::RateLimited {
            source_id: host_of(&final_url),
            retry_after_s: parse_retry_after(&resp),
        });
    }
    if !resp.is_success() {
        return Err(FsmError::upstream(
            "fetch",
            Some(resp.status),
            format!("HTTP {} fetching {final_url}", resp.status),
        ));
    }

    let final_url = canonical_cache_key(&final_url);
    let media = resp.media_type().unwrap_or_default();
    // Reuse the response even when only the content type revealed the format.
    if !asset && is_document_ctype(&media) {
        return fetch_as_document(
            service,
            req_key,
            Some((resp, started)),
            max_age_s,
            &writer,
            cx,
        )
        .await;
    }
    if asset || is_asset_ctype(&media) {
        let outcome = build_asset_outcome(
            &final_url,
            resp,
            opts.inline_image,
            deps.cfg.max_response_bytes,
            cx,
        )
        .await?;
        update_page_cache(req_key, &final_url, None, deps, &writer).await;
        record_fetched_host(&final_url, cx).await;
        return Ok(outcome);
    }

    let raw_ctype = resp.header("content-type").unwrap_or("");
    let resp_truncated = resp.truncated;
    let decoded = decode_body(&resp.body, raw_ctype, Some(&final_url));
    if decoded.is_empty() {
        return Err(FsmError::upstream(
            "fetch",
            Some(resp.status),
            format!("empty response for {final_url}"),
        ));
    }

    // Only HTML/XML payloads go through trafilatura/dom_smoothie extraction.
    // JSON, plain text, CSV, etc. are returned VERBATIM.
    let is_markup = media.contains("html") || media.contains("xml");
    let (title, full_md, author, published_date, sitename, html_truncated) = if is_markup {
        let html_in = decoded;
        let url_in = final_url.clone();
        let extracted =
            run_html_blocking("extract_task", move || extract_html(&html_in, &url_in)).await?;
        (
            extracted.title,
            extracted.markdown,
            extracted.author,
            extracted.published_date,
            extracted.sitename,
            extracted.truncated,
        )
    } else {
        (String::new(), decoded, None, None, None, false)
    };

    let mut page = PageResult::new(&final_url, title, full_md, FetchMethod::Http);
    page.truncated = resp_truncated || html_truncated;
    page.author = author;
    page.published_date = published_date;
    page.sitename = sitename;
    page.media_type = (!media.is_empty()).then_some(media);
    page.retrieved_at = now_rfc3339();
    update_page_cache(req_key, &final_url, Some(&page), deps, &writer).await;
    limit_page(&mut page, deps.cfg.max_content_chars, None);
    record_fetched_host(&final_url, cx).await;
    Ok(FetchOutcome::Page(page))
}

/// Convert any `FetchOutcome` into a `PageResult` (used by `fetch_batch`).
pub fn outcome_to_page(outcome: FetchOutcome) -> PageResult {
    match outcome {
        FetchOutcome::Page(p) => p,
        FetchOutcome::InlineImage { meta, .. } => {
            let mut summary = format!(
                "**{}** · {} · {}",
                meta.url,
                meta.media_type,
                human_size(meta.bytes)
            );
            if let (Some(w), Some(h)) = (meta.width, meta.height) {
                summary.push_str(&format!(" · {w}×{h}px"));
            }
            let mut p = PageResult::new(&meta.url, &meta.url, summary, FetchMethod::Asset);
            p.media_type = Some(meta.media_type);
            p.bytes = Some(meta.bytes);
            p.width = meta.width;
            p.height = meta.height;
            p.sha256 = Some(meta.sha256);
            p.retrieved_at = now_rfc3339();
            p
        }
        _ => PageResult::default(),
    }
}

/// Concurrent batch fetch (`web.fetchBatch`, ≤ 20 URLs, ≤ 8 concurrent).
///
/// Returns exactly `urls.len()` entries in input order. Per-URL errors (including
/// `UnsafeUrl` or upstream HTTP failures) are recorded in-place as placeholder
/// entries (`[fetch failed: ...]`) so valid siblings are never dropped; only
/// `BudgetExceeded` and exec cancellation abort the batch.
pub async fn fetch_batch_pages(
    service: &FetchService,
    urls: Vec<String>,
    opts: FetchOpts,
    max_concurrency: u8,
    cx: &CallCx,
) -> Result<Vec<PageResult>, FsmError> {
    if urls.len() > MAX_BATCH_URLS {
        return Err(FsmError::invalid(format!(
            "fetchBatch accepts at most {MAX_BATCH_URLS} URLs, got {}",
            urls.len()
        )));
    }
    if urls.is_empty() {
        return Ok(Vec::new());
    }
    if cx.cancel.is_cancelled() {
        return Err(FsmError::Timeout(0));
    }

    let conc = if max_concurrency == 0 {
        MAX_BATCH_CONCURRENCY
    } else {
        max_concurrency.min(MAX_BATCH_CONCURRENCY)
    } as usize;
    // One request per distinct input, even for a forced refresh. Keep the
    // original order for scheduling and for reporting per-URL errors.
    let mut first = HashMap::new();
    let mut copies = Vec::new();
    let mut unique = Vec::with_capacity(urls.len());
    for (index, url) in urls.iter().enumerate() {
        let key = url.split_once('#').map_or(url.as_str(), |(base, _)| base);
        if let Some(&original) = first.get(key) {
            copies.push((index, original));
        } else {
            first.insert(key, index);
            unique.push(index);
        }
    }
    let mut pending = stream::iter(unique)
        .map(|index| {
            let url = &urls[index];
            let opts = opts.clone();
            async move {
                let result = fetch_page(service, url, opts, cx).await;
                (index, url, result)
            }
        })
        .buffer_unordered(conc);
    let mut pages = vec![PageResult::default(); urls.len()];
    while let Some((index, url, result)) = cx.wait_for(pending.next()).await? {
        pages[index] = match result {
            Ok(outcome) => outcome_to_page(outcome),
            Err(e @ FsmError::BudgetExceeded(_)) => return Err(e),
            Err(e @ FsmError::Timeout(0)) if cx.cancel.is_cancelled() => return Err(e),
            Err(e) => {
                tracing::warn!("fetchBatch entry failed for {url}: {e}");
                let mut placeholder =
                    PageResult::new(url, "", format!("[fetch failed: {e}]"), FetchMethod::Http);
                placeholder.retrieved_at = now_rfc3339();
                placeholder
            }
        };
    }
    for (index, original) in copies {
        pages[index] = pages[original].clone();
    }
    Ok(pages)
}
