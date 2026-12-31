//! Catalog tokenizer: NFKC normalization, camelCase/identifier splitting, Snowball English
//! stemming (via `bm25::DefaultTokenizer`), and CJK character bigrams.

use bm25::{DefaultTokenizer, Language, Tokenizer};
use unicode_normalization::UnicodeNormalization;

/// Minimal stopword list that preserves meaningful 2-letter catalog tokens
/// (`ai`, `ml`, `us`, `uk`, `eu`, `cn`, `jp`, `kr`, `fr`, `de`, `oa`, `ip`, `go`, `qa`).
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "into", "is", "it",
    "its", "of", "on", "or", "that", "the", "this", "to", "via", "with",
];

/// The catalog uses the same normalized terms for indexing and query analysis.
pub(crate) struct CatalogTokenizer {
    en_stemmer: DefaultTokenizer,
}

impl CatalogTokenizer {
    pub(crate) fn new() -> Self {
        let en_stemmer = DefaultTokenizer::builder()
            .language_mode(Language::English)
            .normalization(false) // raw_terms already normalized the entire input.
            .stemming(true)
            .stopwords(false)
            .build();
        Self { en_stemmer }
    }

    /// Stem a single lowercased Latin/ASCII token using `bm25`'s Snowball English stemmer.
    pub(crate) fn stem_word(&self, word: &str) -> String {
        // Keep author lookups apart from the paper-index synonym group.
        // Snowball otherwise folds both "researcher" and "research" to "research".
        if matches!(word, "researcher" | "researchers") {
            return "researcher".to_owned();
        }
        if word.len() <= 2 || !word.is_ascii() {
            return word.to_owned();
        }
        let mut stemmed = self.en_stemmer.tokenize(word);
        if stemmed.len() == 1 && !stemmed[0].is_empty() {
            stemmed.remove(0)
        } else {
            word.to_owned()
        }
    }

    /// Split a text into raw normalized semantic units (Latin/number words + CJK bigrams),
    /// returning `(raw_lower, stemmed)` pairs for Latin words and `(gram, gram)` for CJK.
    pub(crate) fn analyze_terms(&self, input_text: &str) -> Vec<(String, String)> {
        Self::raw_terms(input_text)
            .into_iter()
            .map(|raw| {
                let stem = self.stem_word(&raw);
                (raw, stem)
            })
            .collect()
    }

    pub(crate) fn raw_terms(input_text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut latin_buf = String::new();
        let mut cjk_buf: Vec<char> = Vec::new();

        let flush_latin = |buf: &mut String, out: &mut Vec<String>| {
            if buf.is_empty() {
                return;
            }
            split_camel_case(buf, |part| {
                let lower = part.to_lowercase();
                if !STOPWORDS.contains(&lower.as_str()) {
                    out.push(lower);
                }
            });
            buf.clear();
        };

        let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
            if buf.is_empty() {
                return;
            }
            if buf.len() == 1 {
                out.push(buf[0].to_string());
            } else {
                for w in buf.windows(2) {
                    let mut gram = String::with_capacity(6);
                    gram.push(w[0]);
                    gram.push(w[1]);
                    out.push(gram);
                }
            }
            buf.clear();
        };

        for ch in input_text.nfkc() {
            if is_cjk(ch) {
                flush_latin(&mut latin_buf, &mut out);
                cjk_buf.push(ch);
            } else if ch.is_alphanumeric() {
                flush_cjk(&mut cjk_buf, &mut out);
                latin_buf.push(ch);
            } else {
                flush_latin(&mut latin_buf, &mut out);
                flush_cjk(&mut cjk_buf, &mut out);
            }
        }
        flush_latin(&mut latin_buf, &mut out);
        flush_cjk(&mut cjk_buf, &mut out);
        out
    }
}

/// Split camelCase / PascalCase runs (`fetchBatch` -> `["fetch", "Batch"]`, `HTMLParser` -> `["HTML", "Parser"]`).
fn split_camel_case(word: &str, mut emit: impl FnMut(&str)) {
    let mut chars = word.char_indices().peekable();
    let Some((_, mut prev)) = chars.next() else {
        return;
    };
    let mut start = 0;
    while let Some((i, curr)) = chars.next() {
        let split_here = (prev.is_lowercase() && curr.is_uppercase())
            || (prev.is_uppercase()
                && curr.is_uppercase()
                && chars.peek().is_some_and(|(_, next)| next.is_lowercase()));
        if split_here {
            emit(&word[start..i]);
            start = i;
        }
        prev = curr;
    }
    emit(&word[start..]);
}

/// True for CJK Unified Ideographs, Kana, and Hangul syllables.
pub(crate) fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF   // CJK Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0x20000..=0x2A6DF // CJK Extension B
    )
}
