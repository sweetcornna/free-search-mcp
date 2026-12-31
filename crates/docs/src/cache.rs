//! A small in-process cache of parsed documents, so paginating a document
//! (`doc.read` with increasing `start`) or asking for its outline does not
//! re-download and re-parse it each time.
//!
//! Invariants (tested in `tests/documents.rs`): a local hit is only served
//! after the caller has already set the local-doc taint; a remote hit is
//! only served after `check_url_offline`; a local key includes the file's
//! size and mtime, so an edited file is re-read.

use crate::parsed::ParsedDoc;
use crate::sandbox::FileStamp;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum CacheKey {
    Remote(String),
    Local { path: PathBuf, stamp: FileStamp },
}

struct Entry {
    // One LRU entry per final URL. Each redirect has its own age: refreshing
    // the target does not revalidate the links that used to point to it.
    key: CacheKey,
    aliases: HashMap<String, Instant>,
    doc: Arc<ParsedDoc>,
    at: Instant,
}

impl Entry {
    fn seen_at(&self, key: &CacheKey) -> Option<Instant> {
        if key == &self.key {
            return Some(self.at);
        }
        match key {
            CacheKey::Remote(url) => self.aliases.get(url).copied(),
            CacheKey::Local { .. } => None,
        }
    }

    fn approx_bytes(&self) -> usize {
        self.doc.approx_bytes()
            + self.aliases.len() * size_of::<(String, Instant)>()
            + self.aliases.keys().map(String::len).sum::<usize>()
    }
}

pub(crate) struct ParsedCache {
    entries: Mutex<VecDeque<Entry>>,
    max_entries: usize,
    max_bytes: usize,
    remote_ttl: Duration,
}

impl ParsedCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize, remote_ttl: Duration) -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            max_entries,
            max_bytes,
            remote_ttl,
        }
    }

    pub(crate) fn get(&self, key: &CacheKey) -> Option<Arc<ParsedDoc>> {
        self.get_with_age(key, None)
    }

    pub(crate) fn get_with_age(
        &self,
        key: &CacheKey,
        max_age_s: Option<u64>,
    ) -> Option<Arc<ParsedDoc>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (pos, at) = entries
            .iter()
            .enumerate()
            .find_map(|(pos, e)| e.seen_at(key).map(|at| (pos, at)))?;
        let age = at.elapsed();
        if let CacheKey::Remote(url) = key
            && age >= self.remote_ttl
        {
            if entries[pos].at.elapsed() >= self.remote_ttl {
                entries.remove(pos);
            } else {
                entries[pos].aliases.remove(url);
            }
            return None;
        }
        if max_age_s.is_some_and(|limit| limit == 0 || age.as_secs() > limit) {
            return None;
        }
        // Most recently used at the back.
        let e = entries.remove(pos)?;
        let doc = Arc::clone(&e.doc);
        entries.push_back(e);
        Some(doc)
    }

    pub(crate) fn put(&self, key: CacheKey, doc: Arc<ParsedDoc>) {
        self.put_at(key, doc, Instant::now());
    }

    pub(crate) fn put_at(&self, key: CacheKey, doc: Arc<ParsedDoc>, at: Instant) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut aliases = HashMap::new();
        let key = match &key {
            CacheKey::Remote(requested) => {
                let destination = doc.final_url.as_ref().unwrap_or(requested);
                let target = CacheKey::Remote(destination.clone());
                // A slow download or parse cannot replace a newer refresh.
                if entries.iter().any(|e| {
                    e.seen_at(&key).is_some_and(|seen| seen > at)
                        || e.seen_at(&target).is_some_and(|seen| seen > at)
                }) {
                    return;
                }
                // A -> C only detaches A from B. A fresh B replaces the
                // document shared by every still-valid alias of B.
                entries.retain_mut(|e| {
                    e.aliases.remove(requested);
                    e.aliases.remove(destination);
                    if e.key == target {
                        aliases = std::mem::take(&mut e.aliases);
                        aliases.retain(|_, seen| seen.elapsed() < self.remote_ttl);
                    }
                    e.key != key && e.key != target
                });
                if requested != destination {
                    aliases.insert(requested.clone(), at);
                }
                target
            }
            CacheKey::Local { path, .. } => {
                // A newer stamp of the same local file replaces the old one.
                entries.retain(|e| !matches!(&e.key, CacheKey::Local { path: p, .. } if p == path));
                key
            }
        };
        let entry = Entry {
            key,
            aliases,
            doc,
            at,
        };
        if entry.approx_bytes() > self.max_bytes {
            return;
        }
        entries.push_back(entry);
        let mut total: usize = entries.iter().map(Entry::approx_bytes).sum();
        while entries.len() > self.max_entries || total > self.max_bytes {
            let Some(old) = entries.pop_front() else {
                break;
            };
            total -= old.approx_bytes();
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().map_or(0, |e| e.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::DocFormat;

    fn doc(text: &str) -> Arc<ParsedDoc> {
        Arc::new(ParsedDoc {
            format: DocFormat::Text,
            final_url: None,
            title: None,
            text: text.to_owned(),
            total_chars: text.chars().count(),
            pages: None,
            truncated: false,
            sections: Vec::new(),
            sheets: None,
        })
    }

    #[test]
    fn lru_bounds_entries_and_bytes_and_expires_remote() {
        let c = ParsedCache::new(2, 100, Duration::from_millis(30));
        c.put(CacheKey::Remote("a".into()), doc("aaa"));
        c.put(CacheKey::Remote("b".into()), doc("bbb"));
        assert!(c.get(&CacheKey::Remote("a".into())).is_some()); // a is now most recent
        c.put(CacheKey::Remote("c".into()), doc("ccc"));
        assert!(
            c.get(&CacheKey::Remote("b".into())).is_none(),
            "LRU evicts b"
        );
        assert_eq!(c.len(), 2);
        c.put(CacheKey::Remote("big".into()), doc(&"x".repeat(200)));
        assert!(
            c.get(&CacheKey::Remote("big".into())).is_none(),
            "oversized docs are not cached"
        );
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            c.get(&CacheKey::Remote("a".into())).is_none(),
            "remote entries expire"
        );
    }

    #[test]
    fn local_keys_include_the_file_stamp() {
        let c = ParsedCache::new(4, 1000, Duration::from_secs(60));
        let k = |len| CacheKey::Local {
            path: PathBuf::from("/r/a.txt"),
            stamp: FileStamp {
                len,
                modified: None,
            },
        };
        c.put(k(3), doc("old"));
        assert!(c.get(&k(4)).is_none());
        c.put(k(4), doc("newer"));
        assert_eq!(c.len(), 1, "a newer stamp replaces the old entry");
        assert_eq!(c.get(&k(4)).unwrap().text, "newer");
    }
}
