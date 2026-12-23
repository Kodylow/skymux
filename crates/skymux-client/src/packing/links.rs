//! Finds the stories on a front page.

use url::Url;

/// Shorter links are mostly menus: "Sport", "Sign in", "Terms of use".
const MIN_HEADLINE_CHARS: usize = 25;
/// For languages that put several words into each character.
const MIN_HEADLINE_BYTES: usize = 45;
const MAX_PER_PAGE: usize = 12;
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

/// The text of `html` without tags.
fn text(html: &str) -> String {
    let mut text = String::new();
    for (n, part) in html.split('<').enumerate() {
        let shown = if n == 0 {
            part
        } else {
            part.split_once('>').map_or("", |(_, shown)| shown)
        };
        text.push_str(shown);
        text.push(' ');
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Links in an Express page to other pages of the same site that read like headlines, in the order
/// of the page. The relay wrote `html`, so `accept` must check each address as if someone had typed
/// it. It returns the address to use, or `None` to pass over the link.
pub(super) fn story_links(
    page: &str,
    html: &str,
    accept: impl Fn(&str) -> Option<String>,
) -> Vec<String> {
    let Ok(page) = Url::parse(page) else {
        return Vec::new();
    };
    let mut stories: Vec<String> = Vec::new();
    for link in html.split(HREF).skip(1) {
        let Some((address, rest)) = link.split_once('"') else {
            continue;
        };
        let Some((_, rest)) = rest.split_once('>') else {
            continue;
        };
        let end = rest.find("</a").unwrap_or(rest.len());
        let headline = text(&rest[..end]);
        if headline.chars().count() < MIN_HEADLINE_CHARS && headline.len() < MIN_HEADLINE_BYTES {
            continue;
        }
        let address = format!("url={address}");
        let mut address = url::form_urlencoded::parse(address.as_bytes());
        let Some(url) = address.next().and_then(|(_, url)| Url::parse(&url).ok()) else {
            continue;
        };
        let is_other_page = (url.path(), url.query()) != (page.path(), page.query());
        if !is_other_page || url.path() == "/" || !is_same_site(&page, &url) {
            continue;
        }
        if let Some(url) = accept(url.as_str()).filter(|url| !stories.contains(url)) {
            stories.push(url);
        }
        if stories.len() == MAX_PER_PAGE {
            break;
        }
    }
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
    fn no_page_takes_all_the_room() {
        let list = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            take_turns(vec![list("a1 a2 a3"), list("b1"), list("c1 c2")]),
            ["a1", "b1", "c1", "a2", "c2", "a3"]
        );
    }
}
