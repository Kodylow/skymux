//! Tells whether a page that answers a search shows any results yet. Many sites send such a page as
//! a frame of menus, and load the results with scripts.

use super::forms::is_search_name;
use url::Url;

/// A page that repeats the words at least this often shows results. Without any, they stand in a
/// heading and perhaps in a sentence that says so.
pub(super) const ENOUGH_MENTIONS: usize = 3;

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

/// How often the page's text has `word`, which is in lower case.
pub(super) fn mentions(html: &[u8], word: &str) -> usize {
    let html = String::from_utf8_lossy(html).to_lowercase();
    let body = html.find("<body").map_or(&*html, |at| &html[at..]);
    let texts = body.split('<').map(|part| part.split_once('>'));
    texts
        .flatten()
        .map(|(_, text)| text.matches(word).count())
        .sum()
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
        assert_eq!(mentions(html, "plane"), 2);
        assert_eq!(mentions(b"", "plane"), 0);
    }
}
