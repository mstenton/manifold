//! Fuzzy matching, shared by every provider so that "fire" means the same
//! thing for apps, files and anything a script contributes. A thin wrapper
//! over `nucleo-matcher`.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher as Inner, Utf32Str};

/// A query ready to score candidate texts. Build one per query (it holds
/// scratch buffers, so it is cheap to reuse across many candidates but not
/// shareable between threads).
///
/// Lower-case queries ignore case; a query with capitals is case-sensitive.
/// Words separated by spaces must all match.
pub struct Matcher {
    pattern: Pattern,
    inner: Inner,
    buf: Vec<char>,
    empty: bool,
}

impl Matcher {
    pub fn new(query: &str) -> Self {
        Self::with_config(query, Config::DEFAULT)
    }

    /// Like [`new`](Self::new) but scores file paths: a match right after a
    /// `/` counts as the start of a word, so `src/main` finds `src/main.rs`.
    pub fn for_paths(query: &str) -> Self {
        Self::with_config(query, Config::DEFAULT.match_paths())
    }

    fn with_config(query: &str, config: Config) -> Self {
        Matcher {
            pattern: Pattern::parse(query, CaseMatching::Smart, Normalization::Smart),
            inner: Inner::new(config),
            buf: Vec::new(),
            empty: query.trim().is_empty(),
        }
    }

    /// True when the query is blank: everything matches with score 0.
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// `None` if `text` does not match; otherwise a score, higher is better.
    pub fn score(&mut self, text: &str) -> Option<u32> {
        if self.empty {
            return Some(0);
        }
        let haystack = Utf32Str::new(text, &mut self.buf);
        self.pattern.score(haystack, &mut self.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_subsequences_and_rejects_others() {
        let mut m = Matcher::new("ffx");
        assert!(m.score("Firefox").is_some());
        assert!(m.score("Chromium").is_none());
    }

    #[test]
    fn better_matches_score_higher() {
        let mut m = Matcher::new("fire");
        let prefix = m.score("Firefox").unwrap();
        let scattered = m.score("Final Rendering Engine").unwrap();
        assert!(prefix > scattered, "{prefix} vs {scattered}");
    }

    #[test]
    fn path_matching_treats_slashes_as_word_starts() {
        let mut m = Matcher::for_paths("src/main");
        assert!(m.score("project/src/main.rs").is_some());
        assert!(m.score("project/docs/readme.md").is_none());
    }

    #[test]
    fn blank_query_matches_everything_with_zero() {
        let mut m = Matcher::new("  ");
        assert!(m.is_empty());
        assert_eq!(m.score("anything"), Some(0));
    }

    #[test]
    fn lowercase_ignores_case_capitals_do_not() {
        assert!(Matcher::new("fire").score("FIREFOX").is_some());
        assert!(Matcher::new("Fire").score("firefox").is_none());
    }
}
