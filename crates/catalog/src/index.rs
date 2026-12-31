//! In-memory BM25 + ID prefix + EN/ZH synonym + `rapidfuzz` catalog index.

use crate::synonyms::SynonymMap;
use crate::tokenizer::CatalogTokenizer;
use bm25::{EmbedderBuilder, TokenEmbedder, Tokenizer};
use fsm_core::{
    AuthMode, CatalogDetail, CatalogHit, CatalogParamDoc, CatalogQuery, FsmError, HostFn,
    OpAuthOverride, OpDecl, Param, PoolRole, ProtocolAdapter, Registry, ReturnKind, SourceDecl,
    scopes,
};
use rapidfuzz::distance::indel;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Source,
    Protocol,
    Api,
}

impl EntryKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Protocol => "protocol",
            Self::Api => "api",
        }
    }

    fn sort_priority(self) -> u8 {
        match self {
            Self::Source => 0,
            Self::Protocol => 1,
            Self::Api => 2,
        }
    }
}

pub(crate) struct CatalogEntry {
    pub(crate) id: String,
    pub(crate) kind: EntryKind,
    pub(crate) summary: String,
    pub(crate) signature: String,
    pub(crate) example: String,
    pub(crate) auth: String,
    /// If present, only the listed operations work without a key (empty = none).
    keyless_ops: Option<Vec<OpDecl>>,
    /// A general paper index, as opposed to an author, venue or funding registry.
    paper_index: bool,
    pub(crate) tier: u8,
    pub(crate) scopes: Vec<String>,
    pub(crate) caps: Vec<String>,
    pub(crate) op_names: Vec<String>,
    pub(crate) params: Vec<CatalogParamDoc>,
    pub(crate) home_url: Option<String>,
    /// Lowercased searchable identity strings (`id`, `name`, `aliases`) for prefix & fuzzy matching.
    id_lower: String,
    name_lower: String,
    aliases_lower: Vec<String>,
    fuzzy_keys: Vec<String>,
}

pub(crate) struct CatalogIndex {
    entries: Vec<CatalogEntry>,
    by_id: HashMap<String, usize>,
    ranking: LazyLock<Ranking, Box<dyn FnOnce() -> Ranking + Send + Sync>>,
}

struct Ranking {
    bm25: CatalogBm25,
    tokenizer: CatalogTokenizer,
    synonyms: SynonymMap,
}

/// The corpus has already been split, normalized and stemmed to determine avgdl.
#[derive(Default)]
struct StemmedWords;

impl Tokenizer for StemmedWords {
    fn tokenize(&self, text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }
}

struct CatalogBm25 {
    postings: HashMap<u32, Vec<(usize, f32)>>,
}

impl CatalogBm25 {
    fn build(mut docs: Vec<String>, tokenizer: &CatalogTokenizer) -> Self {
        let mut total = 0;
        // Documents repeat IDs, aliases and scope synonyms to weight fields.
        // Stem each distinct word once, keeping every occurrence for BM25.
        let mut stems = HashMap::new();
        for text in &mut docs {
            let tokens = CatalogTokenizer::raw_terms(text);
            total += tokens.len();
            text.clear();
            for token in tokens {
                let stem = stems
                    .entry(token)
                    .or_insert_with_key(|word| tokenizer.stem_word(word));
                text.push_str(stem);
                text.push(' ');
            }
        }
        let n = docs.len();
        let avgdl = (total as f64 / n.max(1) as f64) as f32;
        let embedder = EmbedderBuilder::<u32, StemmedWords>::with_avgdl(avgdl)
            .k1(1.5)
            .b(0.35)
            .build();
        let mut postings: HashMap<u32, Vec<(usize, f32)>> = HashMap::new();
        for (id, text) in docs.into_iter().enumerate() {
            // The embedder includes term frequency in every occurrence's weight.
            // Like Scorer::score, take only the first occurrence per document.
            for term in embedder.embed(&text).0 {
                let list = postings.entry(term.index).or_default();
                if list.last().is_none_or(|&(doc, _)| doc != id) {
                    list.push((id, term.value));
                }
            }
        }
        // bm25 2.3 Scorer::idf depends only on the immutable corpus. Fold it
        // into the postings once so queries only sum weights in token order.
        for list in postings.values_mut() {
            let df = list.len() as f32;
            let idf = (1.0 + (n as f32 - df + 0.5) / (df + 0.5)).ln();
            for (_, score) in list {
                *score *= idf;
            }
        }
        Self { postings }
    }

    fn hits(&self, stem: &str) -> &[(usize, f32)] {
        self.postings
            .get(&u32::embed(stem))
            .map_or(&[], Vec::as_slice)
    }
}

impl CatalogIndex {
    pub(crate) fn build(reg: &Registry, host_api: &'static [HostFn]) -> Self {
        let mut entries = Vec::new();
        let mut docs = Vec::new();

        for src in reg.all() {
            let decl = src.decl();
            let (entry, doc_text) = Self::entry_from_source(decl);
            docs.push(doc_text);
            entries.push(entry);
        }

        for proto in reg.protocols() {
            let (entry, doc_text) = Self::entry_from_protocol(proto.as_ref());
            docs.push(doc_text);
            entries.push(entry);
        }

        for host_fn in host_api {
            let (entry, doc_text) = Self::entry_from_host_fn(host_fn);
            docs.push(doc_text);
            entries.push(entry);
        }

        let mut by_id = HashMap::with_capacity(entries.len());
        for (idx, entry) in entries.iter_mut().enumerate() {
            // Source IDs precede protocol kinds if both use the same spelling.
            by_id.entry(entry.id_lower.clone()).or_insert(idx);
            entry.fuzzy_keys.sort_unstable();
            entry.fuzzy_keys.dedup();
        }

        Self {
            entries,
            by_id,
            // Describing an operation and listing the catalog only need metadata.
            // The first free-text search consumes the documents to build postings.
            ranking: LazyLock::new(Box::new(move || {
                let tokenizer = CatalogTokenizer::new();
                Ranking {
                    bm25: CatalogBm25::build(docs, &tokenizer),
                    synonyms: SynonymMap::build(&tokenizer),
                    tokenizer,
                }
            })),
        }
    }

    fn entry_from_source(decl: &SourceDecl) -> (CatalogEntry, String) {
        let primary_op = decl.op("search").or_else(|| decl.ops.first());
        let signature = format_source_signature(&decl.id, &decl.ops, primary_op);
        let example = format_source_example(&decl.id, primary_op);
        let auth = format_source_auth(decl, None);
        let keyless_ops = (matches!(decl.auth, AuthMode::RequiredKey { .. } | AuthMode::Login)
            || decl.ops.iter().any(|op| decl.requires_auth(op)))
        .then(|| {
            decl.ops
                .iter()
                .filter(|op| !decl.requires_auth(op))
                .cloned()
                .collect()
        });
        let caps: Vec<String> = decl.caps.iter().map(|c| c.as_str().to_owned()).collect();
        let op_names: Vec<String> = decl.ops.iter().map(|o| o.name.clone()).collect();
        let params: Vec<CatalogParamDoc> = primary_op
            .map(|o| o.params.iter().map(param_to_doc).collect())
            .unwrap_or_default();

        let id_spaced = decl.id.replace('_', " ");
        let mut text_parts = Vec::with_capacity(16);
        // Field weighting via controlled repetition: id (3x), name (2x), aliases (2x), scopes/caps (2x)
        for _ in 0..3 {
            text_parts.push(decl.id.clone());
            text_parts.push(id_spaced.clone());
        }
        for _ in 0..2 {
            text_parts.push(decl.name.clone());
            for a in &decl.aliases {
                text_parts.push(a.clone());
            }
            for s in &decl.scopes {
                text_parts.push(s.replace('.', " "));
                if let Some(def) = scopes::get(s) {
                    for syn in def.synonyms {
                        text_parts.push((*syn).to_owned());
                    }
                }
            }
            for c in &caps {
                text_parts.push(c.clone());
            }
        }
        text_parts.push(decl.summary.clone());
        for op in &decl.ops {
            text_parts.push(op.name.clone());
            text_parts.push(op.summary.clone());
        }
        let doc_text = text_parts.join(" ");
        let id_lower = decl.id.to_lowercase();
        let name_lower = decl.name.to_lowercase();
        let aliases_lower: Vec<String> = decl
            .aliases
            .iter()
            .map(|a| a.trim().to_lowercase())
            .collect();
        let mut fuzzy_keys = vec![id_lower.clone(), id_spaced, name_lower.clone()];
        fuzzy_keys.extend(aliases_lower.iter().cloned());

        let entry = CatalogEntry {
            id: decl.id.clone(),
            kind: EntryKind::Source,
            name_lower,
            aliases_lower,
            summary: decl.summary.clone(),
            signature,
            example,
            auth,
            keyless_ops,
            paper_index: decl
                .op("search")
                .is_some_and(|op| op.returns == ReturnKind::Works)
                && decl.scopes.first().is_some_and(|s| s == "academic")
                && (decl.pool_role == PoolRole::Default
                    || decl.has_cap(fsm_core::Capability::Graph)),
            tier: decl.tier,
            scopes: decl.scopes.clone(),
            caps,
            op_names,
            params,
            home_url: decl.home_url.clone(),
            id_lower,
            fuzzy_keys,
        };
        (entry, doc_text)
    }

    fn entry_from_protocol(adapter: &dyn ProtocolAdapter) -> (CatalogEntry, String) {
        let kind = adapter.kind();
        let ops = adapter.ops();
        let primary_op = ops
            .iter()
            .find(|o| o.name == "search")
            .or_else(|| ops.first());
        let op_names: Vec<String> = ops.iter().map(|o| o.name.clone()).collect();
        let ops_union = if op_names.is_empty() {
            "search".to_owned()
        } else {
            op_names.join("|")
        };
        let params_sig = primary_op.map(format_params_ts).unwrap_or_default();
        let signature = format!(
            "source.protocol({kind:?}, baseUrl: string, op: \"{ops_union}\", params?: {{ {params_sig} }})"
        );
        let example = match primary_op {
            Some(op) => {
                let sample = sample_params_json(op);
                format!(
                    "source.protocol({kind:?}, \"https://example.org\", {:?}, {sample})",
                    op.name
                )
            }
            None => format!("source.protocol({kind:?}, \"https://example.org\", \"search\", {{}})"),
        };

        let summary = match primary_op {
            Some(op) if !op.summary.is_empty() => {
                format!(
                    "Generic {kind} protocol adapter (ops: {}). {}",
                    op_names.join(", "),
                    op.summary
                )
            }
            _ => format!(
                "Generic {kind} protocol adapter (ops: {}).",
                op_names.join(", ")
            ),
        };

        let mut caps = Vec::new();
        for op in ops {
            let cap = match op.name.as_str() {
                "search" | "query" => "search",
                "list" | "list_records" | "list_sets" | "latest" | "products" => "harvest",
                _ => "lookup",
            };
            if !caps.iter().any(|c| c == cap) {
                caps.push(cap.to_owned());
            }
        }
        let params: Vec<CatalogParamDoc> = primary_op
            .map(|o| o.params.iter().map(param_to_doc).collect())
            .unwrap_or_default();

        let kind_spaced = kind.replace('_', " ");
        let mut text_parts = vec![
            kind.to_owned(),
            kind.to_owned(),
            kind.to_owned(),
            kind_spaced.clone(),
            kind_spaced.clone(),
            "protocol adapter generic".to_owned(),
            summary.clone(),
        ];
        for op in ops {
            text_parts.push(op.name.clone());
            text_parts.push(op.summary.clone());
            for p in &op.params {
                text_parts.push(p.name.clone());
                text_parts.push(p.doc.clone());
            }
        }
        let doc_text = text_parts.join(" ");
        let id_lower = kind.to_lowercase();
        let fuzzy_keys = vec![id_lower.clone(), kind_spaced.to_lowercase()];

        let entry = CatalogEntry {
            id: kind.to_owned(),
            kind: EntryKind::Protocol,
            name_lower: format!("{kind} protocol"),
            aliases_lower: vec![kind_spaced],
            summary,
            signature,
            example,
            auth: "keyless".to_owned(),
            keyless_ops: None,
            paper_index: false,
            tier: 1,
            scopes: vec!["protocol".to_owned()],
            caps,
            op_names,
            params,
            home_url: None,
            id_lower,
            fuzzy_keys,
        };
        (entry, doc_text)
    }

    fn entry_from_host_fn(host_fn: &HostFn) -> (CatalogEntry, String) {
        let ns = host_fn.namespace();
        let short_name = host_fn
            .name
            .split_once('.')
            .map_or(host_fn.name, |(_, f)| f);
        let id_spaced = host_fn.name.replace('.', " ");
        let mut caps = vec!["api".to_owned()];
        if host_fn.is_prelude_sync {
            caps.push("prelude".to_owned());
        } else {
            caps.push("exec".to_owned());
        }

        // Omit `host_fn.example` from BM25 indexing so illustrative example arguments
        // (e.g. `catalog.search("clinical trials")`) do not hijack unrelated domain queries.
        // Repeat `host_fn.doc` 2x to balance source entries' 2x `name`/`aliases`/`caps` weighting.
        let doc_text = format!(
            "{0} {0} {0} {1} {1} {2} {2} {3} {3} {4} api host exec",
            host_fn.name, id_spaced, short_name, host_fn.doc, host_fn.sig
        );
        let id_lower = host_fn.name.to_lowercase();
        let fuzzy_keys = vec![
            id_lower.clone(),
            id_spaced.to_lowercase(),
            short_name.to_lowercase(),
        ];

        let entry = CatalogEntry {
            id: host_fn.name.to_owned(),
            kind: EntryKind::Api,
            name_lower: id_lower.clone(),
            aliases_lower: vec![short_name.to_lowercase()],
            summary: host_fn.doc.to_owned(),
            signature: host_fn.sig.to_owned(),
            example: host_fn.example.to_owned(),
            auth: "keyless".to_owned(),
            keyless_ops: None,
            paper_index: false,
            tier: 1,
            scopes: vec![ns.to_owned()],
            caps,
            op_names: vec![short_name.to_owned()],
            params: parse_sig_params(host_fn.sig),
            home_url: None,
            id_lower,
            fuzzy_keys,
        };
        (entry, doc_text)
    }

    pub(crate) fn search(&self, q: &CatalogQuery) -> Vec<CatalogHit> {
        let limit = if q.limit == 0 { 10 } else { q.limit as usize };
        let filter = CatalogFilter::new(q);
        let query = q.query.trim();
        if query.is_empty() {
            let mut entries: Vec<_> = self.entries.iter().filter(|e| filter.matches(e)).collect();
            sort_top(&mut entries, limit, |a, b| {
                a.kind
                    .sort_priority()
                    .cmp(&b.kind.sort_priority())
                    .then_with(|| a.tier.cmp(&b.tier))
                    .then_with(|| a.id.cmp(&b.id))
            });
            return entries.into_iter().map(|entry| filter.hit(entry)).collect();
        }

        let lower = query.to_lowercase();
        let exact = self.by_id.get(&lower).copied();
        if limit == 1
            && let Some(idx) = exact
            && filter.matches(&self.entries[idx])
        {
            return vec![filter.hit(&self.entries[idx])];
        }
        let eligible: Vec<bool> = self.entries.iter().map(|e| filter.matches(e)).collect();
        let analyzed = self.ranking.tokenizer.analyze_terms(query);
        let mut ranked = self.rank(&lower, &analyzed, &eligible);
        sort_top(&mut ranked, limit, |a, b| {
            (Some(b.0) == exact)
                .cmp(&(Some(a.0) == exact))
                .then_with(|| self.rank_order(a, b))
        });
        let mut selected: Vec<usize> = ranked.into_iter().map(|(i, _)| i).collect();
        // A fully matched identity is not a misspelling. Padding "ctgov" with
        // every vaguely similar .gov domain obscures the actual alias match.
        if selected.len() < limit
            && !selected.iter().any(|&idx| {
                let entry = &self.entries[idx];
                entry.id_lower == lower
                    || entry.name_lower == lower
                    || entry.aliases_lower.contains(&lower)
            })
        {
            let mut remaining = eligible;
            for &idx in &selected {
                remaining[idx] = false;
            }
            selected.extend(self.fuzzy_fallback(&lower, |i| remaining[i], limit - selected.len()));
        }
        selected
            .into_iter()
            .map(|idx| filter.hit(&self.entries[idx]))
            .collect()
    }

    fn rank_order(&self, a: &(usize, f64), b: &(usize, f64)) -> std::cmp::Ordering {
        b.1.total_cmp(&a.1)
            .then_with(|| self.entries[a.0].tier.cmp(&self.entries[b.0].tier))
            .then_with(|| self.entries[a.0].id.cmp(&self.entries[b.0].id))
            .then_with(|| a.0.cmp(&b.0))
    }

    fn rank(
        &self,
        lower: &str,
        analyzed: &[(String, String)],
        eligible: &[bool],
    ) -> Vec<(usize, f64)> {
        // Preserve query multiplicity and f32 addition order used by bm25::Scorer.
        let ranking = &*self.ranking;
        let mut literal = vec![0.0f32; self.entries.len()];
        let mut unique_stems = HashSet::new();
        let mut concepts = Vec::new();
        let mut repeated = false;
        for (_, stem) in analyzed {
            let postings = ranking.bm25.hits(stem);
            for &(idx, score) in postings {
                literal[idx] += score;
            }
            if unique_stems.contains(stem.as_str()) {
                repeated = true;
                continue;
            }
            let syns = ranking.synonyms.expand(stem);
            // Ignore unindexed CJK boundary grams (e.g. 象数 in 气象数据).
            if postings.is_empty() && syns.is_empty() && stem.chars().any(crate::tokenizer::is_cjk)
            {
                continue;
            }
            concepts.push((stem.as_str(), syns));
            unique_stems.insert(stem.as_str());
        }
        if concepts.is_empty() {
            concepts.extend(analyzed.iter().map(|(_, stem)| (stem.as_str(), Vec::new())));
        }

        let mut scores: Vec<_> = literal
            .into_iter()
            .map(|score| EntryScore {
                value: f64::from(score),
                ..EntryScore::default()
            })
            .collect();
        let has_domain = concepts.iter().any(|(stem, _)| !generic_modifier(stem));
        let single = concepts.len() <= 1 && !repeated;
        let syn_scale = if single { 3.5 } else { 2.4 };
        let mut seen = HashSet::new();
        let mut max_weight = 0.0f64;
        let mut matches = vec![ConceptMatch::default(); self.entries.len()];
        let mut touched = Vec::new();
        for (stem, synonyms) in &concepts {
            // Deduplicate a concept once for both expansion and coverage, using
            // the first term's modifiers and preserving synonym scoring order.
            let mut key: Vec<_> = synonyms.iter().map(String::as_str).collect();
            key.push(stem);
            key.sort_unstable();
            if !seen.insert(key) {
                continue;
            }
            let mut max_synonym = 0.0f32;
            for token in std::iter::once(*stem).chain(synonyms.iter().map(String::as_str)) {
                for &(idx, score) in ranking.bm25.hits(token) {
                    let m = &mut matches[idx];
                    if m.terms == 0 {
                        touched.push(idx);
                    }
                    m.terms += 1;
                    if token != *stem && eligible[idx] {
                        m.synonym_score += score;
                        max_synonym = max_synonym.max(m.synonym_score);
                    }
                }
            }
            // Specificity uses the full corpus; normalization only uses results
            // eligible after scope, capability and key filters.
            let generic = generic_modifier(stem);
            let weight = if single {
                1.0
            } else {
                let base = if touched.is_empty() {
                    0.5
                } else {
                    let ratio = self.entries.len() as f64 / touched.len() as f64;
                    (ratio.ln() * 0.45).clamp(0.15, 1.8)
                };
                if has_domain && generic {
                    (base * 0.30).min(0.40)
                } else {
                    base
                }
            };
            max_weight = max_weight.max(weight);
            for idx in touched.drain(..) {
                let m = std::mem::take(&mut matches[idx]);
                let score = &mut scores[idx];
                if m.synonym_score > 0.0 {
                    score.value +=
                        f64::from(m.synonym_score) / f64::from(max_synonym) * syn_scale * weight;
                }
                score.covered += 1;
                score.covered_weight += weight;
                if !generic {
                    // Used only when exactly one concept was covered.
                    score.domain_terms = m.terms;
                }
            }
        }
        if seen.len() == 1 && unique_stems.len() >= 2 {
            for stem in &unique_stems {
                for &(idx, _) in ranking.bm25.hits(stem) {
                    scores[idx].literal_hits += 1;
                }
            }
        }
        let wants_search = unique_stems
            .iter()
            .any(|&t| matches!(t, "search" | "find" | "discover" | "检索" | "搜索" | "查询"));
        let wants_citations = unique_stems
            .iter()
            .any(|&t| matches!(t, "cite" | "citat" | "citation" | "引用" | "引文" | "被引"));
        let wants_fulltext = unique_stems.contains("全文") || unique_stems.contains("fulltext");
        // An unqualified paper query should find a service that returns papers.
        // Keep normal term scoring for specific requests like research grants.
        let paper_query = has_domain
            && unique_stems.iter().all(|&t| {
                matches!(
                    t,
                    "academ"
                        | "paper"
                        | "scholar"
                        | "scholarli"
                        | "literatur"
                        | "research"
                        | "学术"
                        | "论文"
                        | "文献"
                        | "search"
                        | "find"
                        | "discover"
                        | "检索"
                        | "搜索"
                        | "查询"
                )
            });
        let mut ranked = Vec::new();
        for (idx, mut s) in scores.into_iter().enumerate() {
            if !eligible[idx] {
                continue;
            }
            let entry = &self.entries[idx];
            s.value += identity_boost(entry, lower, analyzed);
            if s.value == 0.0 {
                continue;
            }
            s.apply_coverage(seen.len(), has_domain, max_weight);
            s.value += match entry.tier {
                1 => 0.35,
                2 => 0.10,
                _ => 0.0,
            };
            if wants_search && entry.caps.iter().any(|c| c == "search") {
                s.value += 0.45;
            }
            if (wants_citations && entry.caps.iter().any(|c| c == "graph"))
                || (wants_fulltext && entry.caps.iter().any(|c| c == "fulltext"))
            {
                s.value += 1.5;
            }
            if paper_query && entry.paper_index {
                s.value += 10.0;
            }
            ranked.push((idx, s.value));
        }
        ranked
    }

    fn fuzzy_fallback(
        &self,
        lower: &str,
        eligible: impl Fn(usize) -> bool,
        needed: usize,
    ) -> Vec<usize> {
        let length = lower.chars().count();
        if length < 2 {
            return Vec::new();
        }
        let threshold = if length >= 5 { 0.58 } else { 0.65 };
        // Match fuzz::ratio exactly. RatioBatchComparator in rapidfuzz 0.5
        // normalizes the LCS by max length instead of the Indel length sum.
        let whole = indel::BatchComparator::new(lower.chars());
        let cutoff = indel::Args::default().score_cutoff(threshold);
        let single_word = length >= 3 && lower.chars().all(char::is_alphanumeric);
        let words: Vec<_> = lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !single_word && w.chars().count() >= 3)
            .map(|w| indel::BatchComparator::new(w.chars()))
            .collect();
        let mut candidates = Vec::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            if !eligible(idx) {
                continue;
            }
            let mut best = 0.0f64;
            for key in &entry.fuzzy_keys {
                if let Some(score) = whole.normalized_similarity_with_args(key.chars(), &cutoff) {
                    best = best.max(score);
                }
                if best == 1.0 {
                    break;
                }
                // Per-query-word best match within a key (e.g. clincal trals).
                let key_words = key
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| !w.is_empty());
                if single_word {
                    for word in key_words.filter(|word| *word != key.as_str()) {
                        if let Some(score) =
                            whole.normalized_similarity_with_args(word.chars(), &cutoff)
                        {
                            best = best.max(score);
                        }
                    }
                } else if !words.is_empty() {
                    let sum: f64 = words
                        .iter()
                        .map(|scorer| {
                            key_words
                                .clone()
                                .map(|w| scorer.normalized_similarity(w.chars()))
                                .fold(0.0, f64::max)
                        })
                        .sum();
                    best = best.max(sum / words.len() as f64);
                }
            }
            if best >= threshold {
                candidates.push((idx, best));
            }
        }
        sort_top(&mut candidates, needed, |a, b| self.rank_order(a, b));
        candidates.into_iter().map(|(i, _)| i).collect()
    }

    pub(crate) fn describe(&self, id: &str, reg: &Registry) -> Result<CatalogDetail, FsmError> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return Err(FsmError::invalid("catalog.describe id must not be empty"));
        }
        let lower = trimmed.to_lowercase();
        let protocol = lower.strip_prefix("protocol:");
        let key = protocol.unwrap_or(&lower);
        if let Some(kind) = protocol {
            if let Some(entry) = self
                .entries
                .iter()
                .find(|e| e.kind == EntryKind::Protocol && e.id == kind)
            {
                return Ok(to_catalog_detail(entry));
            }
        } else if let Some(&idx) = self.by_id.get(key) {
            return Ok(to_catalog_detail(&self.entries[idx]));
        }

        // Canonical IDs and operations win over aliases, including aliases
        // containing dots such as openalex.org and hal.science.
        let operation = key.rsplit_once('.');
        if let Some((head, name)) = operation {
            if protocol.is_none()
                && let Some(src) = reg.get(head)
                && let Some(op) = src.decl().op(name)
            {
                return Ok(describe_source_op(src.decl(), op));
            }
            if let Some(proto) = reg.protocol(head)
                && let Some(op) = proto
                    .ops()
                    .iter()
                    .find(|op| op.name.eq_ignore_ascii_case(name))
            {
                return Ok(describe_protocol_op(proto.as_ref(), op));
            }
        }
        if protocol.is_none() {
            if let Some(src) = reg.find_source(key)? {
                let idx = self.by_id[&src.decl().id];
                return Ok(to_catalog_detail(&self.entries[idx]));
            }
            if let Some((head, name)) = operation
                && let Some(src) = reg.find_source(head)?
                && let Some(op) = src.decl().op(name)
            {
                return Ok(describe_source_op(src.decl(), op));
            }
        }

        let suggestions = self.fuzzy_fallback(
            key,
            |i| protocol.is_none() || self.entries[i].kind == EntryKind::Protocol,
            3,
        );
        let hint = if suggestions.is_empty() {
            "find ids with catalog.search(...)".to_owned()
        } else {
            let names: Vec<&str> = suggestions
                .iter()
                .map(|&i| self.entries[i].id.as_str())
                .collect();
            format!(
                "did you mean: {}? Or run catalog.search(...)",
                names.join(", ")
            )
        };
        Err(FsmError::invalid(format!(
            "unknown catalog id {trimmed:?}; {hint}"
        )))
    }
}

fn sort_top<T>(items: &mut Vec<T>, limit: usize, cmp: impl Fn(&T, &T) -> std::cmp::Ordering) {
    if items.len() > limit {
        items.select_nth_unstable_by(limit, &cmp);
        items.truncate(limit);
    }
    items.sort_unstable_by(cmp);
}

#[derive(Clone, Copy, Default)]
struct ConceptMatch {
    terms: usize,
    synonym_score: f32,
}

#[derive(Default)]
struct EntryScore {
    value: f64,
    covered: usize,
    covered_weight: f64,
    domain_terms: usize,
    literal_hits: usize,
}

impl EntryScore {
    fn apply_coverage(&mut self, concepts: usize, has_domain: bool, max_weight: f64) {
        if concepts < 2 {
            // Multiple literal terms in a single synonym group beat homonyms.
            if self.literal_hits >= 2 {
                self.value += 3.0 * self.literal_hits as f64;
            }
        } else if self.covered == concepts {
            self.value += 4.5 + self.covered_weight * 1.2;
        } else if self.covered > 1 {
            self.value += self.covered_weight * 1.2;
        } else if (has_domain && self.domain_terms == 0)
            || (max_weight >= 1.0 && self.covered_weight < max_weight * 0.45)
        {
            // Only a generic modifier or a low-specificity concept matched.
            self.value *= 0.08;
        } else if self.domain_terms >= 2 {
            self.value += 1.8 * (self.domain_terms.min(4) - 1) as f64;
        }
    }
}

fn generic_modifier(stem: &str) -> bool {
    matches!(
        stem,
        "event"
            | "data"
            | "dataset"
            | "api"
            | "list"
            | "info"
            | "record"
            | "item"
            | "page"
            | "search"
            | "find"
            | "lookup"
            | "queri"
            | "servic"
            | "tool"
            | "数据"
            | "检索"
            | "搜索"
            | "查询"
            | "信息"
    )
}

fn identity_boost(entry: &CatalogEntry, q_lower: &str, analyzed: &[(String, String)]) -> f64 {
    let mut boost = 0.0;
    if entry.id_lower == q_lower {
        boost += 14.0;
    } else if entry.id_lower.starts_with(q_lower) {
        boost += 7.0;
    } else if q_lower.len() >= 3 && entry.id_lower.contains(q_lower) {
        boost += 3.0;
    }

    if entry.name_lower == q_lower {
        boost += 10.0;
    } else if entry.name_lower.starts_with(q_lower) {
        boost += 4.5;
    }

    // Do not let an earlier prefix (e.g. "docker hub") hide a later exact alias ("docker").
    if entry.aliases_lower.iter().any(|a| a == q_lower) {
        boost += 10.0;
    } else if entry.aliases_lower.iter().any(|a| a.starts_with(q_lower)) {
        boost += 4.5;
    }

    if analyzed.len() >= 2 {
        for (raw, _) in analyzed {
            if raw.len() >= 2 && entry.id_lower.starts_with(raw) {
                boost += 1.5;
            }
        }
    }
    boost
}

struct CatalogFilter {
    group: Option<String>,
    capability: Option<String>,
    keyless_only: bool,
}

impl CatalogFilter {
    fn new(q: &CatalogQuery) -> Self {
        let normalized = |s: &str| s.trim().to_ascii_lowercase();
        let group = q
            .group
            .as_deref()
            .map(normalized)
            .filter(|g| !g.is_empty())
            .map(|g| match g.as_str() {
                "source" | "sources" => "source".to_owned(),
                "protocol" | "protocols" => "protocol".to_owned(),
                "api" | "apis" | "host" | "exec" => "api".to_owned(),
                _ => scopes::resolve(&g)
                    .map(|def| def.id.to_owned())
                    .unwrap_or(g),
            });
        let capability = q
            .capability
            .as_deref()
            .map(normalized)
            .filter(|c| !c.is_empty());
        Self {
            group,
            capability,
            keyless_only: q.keyless_only,
        }
    }

    fn matches(&self, entry: &CatalogEntry) -> bool {
        if let Some(group) = self.group.as_deref() {
            let matches = match group {
                "source" | "protocol" | "api" => entry.kind.as_str() == group,
                "academic" if entry.kind == EntryKind::Api => {
                    entry.scopes.iter().any(|s| s == "scholar")
                }
                _ => entry
                    .scopes
                    .iter()
                    .any(|scope| scopes::is_within(scope, group)),
            };
            if !matches {
                return false;
            }
        }
        if self.keyless_only
            && let Some(ops) = &entry.keyless_ops
            && ops.is_empty()
        {
            return false;
        }
        let Some(cap) = self.capability.as_deref() else {
            return true;
        };
        let cap = normalize_cap(cap);
        let matches_op = |name: &str| normalize_cap(name).eq_ignore_ascii_case(cap);
        if entry.op_names.iter().any(|name| matches_op(name)) {
            return !self.keyless_only
                || entry
                    .keyless_ops
                    .as_ref()
                    .is_none_or(|ops| ops.iter().any(|op| matches_op(&op.name)));
        }
        entry.caps.iter().any(|c| c.eq_ignore_ascii_case(cap))
    }

    fn hit(&self, entry: &CatalogEntry) -> CatalogHit {
        let mut hit = to_catalog_hit(entry);
        // Mixed-auth sources must show a callable example and list only the
        // operations available under the requested keyless filter.
        if self.keyless_only
            && let Some(ops) = &entry.keyless_ops
        {
            let cap = self.capability.as_deref().map(normalize_cap);
            let primary = ops
                .iter()
                .find(|op| Some(normalize_cap(&op.name)) == cap)
                .or_else(|| ops.iter().find(|op| op.name == "search"))
                .or_else(|| ops.first());
            hit.signature = format_source_signature(&entry.id, ops, primary);
            hit.example = format_source_example(&entry.id, primary);
            if primary.is_some_and(|op| op.auth == OpAuthOverride::None) {
                hit.auth = "keyless".to_owned();
            }
        }
        hit
    }
}

fn normalize_cap(raw: &str) -> &str {
    match raw {
        "grants" => "grant",
        "patents" => "patent",
        "datasets" => "dataset",
        "authors" => "author",
        "orgs" | "organizations" => "org",
        "venues" => "venue",
        "books" => "book",
        "theses" => "thesis",
        "citations" => "graph",
        _ => raw,
    }
}

fn format_source_auth(decl: &SourceDecl, op: Option<&OpDecl>) -> String {
    let label = match op.map(|o| o.auth) {
        Some(OpAuthOverride::None) => return "keyless".to_owned(),
        Some(OpAuthOverride::Required) => "key",
        _ => match decl.auth {
            AuthMode::RequiredKey { .. } => "key",
            AuthMode::Login => return format!("login({})", decl.id),
            AuthMode::OptionalKey { .. } => "optional",
            _ => return "keyless".to_owned(),
        },
    };
    let envs = decl.key_envs();
    if envs.is_empty() {
        label.to_owned()
    } else {
        format!("{label}({})", envs.join(","))
    }
}

fn format_params_ts(op: &OpDecl) -> String {
    op.params
        .iter()
        .map(|p| {
            let opt = if p.required { "" } else { "?" };
            format!("{}{}: {}", p.name, opt, p.ty.ts_name())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_source_signature(id: &str, ops: &[OpDecl], primary: Option<&OpDecl>) -> String {
    match primary {
        Some(op) => {
            let params = format_params_ts(op);
            let call = format!("source.call(\"{id}.{}\", {{ {params} }})", op.name);
            if ops.len() > 1 {
                let ops: Vec<&str> = ops.iter().map(|o| o.name.as_str()).collect();
                format!("{call} [ops: {}]", ops.join(", "))
            } else {
                call
            }
        }
        None => format!("source.call(\"{id}.search\", {{ query: string }})"),
    }
}

fn format_source_example(id: &str, primary: Option<&OpDecl>) -> String {
    if let Some(op) = primary {
        if let Some(ex) = op.examples.first()
            && !ex.trim().is_empty()
        {
            return ex.clone();
        }
        if let Some(probe) = &op.probe {
            let params_json = serde_json::to_string(&probe.params).unwrap_or_else(|_| "{}".into());
            return format!("source.call(\"{id}.{}\", {params_json})", op.name);
        }
        let sample = sample_params_json(op);
        return format!("source.call(\"{id}.{}\", {sample})", op.name);
    }
    format!("source.call(\"{id}.search\", {{\"query\":\"example\"}})")
}

fn sample_params_json(op: &OpDecl) -> String {
    let mut map = serde_json::Map::new();
    for p in &op.params {
        if p.required {
            let val = match p.ty {
                fsm_core::ParamType::String => Value::String("...".to_owned()),
                fsm_core::ParamType::Int => Value::from(1),
                fsm_core::ParamType::Float => Value::from(1.0),
                fsm_core::ParamType::Bool => Value::Bool(true),
                fsm_core::ParamType::StringArray => Value::Array(vec![Value::String("...".into())]),
                fsm_core::ParamType::Json => Value::Object(serde_json::Map::new()),
                _ => Value::String("...".to_owned()),
            };
            map.insert(p.name.clone(), val);
        }
    }
    Value::Object(map).to_string()
}

fn param_to_doc(p: &Param) -> CatalogParamDoc {
    let mut doc = p.doc.clone();
    if let Some(vals) = &p.enum_values
        && !vals.is_empty()
    {
        if !doc.is_empty() {
            doc.push(' ');
        }
        doc.push_str(&format!("[enum: {}]", vals.join("|")));
    }
    let mut out = CatalogParamDoc::new(&p.name, p.ty.ts_name(), doc);
    out.required = p.required;
    out.default = p.default.clone();
    out.min = p.min;
    out.max = p.max;
    out
}

/// Best-effort parameter extractor from a TypeScript function signature like
/// `fetch(url: string, o?: {render?: string}): Promise<PageResult>`.
fn parse_sig_params(sig: &str) -> Vec<CatalogParamDoc> {
    let Some(open) = sig.find('(') else {
        return Vec::new();
    };
    let rest = &sig[open + 1..];
    let mut depth = 0usize;
    let mut end = None;
    for (i, ch) in rest.char_indices() {
        match ch {
            '(' | '{' | '[' | '<' => depth += 1,
            ')' if depth == 0 => {
                end = Some(i);
                break;
            }
            ')' | '}' | ']' | '>' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let Some(close) = end else {
        return Vec::new();
    };
    let inside = rest[..close].trim();
    if inside.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut d = 0usize;
    let mut segments = Vec::new();
    for (i, ch) in inside.char_indices() {
        match ch {
            '(' | '{' | '[' | '<' => d += 1,
            ')' | '}' | ']' | '>' => d = d.saturating_sub(1),
            ',' if d == 0 => {
                segments.push(inside[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    segments.push(inside[start..].trim());

    for seg in segments {
        if let Some((raw_name, raw_ty)) = seg.split_once(':') {
            let trimmed_name = raw_name.trim();
            let (name, required) = match trimmed_name.strip_suffix('?') {
                Some(n) => (n.trim(), false),
                None => (trimmed_name, true),
            };
            if !name.is_empty() {
                let mut pd = CatalogParamDoc::new(name, raw_ty.trim(), "");
                pd.required = required;
                out.push(pd);
            }
        }
    }
    out
}

fn to_catalog_hit(entry: &CatalogEntry) -> CatalogHit {
    let mut hit = CatalogHit::new(&entry.id, entry.kind.as_str(), &entry.summary);
    hit.signature = entry.signature.clone();
    hit.example = entry.example.clone();
    hit.auth = entry.auth.clone();
    hit.tier = entry.tier;
    hit.health = "ok".to_owned();
    hit
}

fn to_catalog_detail(entry: &CatalogEntry) -> CatalogDetail {
    let mut detail = CatalogDetail::new(to_catalog_hit(entry));
    detail.params = entry.params.clone();
    detail.scopes = entry.scopes.clone();
    detail.caps = entry.caps.clone();
    detail.home_url = entry.home_url.clone();
    detail
}

fn describe_source_op(decl: &SourceDecl, op: &OpDecl) -> CatalogDetail {
    let op_id = format!("{}.{}", decl.id, op.name);
    let summary = if op.summary.is_empty() {
        decl.summary.clone()
    } else {
        op.summary.clone()
    };
    let mut hit = CatalogHit::new(op_id, "source", summary);
    hit.signature = format!(
        "source.call(\"{}.{}\", {{ {} }})",
        decl.id,
        op.name,
        format_params_ts(op)
    );
    hit.example = format_source_example(&decl.id, Some(op));
    hit.auth = format_source_auth(decl, Some(op));
    hit.tier = decl.tier;
    hit.health = "ok".to_owned();

    let mut detail = CatalogDetail::new(hit);
    detail.params = op.params.iter().map(param_to_doc).collect();
    detail.scopes = decl.scopes.clone();
    detail.caps = decl.caps.iter().map(|c| c.as_str().to_owned()).collect();
    detail.home_url = decl.home_url.clone();
    detail
}

fn describe_protocol_op(proto: &dyn ProtocolAdapter, op: &OpDecl) -> CatalogDetail {
    let kind = proto.kind();
    let op_id = format!("{kind}.{}", op.name);
    let mut hit = CatalogHit::new(op_id, "protocol", &op.summary);
    hit.signature = format!(
        "source.protocol({kind:?}, baseUrl: string, {:?}, {{ {} }})",
        op.name,
        format_params_ts(op)
    );
    hit.example = format!(
        "source.protocol({kind:?}, \"https://example.org\", {:?}, {})",
        op.name,
        sample_params_json(op)
    );
    hit.auth = "keyless".to_owned();
    hit.tier = 1;
    hit.health = "ok".to_owned();

    let mut detail = CatalogDetail::new(hit);
    detail.params = op.params.iter().map(param_to_doc).collect();
    detail.scopes = vec!["protocol".to_owned()];
    detail.caps = vec![op.name.clone()];
    detail
}
