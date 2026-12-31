//! Shared software query recognition for package sources and release engines.

use regex::Regex;
use std::borrow::Cow;
use std::sync::LazyLock;

/// Canonical lifecycle product and official release source for a lowercase name.
pub fn runtime_release(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "node" | "nodejs" | "node.js" => Some(("nodejs", "nodejs_releases")),
        "python" | "cpython" => Some(("python", "python_releases")),
        "rust" | "rustc" | "rustlang" | "rust-lang" => Some(("rust", "rust_releases")),
        _ => None,
    }
}

/// Exact runtime lookups, in the order requested. Keep package, support and
/// mixed questions out of feeds which can only report a version or release.
pub fn runtime_lookups(query: &str) -> Vec<(&'static str, Cow<'_, str>)> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?-u:\b)(?:versions?|releases?|latest|newest|current|stable)(?-u:\b)|最新|版本|稳定版")
            .expect("version cue")
    });
    static MODIFIERS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?-u:\b)(?:what(?:'s|’s)?|which|is|are|the|of|for|and|vs|versus|compare|please|tell|me|latest|newest|current|stable|versions?|releases?|compiler|runtime)(?-u:\b)|请问|比较|分别|当前|现在|目前|最新|稳定|版本?|是多少|是什么|的|和|与|及|、|，|[?,？。&]+")
            .expect("runtime question modifiers")
    });
    if query.len() > 512 {
        return Vec::new();
    }
    if query.bytes().any(|b| b.is_ascii_digit()) {
        return named_release(query).into_iter().collect();
    }
    if !VERSION.is_match(query) {
        return Vec::new();
    }
    let names = MODIFIERS.replace_all(query.trim().trim_end_matches('.'), " ");
    let mut sources = Vec::new();
    for name in names.split_whitespace() {
        let Some((_, id)) = runtime_release(&name.to_ascii_lowercase()) else {
            return Vec::new();
        };
        if !sources.iter().any(|(source, _)| *source == id) {
            sources.push((id, Cow::Borrowed("latest")));
        }
    }
    sources
}

static CHANGES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(changelogs?|release notes?|new features?|breaking changes?|what(?:'s|’s| is) new|what changed|what was added)\b|新特性|新功能|更新日志|更新内容|版本变化|发布说明|发行说明|破坏性变更|更新了什么",
    )
    .expect("release notes question")
});

/// The first release of a series is x.y.0. The feeds' ordinary prefix search
/// instead returns the newest patch, whose publication date can be years later.
fn named_release(query: &str) -> Option<(&'static str, Cow<'_, str>)> {
    static NAMED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^\s*
            (?:when\s+was|what(?:'s|’s|\s+is|\s+are)\s+(?:the\s+)?(?:release\s+date\s+of|new\s+in|new\s+features\s+in)|请问)?\s*
            (rustc?|node\.?js|c?python)\s*v?([0-9]+\.[0-9]+(?:\.[0-9]+)?)\s*
            (?:(?:release\s+date|released?|release\s+notes|changelog|new\s+features)|(?:版本?|的|主要|是|什么|时候|发布|发行|时间|日期|何时|哪天|新特性|新功能|更新日志|发布说明|更新了什么)\s*)*[.。?？]?\s*$")
            .expect("one named runtime release")
    });
    if !historical_release(query) {
        return None;
    }
    let (_, [runtime, version]) = NAMED.captures(query)?.extract();
    let (product, feed) = runtime_release(&runtime.to_ascii_lowercase())?;
    let tag = if version.matches('.').count() == 1 {
        Cow::Owned(format!("{version}.0"))
    } else {
        Cow::Borrowed(version)
    };
    match product {
        "nodejs" if CHANGES.is_match(query) => {
            Some(("github_releases", Cow::Owned(format!("nodejs/node v{tag}"))))
        }
        "python" if CHANGES.is_match(query) || !tag.starts_with("3.") => None,
        _ => Some((feed, tag)),
    }
}

/// Version metadata cannot answer questions about release notes or the
/// publication date of a particular release.
pub fn historical_release(query: &str) -> bool {
    static WHEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(when|date|which year|what year)\b|何时|什么时候|哪年|哪天|日期|几月|几号|(?:发布|发行|上线)时间",
        )
        .expect("release date question")
    });
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?-u:\b)v?[0-9]+(?:\.[0-9]+)*(?-u:\b)").expect("release token")
    });
    CHANGES.is_match(query) || (WHEN.is_match(query) && VERSION.is_match(query))
}

static DART: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(?:pub\.?dev|flutter|dart)(?-u:\b)").expect("Dart ecosystem")
});
static ARCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(?:arch\s*linux|pacman)(?-u:\b)").expect("Arch ecosystem")
});

/// An explicit registry takes precedence over a package named `rust` or
/// `python`. This cue alone is not enough to request a specific package.
pub fn package_registry(query: &str) -> Option<&'static str> {
    if ARCH.is_match(query) {
        Some("arch_packages")
    } else if DART.is_match(query) {
        Some("pub_dev")
    } else {
        None
    }
}

/// Select an exact lookup only for a single package name. Preserve unparsed
/// keywords, platform questions and comparisons for the normal search path.
pub fn package_name(source: &str, query: &str) -> Option<String> {
    static PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?-u:\b)(?:pub\.?dev|packages?|plugins?|library)(?-u:\b)|包|插件|依赖|库")
            .expect("package intent")
    });
    static MODIFIERS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?-u:\b)(?:what(?:'s| is)|the|of|on|for|in|latest|current|stable|version|release|packages?|plugins?|library)(?-u:\b)|请问|的|最新|当前|稳定版?|版本?|软件包|包|插件|依赖|库|是什么|是多少")
            .expect("package modifiers")
    });
    static DART_NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_]*$").expect("pub package name"));
    static ARCH_NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9_][a-z0-9_.@+-]*$").expect("pacman package name"));
    let (registry, valid) = match source {
        "pub_dev" if PACKAGE.is_match(query) => (&*DART, &*DART_NAME),
        "arch_packages" => (&*ARCH, &*ARCH_NAME),
        _ => return None,
    };
    if package_registry(query)? != source {
        return None;
    }
    let rest = registry.replace_all(query, " ");
    let rest = MODIFIERS.replace_all(&rest, " ");
    let name = rest
        .trim_matches(|c: char| c.is_whitespace() || "?？:：。`\"'".contains(c))
        .to_ascii_lowercase();
    (valid.is_match(&name) && name != "sdk").then_some(name)
}
