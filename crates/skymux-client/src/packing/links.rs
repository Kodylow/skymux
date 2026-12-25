//! Finds the stories on a front page.

use std::collections::HashSet;
use url::Url;

/// Shorter links are mostly menus: "Sport", "Sign in", "Terms of use".
const MIN_HEADLINE_CHARS: usize = 25;
/// For languages that put several words into each character.
const MIN_HEADLINE_BYTES: usize = 45;
const MAX_PER_PAGE: usize = 12;
/// Sites name a story's address after its headline or give it a number. Menus lead to short names.
const MIN_STORY_WORDS: usize = 5;
const MIN_STORY_DIGITS: usize = 3;
/// With fewer such addresses than this, the site names its stories in some other way.
const MIN_STORIES: usize = 3;
/// An address with one of these may do something when it is opened, which nobody asked for.
const ACTIONS: [&str; 14] = [
    "unsubscribe",
    "optout",
    "logout",
    "signout",
    "logoff",
    "delete",
    "remove",
    "cancel",
    "confirm",
    "verify",
    "activate",
    "approve",
    "vote",
    "addtocart",
];
/// A part of an address with more words than this is a headline, such as `senate-to-vote-on-aid`.
const MAX_ACTION_WORDS: usize = 3;
/// How the relay writes a link in an Express page.
const HREF: &str = "href=\"/page?url=";

fn host(url: &Url) -> &str {
    let host = url.host_str().unwrap_or("");
    host.strip_prefix("www.").unwrap_or(host)
}

fn is_same_site(a: &Url, b: &Url) -> bool {
    let (a, b) = (host(a), host(b));
    let is_part = |part: &str, whole: &str| {
        let rest = part.strip_suffix(whole);
        rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    };
    is_part(a, b) || is_part(b, a)
}

/// Whether opening `url` may do more than show a page, going by its words.
pub(super) fn is_action(url: &Url) -> bool {
    let names_action = |part: &str| {
        let words = part.split(|c: char| !c.is_ascii_alphanumeric());
        let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
        let joined = words.concat().to_ascii_lowercase();
        words.len() <= MAX_ACTION_WORDS && ACTIONS.iter().any(|action| joined.contains(action))
    };
    url.path().split('/').any(names_action)
        || url
            .query_pairs()
            .any(|(name, value)| names_action(&name) || names_action(&value))
}

fn words(part: &str) -> usize {
    let words = part.split(|c: char| !c.is_alphanumeric());
    words.filter(|word| !word.is_empty()).count()
}

fn has_headline(url: &Url) -> bool {
    let mut parts = url.path().split('/');
    parts.any(|part| words(part) >= MIN_STORY_WORDS)
}

fn has_number(url: &Url) -> bool {
    let is_number =
        |part: &str| part.bytes().filter(u8::is_ascii_digit).count() >= MIN_STORY_DIGITS;
    url.path().split('/').any(is_number) || url.query_pairs().any(|(_, value)| is_number(&value))
}

/// The parts of a page that a reader is in, outermost first.
#[derive(Default)]
struct Region<'a>(Vec<&'a str>);

impl<'a> Region<'a> {
    fn pass(&mut self, tag: &'a str) {
        let name = tag.trim_start_matches('/');
        if !matches!(name, "nav" | "header" | "footer" | "main" | "article") {
            return;
        }
        if name == tag {
            self.0.push(name);
        } else if let Some(start) = self.0.iter().rposition(|open| *open == name) {
            self.0.truncate(start);
        }
    }

    /// Stories can have a header and a footer of their own, and some sites list them in a `nav`.
    fn is_menu(&self) -> bool {
        let mut inner = self.0.iter().rev();
        match inner.find(|name| matches!(**name, "nav" | "main" | "article")) {
            Some(name) => *name == "nav",
            None => !self.0.is_empty(),
        }
    }
}

/// The links of an Express page that are not in its menus, with their text.
fn links(html: &str) -> Vec<(Url, String)> {
    let mut region = Region::default();
    let mut links = Vec::new();
    let mut open: Option<(Url, String)> = None;
    for part in html.split('<').skip(1) {
        let (tag, shown) = part.split_once('>').unwrap_or((part, ""));
        let name = tag.split_ascii_whitespace().next().unwrap_or("");
        region.pass(name);
        if matches!(name, "a" | "/a") {
            links.extend(open.take());
        }
        if name == "a" && !region.is_menu() {
            let address = tag
                .split_once(HREF)
                .and_then(|(_, rest)| rest.split_once('"'));
            open = address.and_then(|(address, _)| {
                let address = format!("url={address}");
                let (_, url) = url::form_urlencoded::parse(address.as_bytes()).next()?;
                Some((Url::parse(&url).ok()?, String::new()))
            });
        }
        if let Some((_, text)) = &mut open {
            for word in shown.split_whitespace() {
                text.push_str(if text.is_empty() { "" } else { " " });
                text.push_str(word);
            }
        }
    }
    links.extend(open);
    links
}

/// Links in an Express page to stories of the same site, in the order of the page. The relay wrote
/// `html`, so `accept` must check each address as if someone had typed it. It returns the address
/// to use, or `None` to pass over the link.
pub(super) fn story_links(
    page: &str,
    html: &str,
    accept: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let Ok(page) = Url::parse(page) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let (mut stories, mut others) = (Vec::new(), Vec::new());
    for (mut url, headline) in links(html) {
        if headline.chars().count() < MIN_HEADLINE_CHARS && headline.len() < MIN_HEADLINE_BYTES {
            continue;
        }
        let is_other_page = (url.path(), url.query()) != (page.path(), page.query());
        if !is_other_page || url.path() == "/" || !is_same_site(&page, &url) || is_action(&url) {
            continue;
        }
        let (has_headline, has_number) = (has_headline(&url), has_number(&url));
        let Some(address) = accept(url.as_str()) else {
            continue;
        };
        // One story is often linked several times, to a place in it or with a note on where the
        // reader came from.
        url.set_fragment(None);
        if has_headline {
            url.set_query(None);
        }
        if seen.insert(url) {
            let list = if has_headline || has_number {
                &mut stories
            } else {
                &mut others
            };
            list.push(address);
        }
    }
    if stories.len() < MIN_STORIES {
        stories.append(&mut others);
    }
    stories.truncate(MAX_PER_PAGE);
    stories
}

/// The first of every list, then the second of every list, and so on.
pub(super) fn take_turns(lists: Vec<Vec<String>>) -> Vec<String> {
    let mut lists: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut all = Vec::new();
    loop {
        let before = all.len();
        all.extend(lists.iter_mut().filter_map(Iterator::next));
        if all.len() == before {
            return all;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(url: &str, inside: &str) -> String {
        let url: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
        format!("<li><a class=x href=\"/page?url={url}\" id=1>{inside}</a></li>")
    }

    #[test]
    fn stories_are_told_from_menus_and_other_sites() {
        let headline = "<h3>Storm closes airports\n across <b>the north</b></h3>";
        let html = [
            link("https://news.example/sport", "Sport"),
            link("https://www.news.example/a?id=1#top", headline),
            link("https://news.example/a?id=1", headline),
            link("https://www.news.example/a?id=1", headline),
            link("https://live.news.example/b", headline),
            link("https://live.news.example/removed", headline),
            link("https://ads.example/c", headline),
            link("https://www.news.example/front", headline),
            link("https://www.news.example/", headline),
            link(
                "https://www.news.example/jp",
                "首都圏で大雪、空の便に影響広がる見込み",
            ),
            link("javascript:alert(1)", headline),
            "<a href=\"/page?url=".to_string(),
        ];
        let accept = |url: &str| {
            let url = url.split('#').next()?;
            (!url.ends_with("/removed")).then(|| url.to_string())
        };
        assert_eq!(
            story_links("https://www.news.example/front", &html.concat(), accept),
            [
                "https://www.news.example/a?id=1",
                "https://news.example/a?id=1",
                "https://live.news.example/b",
                "https://www.news.example/jp",
            ]
        );
    }

    #[test]
    fn a_name_that_only_ends_alike_is_another_site() {
        let url = |s: &str| Url::parse(s).unwrap();
        assert!(!is_same_site(
            &url("https://news.example/"),
            &url("https://badnews.example/")
        ));
    }

    #[test]
    fn stories_come_before_what_only_reads_like_one() {
        let long = "Guidelines for partners and suppliers";
        let story = |n: u32| link(&format!("https://news.example/world/article-{n}"), long);
        let about = link("https://news.example/about/partners", long);
        let slug = "https://news.example/how-the-storm-closed-airports";
        let mut html = format!(
            "<header>{0}<nav>{1}</nav></header><main>{about}<article><header>{2}</header></article>",
            story(901),
            story(902),
            story(903),
        );
        let stories = |html: &str| {
            let all = story_links("https://news.example/", html, |url| Some(url.to_string()));
            let name = |url: &String| url.rsplit('/').next().unwrap().to_string();
            all.iter().map(name).collect::<Vec<_>>()
        };
        assert_eq!(stories(&html), ["article-903", "partners"]);

        html += &link(&format!("{slug}?from=top"), long);
        html += &link(&format!("{slug}?from=list"), long);
        html += &format!("</main><footer>{}</footer>{}", story(904), story(905));
        assert_eq!(
            stories(&html),
            [
                "article-903",
                "how-the-storm-closed-airports?from=top",
                "article-905"
            ]
        );
    }

    #[test]
    fn links_that_do_something_are_left_alone() {
        let is_action = |path: &str| {
            let url = Url::parse("https://news.example/").unwrap();
            super::is_action(&url.join(path).unwrap())
        };
        for path in [
            "/unsubscribe?u=abc&id=77",
            "/account/Log-Out",
            "/news/opt_out.php",
            "/confirm-your-email",
            "/item?id=5&action=delete",
            "/a?do=vote",
        ] {
            assert!(is_action(path), "{path}");
        }
        for path in [
            "/a?id=1",
            "/2026/12/23/senate-to-vote-on-storm-aid",
            "/how-to-remove-candle-wax.html",
        ] {
            assert!(!is_action(path), "{path}");
        }
    }

    #[test]
    fn no_page_takes_all_the_room() {
        let list = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            take_turns(vec![list("a1 a2 a3"), list("b1"), list("c1 c2")]),
            ["a1", "b1", "c1", "a2", "c2", "a3"]
        );
    }
}
