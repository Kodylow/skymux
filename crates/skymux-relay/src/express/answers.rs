//! Tells whether a page that answers a search shows any results yet. Many sites send such a page as
//! a frame of menus, and load the results with scripts.

use super::forms::is_search_name;
use url::Url;

/// A page that repeats the words at least this often shows results. Without any, they stand in a
/// heading and perhaps in a sentence that says so.
pub(super) const ENOUGH_MENTIONS: usize = 3;
const SENTENCE_CHARS: usize = 60;
const ENOUGH_SENTENCES: usize = 5;

/// The longest word that `address` searches for, in lower case.
pub(super) fn sought_word(address: &Url) -> Option<String> {
    let mut fields = address.query_pairs();
    // Not a number, which is mostly the number of a page or an article.
    let is_words = |value: &str| value.chars().any(char::is_alphabetic);
    let (_, words) = fields.find(|(name, value)| is_search_name(name) && is_words(value))?;
    let words = words.to_lowercase();
    let words = words.split(|c: char| !c.is_alphanumeric());
    words
        .max_by_key(|word| word.chars().count())
        .map(str::to_string)
}

/// What the text of an answer holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Answer {
    /// How often it has the word.
    pub(super) mentions: usize,
    /// Texts as long as a sentence, which menus hardly have.
    sentences: usize,
}

impl Answer {
    /// Read a page for `word`, which is in lower case. `source` is the page as the site sent it. If
    /// that has the word nowhere, not even in a script, the site sends everyone the same page and
    /// its sentences are no results.
    pub(super) fn read(html: &[u8], source: &[u8], word: &str) -> Self {
        let is_for_word = String::from_utf8_lossy(source)
            .to_lowercase()
            .contains(word);
        let html = String::from_utf8_lossy(html).to_lowercase();
        let body = html.find("<body").map_or(&*html, |at| &html[at..]);
        let mut answer = Self {
            mentions: 0,
            sentences: 0,
        };
        for (_, text) in body.split('<').filter_map(|part| part.split_once('>')) {
            answer.mentions += text.matches(word).count();
            answer.sentences +=
                usize::from(is_for_word && text.trim().chars().count() >= SENTENCE_CHARS);
        }
        answer
    }

    /// Some sites find things that use other words, so sentences count too.
    pub(super) fn has_results(self) -> bool {
        self.mentions >= ENOUGH_MENTIONS || self.sentences >= ENOUGH_SENTENCES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_are_known_by_their_address() {
        let sought = |url: &str| sought_word(&Url::parse(url).unwrap());
        let words = Some("airplane".to_string());
        assert_eq!(sought("https://a.example/search?q=Airplane"), words);
        assert_eq!(
            sought("https://a.example/x?in=all&query=an+airplane"),
            words
        );
        assert_eq!(sought("https://a.example/?p=1234"), None);
        assert_eq!(sought("https://a.example/story?id=airplane"), None);
        assert_eq!(sought("https://a.example/search?q="), None);
    }

    #[test]
    fn only_what_a_reader_sees_counts() {
        let html = b"<title>plane</title><body><a href=/plane>A Plane</a><input value=plane> plane";
        assert_eq!(Answer::read(html, html, "plane").mentions, 2);
        assert_eq!(Answer::read(b"", b"", "plane").mentions, 0);
    }

    #[test]
    fn results_may_use_other_words() {
        let story = "<p>Its return is part of wider efforts to rebuild the country's airports.";
        let has_results = |html: &str| {
            let source = format!("<script>search('Plane')</script>{html}");
            Answer::read(html.as_bytes(), source.as_bytes(), "plane").has_results()
        };
        assert!(has_results(&format!("<body>{}", story.repeat(5))));
        assert!(!has_results(&format!("<body>{}", story.repeat(2))));
        assert!(!has_results(&format!(
            "<body>{}",
            "<a>Weather</a>".repeat(200)
        )));
    }
}
