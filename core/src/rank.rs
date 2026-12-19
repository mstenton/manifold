//! One idea of how well a result fits a query, shared by every domain.
//!
//! A provider *describes* a [`Candidate`]: its name, other names, where it
//! lives, how deep, and (for deliberate layouts) which group it belongs to. It
//! never scores. The core rates every candidate with the one [`Scorer`] and
//! orders them with [`order`]. Nothing here knows what an app or a file is.
//!
//! The order is a tuple, not a sum: in a scoped query the explicit `group`
//! first; then the match [`Class`] (how the query matched: the whole name, its
//! start, a word start, inside a word, scattered letters; in the name, another
//! name, or the path); and only among results of the same class the score
//! (quality of the match, use, depth, domain weight). Usage, depth and weight
//! therefore cannot lift a result across classes.

use crate::model::Item;
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher as Fuzzy, Utf32Str};
use std::cmp::{Ordering, Reverse};

/// What a provider offers for a query: an item and the words to match it by.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub item: Item,
    /// What a person would call it (an app's name, a file's name, a command line).
    pub name: String,
    /// Other names that also count.
    pub aliases: Vec<String>,
    /// Where it lives (a file's path below the folder searched), matched only
    /// as a weaker field.
    pub context: Option<String>,
    /// Levels below its root (a file's path length in segments; 0 otherwise).
    pub depth: u32,
    /// An explicit section number. In a scoped query lower groups come first
    /// and ranking happens inside each group; in a plain query it is ignored.
    pub group: u32,
    /// Part of a layout, kept whatever the query (an output page's status
    /// row): it is never dropped for not matching, and ranks as if nothing
    /// was typed.
    pub pinned: bool,
    /// When it was last used or happened, as any number that grows with time:
    /// breaks ties, newest first.
    pub when: Option<u64>,
}

impl Candidate {
    /// An item matched by its label alone.
    pub fn new(item: Item) -> Self {
        Candidate {
            name: item.label.clone(),
            item,
            aliases: Vec::new(),
            context: None,
            depth: 0,
            group: 0,
            pinned: false,
            when: None,
        }
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.aliases.push(alias.into());
        self
    }

    pub fn context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    pub fn depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    pub fn group(mut self, group: u32) -> Self {
        self.group = group;
        self
    }

    pub fn pinned(mut self) -> Self {
        self.pinned = true;
        self
    }

    pub fn when(mut self, when: u64) -> Self {
        self.when = Some(when);
        self
    }
}

impl From<Item> for Candidate {
    fn from(item: Item) -> Self {
        Candidate::new(item)
    }
}

/// How the query matched, best first. Compared before any score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Class(pub u8);

impl Class {
    /// There was no query, so nothing was matched.
    pub const NONE: Class = Class(0);
    pub fn describe(self) -> &'static str {
        match self.0 {
            0 => "no query, nothing to match",
            1 => "the name is the query",
            2 => "another name is the query",
            3 => "the name starts with the query",
            4 => "another name starts with the query",
            5 => "the query starts a word in the name",
            6 => "the query starts a word in another name",
            7 => "the name contains the query",
            8 => "another name contains the query",
            9 => "the query's letters appear in order in the name",
            10 => "the query's letters appear in order in another name",
            11 => "the query starts a word in the path",
            12 => "the path contains the query",
            13 => "the query's letters appear in order in the path",
            _ => "no such class",
        }
    }
}

/// How well one candidate matches a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rating {
    pub class: Class,
    /// 0..=99: how much of the matched text the query covers.
    pub quality: u32,
}

impl Rating {
    pub const NONE: Rating = Rating {
        class: Class::NONE,
        quality: 0,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Exact,
    Prefix,
    WordStart,
    Substring,
    Scattered,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Alias,
    Path,
}

impl Field {
    fn class(self, kind: Kind) -> Class {
        let n = match (self, kind) {
            (Field::Path, Kind::Exact | Kind::Prefix | Kind::WordStart) => 11,
            (Field::Path, Kind::Substring) => 12,
            (Field::Path, Kind::Scattered) => 13,
            (f, k) => {
                let base = match k {
                    Kind::Exact => 1,
                    Kind::Prefix => 3,
                    Kind::WordStart => 5,
                    Kind::Substring => 7,
                    Kind::Scattered => 9,
                };
                base + u8::from(f == Field::Alias)
            }
        };
        Class(n)
    }
}

struct Word {
    typed: Vec<char>,
    lower: Vec<char>,
    /// A capital in the word makes it case-sensitive.
    sensitive: bool,
    /// The word names a path (it has a `/`).
    path_only: bool,
    pattern: Pattern,
    /// The bytes to look for (as typed when `sensitive`, else lowercased) when
    /// every character of the word is ASCII; see [`Scorer::could_match_path`].
    ascii: Option<Vec<u8>>,
    /// What the word scores against itself, to scale scattered matches.
    perfect_name: u32,
    perfect_path: u32,
}

/// A query ready to rate candidates. Build one per query (it holds scratch
/// buffers, so it is cheap to reuse across many candidates but not shareable
/// between threads).
///
/// Words separated by spaces must all match; a candidate's class is its
/// weakest word's. A query with a capital letter in a word is case-sensitive
/// for that word.
pub struct Scorer {
    words: Vec<Word>,
    names: Fuzzy,
    paths: Fuzzy,
    buf: Vec<char>,
    orig: Vec<char>,
    low: Vec<char>,
}

impl Scorer {
    pub fn new(query: &str) -> Self {
        let mut names = Fuzzy::new(Config::DEFAULT);
        let mut paths = Fuzzy::new(Config::DEFAULT.match_paths());
        let mut buf = Vec::new();
        let words = query
            .split_whitespace()
            .map(|w| {
                let sensitive = w.chars().any(char::is_uppercase);
                let pattern = Pattern::new(
                    w,
                    if sensitive {
                        CaseMatching::Respect
                    } else {
                        CaseMatching::Ignore
                    },
                    Normalization::Smart,
                    AtomKind::Fuzzy,
                );
                let perfect_name = pattern
                    .score(Utf32Str::new(w, &mut buf), &mut names)
                    .unwrap_or(1)
                    .max(1);
                let perfect_path = pattern
                    .score(Utf32Str::new(w, &mut buf), &mut paths)
                    .unwrap_or(1)
                    .max(1);
                Word {
                    ascii: w.is_ascii().then(|| {
                        if sensitive {
                            w.as_bytes().to_vec()
                        } else {
                            w.to_ascii_lowercase().into_bytes()
                        }
                    }),
                    typed: w.chars().collect(),
                    lower: w.chars().map(lower).collect(),
                    sensitive,
                    path_only: w.contains('/'),
                    pattern,
                    perfect_name,
                    perfect_path,
                }
            })
            .collect();
        Scorer {
            words,
            names,
            paths,
            buf,
            orig: Vec::new(),
            low: Vec::new(),
        }
    }

    /// A cheap test that a candidate whose name is the last segment of `path`
    /// can be skipped: `false` means [`rate`](Self::rate) of that name with that
    /// path as its context would return `None`, so the caller need not call it.
    /// `true` means "maybe": the full scorer decides.
    ///
    /// It answers `false` only for a query of one ASCII word against an ASCII
    /// path whose bytes do not hold the word's in order (ignoring ASCII case
    /// unless the word has a capital, as the scorer does). That is exactly the
    /// scorer's own first test (`is_subsequence`), made on bytes without first
    /// copying the path into character buffers; the name cannot match when the
    /// path does not, as it is part of the path. Anything else (several words, a
    /// non-ASCII byte in the path before the word is found, a non-ASCII word)
    /// answers `true`, so no case is decided differently.
    pub fn could_match_path(&self, path: &str) -> bool {
        let [word] = self.words.as_slice() else {
            return true;
        };
        let Some(needle) = &word.ascii else {
            return true;
        };
        let mut found = 0;
        for &byte in path.as_bytes() {
            if !byte.is_ascii() {
                return true;
            }
            let byte = if word.sensitive {
                byte
            } else {
                byte.to_ascii_lowercase()
            };
            if byte == needle[found] {
                found += 1;
                if found == needle.len() {
                    return true;
                }
            }
        }
        false
    }

    /// True when the query is blank: everything matches, nothing is ranked by match.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Rate a candidate by its parts. `None`: it does not match the query.
    pub fn rate<'a>(
        &mut self,
        name: &str,
        aliases: impl IntoIterator<Item = &'a str> + Clone,
        context: Option<&str>,
    ) -> Option<Rating> {
        if self.words.is_empty() {
            return Some(Rating::NONE);
        }
        let mut worst = Class(0);
        let mut total = 0;
        for w in 0..self.words.len() {
            let (class, quality) = self.rate_word(w, name, aliases.clone(), context)?;
            worst = worst.max(class);
            total += quality;
        }
        Some(Rating {
            class: worst,
            quality: total / self.words.len() as u32,
        })
    }

    /// Rate a [`Candidate`].
    pub fn rate_candidate(&mut self, c: &Candidate) -> Option<Rating> {
        self.rate(
            &c.name,
            c.aliases.iter().map(String::as_str),
            c.context.as_deref(),
        )
    }

    fn rate_word<'a>(
        &mut self,
        w: usize,
        name: &str,
        aliases: impl IntoIterator<Item = &'a str>,
        context: Option<&str>,
    ) -> Option<(Class, u32)> {
        // A word with a `/` names a path: it is matched against the path when
        // the candidate has one (a name never holds a `/`), else against the names
        // (a command line may).
        if !self.words[w].path_only || context.is_none() {
            // Names first: even scattered letters in a name beat the path.
            let mut best: Option<(Class, u32)> = self.field(w, name, Field::Name);
            for alias in aliases {
                let found = self.field(w, alias, Field::Alias);
                best = better(best, found);
            }
            if best.is_some() {
                return best;
            }
        }
        context.and_then(|path| self.field(w, path, Field::Path))
    }

    /// The best class of word `w` in `text`, and its quality.
    fn field(&mut self, w: usize, text: &str, field: Field) -> Option<(Class, u32)> {
        self.orig.clear();
        self.orig.extend(text.chars());
        let word = &self.words[w];
        let (n, m) = (word.lower.len(), self.orig.len());
        let hay: &[char] = if word.sensitive {
            &self.orig
        } else {
            self.low.clear();
            self.low.extend(self.orig.iter().copied().map(lower));
            &self.low
        };
        let needle: &[char] = if word.sensitive {
            &word.typed
        } else {
            &word.lower
        };
        if n == 0 || m == 0 {
            return None;
        }
        // Not even in order: nothing to find.
        if !is_subsequence(needle, hay) {
            return None;
        }
        let cover = (99 * n / m).min(99) as u32;
        if m >= n {
            if hay == needle {
                return Some((field.class(Kind::Exact), 99));
            }
            if hay.starts_with(needle) {
                return Some((field.class(Kind::Prefix), cover));
            }
            let mut inside = false;
            for i in 1..=(m - n) {
                if &hay[i..i + n] == needle {
                    if starts_word(&self.orig, i) {
                        return Some((field.class(Kind::WordStart), cover));
                    }
                    inside = true;
                }
            }
            if inside {
                return Some((field.class(Kind::Substring), cover));
            }
        }
        let (matcher, perfect) = if field == Field::Path {
            (&mut self.paths, word.perfect_path)
        } else {
            (&mut self.names, word.perfect_name)
        };
        let score = word
            .pattern
            .score(Utf32Str::new(text, &mut self.buf), matcher)?;
        let quality = (99 * u64::from(score) / u64::from(perfect)).min(99) as u32;
        Some((field.class(Kind::Scattered), quality))
    }
}

fn better(a: Option<(Class, u32)>, b: Option<(Class, u32)>) -> Option<(Class, u32)> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if (y.0, Reverse(y.1)) < (x.0, Reverse(x.1)) {
            y
        } else {
            x
        }),
        (x, None) => x,
        (None, y) => y,
    }
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Whether the characters of `needle` occur in `hay` in order.
fn is_subsequence(needle: &[char], hay: &[char]) -> bool {
    let mut at = hay.iter();
    needle.iter().all(|n| at.any(|h| h == n))
}

/// Whether position `i` starts a word: the first character, one after a
/// character that is not a letter or digit, or a lower-to-upper hump.
fn starts_word(orig: &[char], i: usize) -> bool {
    i == 0
        || !orig[i - 1].is_alphanumeric()
        || (orig[i - 1].is_lowercase() && orig[i].is_uppercase())
}

/// One part of a score, for `--explain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub what: &'static str,
    pub points: i32,
    pub note: String,
}

/// Where a result stands: everything that decided its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rank {
    pub group: u32,
    pub class: Class,
    /// `quality + use - depth cost + domain weight`; compared only between
    /// results of the same class.
    pub score: i32,
    quality: i32,
    used: i32,
    depth: u32,
    depth_cost: i32,
    weight: i32,
}

/// Which ordering rules are in force (`doctor` says it). Raised when a change
/// makes the same query give a different list.
pub const MODEL: u32 = 1;

/// The most use can add to a score.
pub const MAX_USE: i32 = 60;

/// Points for how much something is used: `12 * ln(1 + f)`, at most
/// [`MAX_USE`], where `f` is its decayed use (see [`Usage`](crate::Usage)).
pub fn use_points_f(f: f64) -> i32 {
    ((12.0 * (1.0 + f.max(0.0)).ln()).round() as i32).min(MAX_USE)
}

/// What each level below the first costs, and the most it can cost.
const DEPTH_STEP: i32 = 4;
const DEPTH_MAX: i32 = 40;

impl Rank {
    /// Build a rank from a rating and what else counts (all in whole points).
    pub fn new(group: u32, rating: Rating, depth: u32, used: i32, weight: i32) -> Rank {
        let depth_cost = (DEPTH_STEP * depth.saturating_sub(1) as i32).min(DEPTH_MAX);
        let quality = rating.quality as i32;
        let used = used.clamp(0, MAX_USE);
        Rank {
            group,
            class: rating.class,
            score: quality + used - depth_cost + weight,
            quality,
            used,
            depth,
            depth_cost,
            weight,
        }
    }

    /// The parts of the score, for `--explain`. They add up to `score`.
    pub fn parts(&self) -> Vec<Part> {
        let mut parts = Vec::new();
        if self.class != Class::NONE {
            parts.push(Part {
                what: "quality",
                points: self.quality,
                note: "how much of the matched text the query covers".into(),
            });
        }
        parts.push(Part {
            what: "use",
            points: self.used,
            note: "how much and how recently it was used".into(),
        });
        parts.push(Part {
            what: "depth",
            points: -self.depth_cost,
            note: format!("{} level(s) below its root", self.depth),
        });
        parts.push(Part {
            what: "domain weight",
            points: self.weight,
            note: "set by configuration (0 by default)".into(),
        });
        parts
    }
}

/// A candidate that has been rated: what to show and where it goes.
#[derive(Debug, Clone)]
pub struct Ranked {
    pub item: Item,
    pub rank: Rank,
    /// Whether the core has already added this item's actions.
    pub(crate) decorated: bool,
    name_lower: String,
    depth: u32,
    when: Option<u64>,
}

impl Ranked {
    pub fn new(candidate: Candidate, rank: Rank) -> Self {
        Ranked {
            name_lower: candidate.name.to_lowercase(),
            depth: candidate.depth,
            when: candidate.when,
            item: candidate.item,
            rank,
            decorated: false,
        }
    }
}

/// The total order of results: in a scoped query the group; then class
/// (better first); then score (higher first); then newest; then shallower;
/// then shorter name (when something was matched); then name; then id. The same query always gives the
/// same list.
pub fn order(a: &Ranked, b: &Ranked, scoped: bool) -> Ordering {
    let key = |r: &Ranked| {
        (
            if scoped { r.rank.group } else { 0 },
            r.rank.class,
            Reverse(r.rank.score),
            Reverse(r.when),
            r.depth,
            // With no query nothing matched, so a short name is no closer.
            if r.rank.class == Class::NONE {
                0
            } else {
                r.name_lower.chars().count()
            },
        )
    };
    key(a)
        .cmp(&key(b))
        .then_with(|| a.name_lower.cmp(&b.name_lower))
        .then_with(|| a.item.id.cmp(&b.item.id))
}

/// How a query wants its results ordered.
///
/// `Stable` (the default, on the wire too) is for consumers that need an order
/// they can rely on: the *same matching* as `Ranked` (a query still filters),
/// then, in a scoped query, the provider's own `group` (its layout: a command's
/// output lines in the order printed), then domain, then id (byte order). It
/// reads no use and applies no weight, so it does not change with how much you
/// use things. `Ranked` is the launcher's order: class, then score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    #[default]
    Stable,
    Ranked,
}

/// The stable order: group (scoped only), domain, id.
pub fn order_stable(a: &Ranked, b: &Ranked, scoped: bool) -> Ordering {
    let key = |r: &Ranked| (if scoped { r.rank.group } else { 0 }, r.item.domain.clone());
    key(a).cmp(&key(b)).then_with(|| a.item.id.cmp(&b.item.id))
}

/// Compare two results in the order a query asked for.
pub fn compare(order_by: Order, a: &Ranked, b: &Ranked, scoped: bool) -> Ordering {
    match order_by {
        Order::Ranked => order(a, b, scoped),
        Order::Stable => order_stable(a, b, scoped),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pre-check never says "skip" for something the scorer would rate, and
    /// what it lets through is rated exactly as without it (class and quality).
    #[test]
    fn the_ascii_precheck_never_changes_what_the_scorer_returns() {
        let alphabet = [
            'a', 'b', 'A', 'B', '.', '/', '-', 'k', 'K', 'i', 'I', 'é', 'İ', '\u{212A}', 'ß',
        ];
        let mut paths: Vec<String> = vec![
            String::new(),
            "a".into(),
            "dir/Ab.txt".into(),
            ".hidden/AB".into(),
        ];
        // Every string of up to three more characters, appended to each start.
        let mut level = paths.clone();
        for _ in 0..3 {
            let mut next = Vec::new();
            for p in &level {
                for c in alphabet {
                    let mut q = p.clone();
                    q.push(c);
                    next.push(q);
                }
            }
            paths.extend(next.iter().cloned());
            level = next;
        }
        let mut words: Vec<String> = Vec::new();
        for first in alphabet {
            words.push(first.to_string());
            for second in alphabet {
                words.push(format!("{first}{second}"));
            }
        }
        words.extend([
            "ab".into(),
            "AB".into(),
            "a/b".into(),
            "kik".into(),
            "a b".into(),
            "".into(),
        ]);
        let (mut skipped, mut passed) = (0u32, 0u32);
        for word in &words {
            let mut scorer = Scorer::new(word);
            let (mut all, mut kept) = (Vec::new(), Vec::new());
            for path in &paths {
                let name = path.rsplit('/').next().unwrap_or(path);
                let rated = scorer.rate(name, [], Some(path));
                let key = |r: Option<Rating>| r.map(|r| (r.class, r.quality));
                all.push((path.clone(), key(rated)));
                if scorer.could_match_path(path) {
                    passed += 1;
                    kept.push((path.clone(), key(rated)));
                } else {
                    skipped += 1;
                    assert!(
                        rated.is_none(),
                        "skipped {path:?} for {word:?} but it rates {rated:?}"
                    );
                }
            }
        }
        assert!(
            skipped > 10_000 && passed > 10_000,
            "{skipped} skipped, {passed} passed"
        );
    }

    fn class(query: &str, name: &str) -> Option<u8> {
        Scorer::new(query).rate(name, [], None).map(|r| r.class.0)
    }

    #[test]
    fn the_name_classes_from_exact_to_scattered() {
        assert_eq!(class("fire", "fire"), Some(1));
        assert_eq!(class("fire", "Firefox"), Some(3));
        assert_eq!(class("fox", "Fire Fox"), Some(5));
        assert_eq!(
            class("fox", "FireFox"),
            Some(5),
            "a camel hump starts a word"
        );
        assert_eq!(class("fox", "firefox"), Some(7));
        assert_eq!(class("ffx", "firefox"), Some(9));
        assert_eq!(class("zzz", "firefox"), None);
    }

    #[test]
    fn a_dot_starts_a_word_so_a_hidden_name_is_a_word_start_after_a_slash() {
        assert_eq!(class(".config", ".config"), Some(1));
        assert_eq!(class(".config", ".config.d"), Some(3));
        assert_eq!(class(".config", "my.config.backup"), Some(7));
        assert_eq!(class(".config", "x/.config"), Some(5));
    }

    #[test]
    fn aliases_rank_just_after_the_same_class_of_name() {
        let mut s = Scorer::new("browser");
        let alias = s.rate("Firefox", ["Web Browser"], None).unwrap();
        let name = s.rate("qutebrowser", [], None).unwrap();
        assert_eq!(alias.class, Class(6), "word start in another name");
        assert_eq!(name.class, Class(7), "inside the name");
        assert!(alias.class < name.class);
    }

    #[test]
    fn the_path_is_the_weakest_field() {
        let mut s = Scorer::new("config");
        let in_name = s.rate("config.toml", [], Some("a/b/config.toml")).unwrap();
        let in_path = s
            .rate("init.lua", [], Some("config/nvim/init.lua"))
            .unwrap();
        let in_path_inside = s.rate("x", [], Some("myconfigs/x")).unwrap();
        assert_eq!(in_name.class, Class(3));
        assert_eq!(in_path.class, Class(11));
        assert_eq!(in_path_inside.class, Class(12));
        let scattered = Scorer::new("cfg")
            .rate("init", [], Some("config/init"))
            .unwrap();
        assert_eq!(scattered.class, Class(13));
    }

    #[test]
    fn a_scattered_name_beats_a_path_word_start_and_loses_to_a_substring() {
        let mut s = Scorer::new("cnf");
        assert_eq!(s.rate("config", [], Some("cnf/x")).unwrap().class, Class(9));
        let mut s = Scorer::new("fig");
        assert_eq!(s.rate("configuration", [], None).unwrap().class, Class(7));
    }

    #[test]
    fn the_dot_of_a_version_number_cannot_make_a_scattered_match_beat_the_name() {
        // The path of the real failure: the old matcher scored this 178 and
        // the folder `.config` 176.
        let mut s = Scorer::new(".config");
        let folder = s.rate(".config", [], Some(".config")).unwrap();
        let version = s
            .rate(
                "config-sample.yml",
                [],
                Some("Projects/vendor/lib-1.2/config-sample.yml"),
            )
            .unwrap();
        assert_eq!(folder.class, Class(1));
        assert!(version.class > folder.class, "{version:?}");
    }

    #[test]
    fn quality_orders_matches_within_a_class() {
        let mut s = Scorer::new("fire");
        let q = |s: &mut Scorer, t: &str| s.rate(t, [], None).unwrap().quality;
        let (a, b, c) = (
            q(&mut s, "fire"),
            q(&mut s, "firefox"),
            q(&mut s, "fire-and-forget-notes"),
        );
        assert_eq!((a, b, c), (99, 56, 18));
    }

    #[test]
    fn every_word_must_match_and_the_weakest_sets_the_class() {
        let mut s = Scorer::new("src main");
        let r = s.rate("main.rs", [], Some("src/main.rs")).unwrap();
        assert_eq!(
            r.class,
            Class(11),
            "main is in the name, src only in the path"
        );
        assert!(s.rate("main.rs", [], Some("docs/main.rs")).is_none());
    }

    #[test]
    fn a_path_query_is_matched_against_the_path() {
        let mut s = Scorer::new("src/main");
        assert!(s.rate("main.rs", [], Some("project/src/main.rs")).is_some());
        assert!(
            s.rate("readme.md", [], Some("project/docs/readme.md"))
                .is_none()
        );
        assert!(s.rate("main.rs", [], None).is_none());
        assert!(
            s.rate("src/main", [], None).is_some(),
            "no path: a name that holds the slash matches"
        );
    }

    #[test]
    fn a_capital_makes_a_word_case_sensitive() {
        assert!(class("fire", "FIREFOX").is_some());
        assert!(class("Fire", "firefox").is_none());
        assert_eq!(class("Fire", "Firefox"), Some(3));
    }

    #[test]
    fn a_blank_query_matches_everything_with_no_class() {
        let mut s = Scorer::new("  ");
        assert!(s.is_empty());
        assert_eq!(s.rate("anything", [], None), Some(Rating::NONE));
    }

    #[test]
    fn query_operators_are_plain_characters() {
        // nucleo's pattern syntax (^ $ ! ') is not ours.
        assert_eq!(class("^a", "x^a"), Some(7));
        assert_eq!(class("!a", "!a"), Some(1));
    }

    fn ranked(id: &str, name: &str, rating: Rating, depth: u32, used: i32) -> Ranked {
        let cand = Candidate::new(Item::new(id, "d", "t", name)).depth(depth);
        let rank = Rank::new(cand.group, rating, depth, used, 0);
        Ranked::new(cand, rank)
    }

    fn sorted(mut v: Vec<Ranked>, scoped: bool) -> Vec<String> {
        v.sort_by(|a, b| order(a, b, scoped));
        v.into_iter().map(|r| r.item.id).collect()
    }

    #[test]
    fn use_and_depth_never_cross_a_class() {
        let exact = Rating {
            class: Class(1),
            quality: 99,
        };
        let scattered = Rating {
            class: Class(9),
            quality: 99,
        };
        let list = vec![
            ranked("scattered-used", "x", scattered, 1, MAX_USE),
            ranked("exact-deep", "x", exact, 40, 0),
        ];
        assert_eq!(sorted(list, false), ["exact-deep", "scattered-used"]);
    }

    #[test]
    fn within_a_class_score_then_recency_then_depth_then_name_then_id() {
        let r = Rating {
            class: Class(3),
            quality: 50,
        };
        let mut a = ranked("a", "same", r, 1, 0);
        let mut b = ranked("b", "same", r, 1, 0);
        // Equal everything: id decides.
        assert_eq!(sorted(vec![b.clone(), a.clone()], false), ["a", "b"]);
        // Used beats unused.
        b.rank = Rank::new(0, r, 1, 10, 0);
        assert_eq!(sorted(vec![a.clone(), b.clone()], false), ["b", "a"]);
        // Equal score: newer first.
        b.rank = a.rank.clone();
        a.when = Some(1);
        b.when = Some(2);
        assert_eq!(sorted(vec![a.clone(), b.clone()], false), ["b", "a"]);
        // Equal score and time: shallower first (same depth cost cannot be
        // forced, so compare through the key with depth only).
        a.when = None;
        b.when = None;
        a.depth = 3;
        b.depth = 2;
        assert_eq!(sorted(vec![a.clone(), b.clone()], false), ["b", "a"]);
        // Then shorter name.
        a.depth = 2;
        a.name_lower = "same-but-longer".into();
        assert_eq!(sorted(vec![a, b], false), ["b", "a"]);
    }

    #[test]
    fn groups_order_a_scoped_query_and_are_ignored_in_a_plain_one() {
        let r = Rating {
            class: Class(3),
            quality: 50,
        };
        let mk = |id: &str, group: u32, rating: Rating| {
            let cand = Candidate::new(Item::new(id, "d", "t", id)).group(group);
            let rank = Rank::new(group, rating, 0, 0, 0);
            Ranked::new(cand, rank)
        };
        let worse = Rating {
            class: Class(9),
            quality: 0,
        };
        let list = vec![mk("late-but-best", 1, r), mk("early-but-worse", 0, worse)];
        assert_eq!(
            sorted(list.clone(), true),
            ["early-but-worse", "late-but-best"]
        );
        assert_eq!(sorted(list, false), ["late-but-best", "early-but-worse"]);
    }

    #[test]
    fn stable_order_is_group_then_domain_then_id_and_ignores_use_and_class() {
        let mk = |domain: &str, id: &str, group: u32, rating: Rating, used: i32| {
            let cand = Candidate::new(Item::new(id, domain, "t", id)).group(group);
            let rank = Rank::new(group, rating, 0, used, 0);
            Ranked::new(cand, rank)
        };
        let best = Rating {
            class: Class(1),
            quality: 99,
        };
        let worst = Rating {
            class: Class(9),
            quality: 1,
        };
        let mut list = [
            mk("files", "b", 0, best, MAX_USE),
            mk("apps", "z", 0, worst, 0),
            mk("apps", "a", 0, worst, 0),
            mk("apps", "line-10", 1, worst, 0),
            mk("apps", "line-2", 0, worst, 0),
        ];
        list.sort_by(|a, b| compare(Order::Stable, a, b, false));
        let ids: Vec<_> = list.iter().map(|r| r.item.id.as_str()).collect();
        assert_eq!(ids, ["a", "line-10", "line-2", "z", "b"], "domain, then id");
        list.sort_by(|a, b| compare(Order::Stable, a, b, true));
        let ids: Vec<_> = list.iter().map(|r| r.item.id.as_str()).collect();
        assert_eq!(
            ids,
            ["a", "line-2", "z", "b", "line-10"],
            "group first when scoped"
        );
        assert_eq!(
            "stable",
            serde_json::to_string(&Order::Stable)
                .unwrap()
                .trim_matches('"')
        );
        assert_eq!(Order::default(), Order::Stable);
    }

    #[test]
    fn score_parts_add_up_and_use_is_capped() {
        let r = Rating {
            class: Class(3),
            quality: 57,
        };
        let rank = Rank::new(0, r, 3, 500, 5);
        assert_eq!(rank.score, 57 + MAX_USE - 8 + 5);
        let sum: i32 = rank.parts().iter().map(|p| p.points).sum();
        assert_eq!(sum, rank.score);
    }
}
