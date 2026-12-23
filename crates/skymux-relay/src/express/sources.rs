//! Finds the addresses that a page's elements point to, wherever the page keeps them.

use lol_html::html_content::Element;
use url::Url;

pub(super) const MAX_WIDTH: u32 = 640;

/// Where scripts that load images late keep the address, most common first.
const LATE_SOURCES: [&str; 6] = [
    "data-src",
    "data-lazy-src",
    "data-original",
    "data-lazy",
    "data-lazyload",
    "data-url",
];

/// An attribute as the page meant it: the rewriter hands over the raw source, where `&` in an
/// address is written `&amp;`.
pub(crate) fn attribute(el: &Element, name: &str) -> Option<String> {
    let raw = el.get_attribute(name)?;
    if !raw.contains('&') {
        return Some(raw);
    }
    let mut value = raw;
    for (entity, character) in [
        ("&quot;", "\""),
        ("&#34;", "\""),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&#x2F;", "/"),
        ("&#38;", "&"),
        ("&#x26;", "&"),
        ("&#038;", "&"),
        ("&amp;", "&"),
    ] {
        value = value.replace(entity, character);
    }
    Some(value)
}

pub(crate) fn web_url(base: &Url, href: &str) -> Option<Url> {
    let href = href.trim();
    let url = base.join(href).ok()?;
    (!href.is_empty() && matches!(url.scheme(), "http" | "https")).then_some(url)
}

/// The addresses in a `srcset`, each with its width or its pixel density. An address may contain
/// commas, but ends at a space.
fn srcset_candidates(srcset: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    let mut rest = srcset;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if rest.is_empty() {
            return found;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (src, after) = rest.split_at(end);
        let bare = src.trim_end_matches(',');
        if bare.len() < src.len() {
            found.push((bare, ""));
            rest = after;
        } else {
            let (size, after) = after.split_once(',').unwrap_or((after, ""));
            found.push((bare, size.trim()));
            rest = after;
        }
    }
}

/// Smallest `srcset` candidate that still fills the column, or the largest there is.
pub(super) fn pick_srcset(srcset: &str) -> Option<&str> {
    let candidates = srcset_candidates(srcset);
    let widths = candidates.iter().filter_map(|(src, size)| {
        let width: u32 = size
            .split_whitespace()
            .next()?
            .strip_suffix('w')?
            .parse()
            .ok()?;
        Some((width, *src))
    });
    let mut widths: Vec<_> = widths.collect();
    widths.sort_unstable();
    let fit = widths.iter().find(|(w, _)| *w >= MAX_WIDTH);
    // Without widths, the first one is meant for ordinary screens.
    fit.or(widths.last())
        .map(|(_, src)| *src)
        .or(candidates.first().map(|(src, _)| *src))
}

/// Whether an address looks like the blank picture that a script replaces.
fn is_placeholder(url: &Url) -> bool {
    let name = url.path().rsplit('/').next().unwrap_or("");
    let name = name.to_ascii_lowercase();
    [
        "blank",
        "spacer",
        "placeholder",
        "transparent",
        "pixel",
        "1x1",
        "lazy",
        "loading",
    ]
    .iter()
    .any(|word| name.contains(word))
}

fn is_image_address(value: &str) -> bool {
    let path = value.split(['?', '#']).next().unwrap_or("");
    let path = path.to_ascii_lowercase();
    !value.contains(char::is_whitespace)
        && value.contains('/')
        && [".jpg", ".jpeg", ".png", ".webp", ".gif"]
            .iter()
            .any(|end| path.ends_with(end))
}

pub(super) fn image_source(el: &Element, base: &Url) -> Option<Url> {
    let from_set = |name| web_url(base, pick_srcset(&attribute(el, name)?)?);
    let plain = |name| web_url(base, &attribute(el, name)?);
    let src = plain("src");
    let any_late = || {
        let attributes = el.attributes().iter().map(|a| a.name());
        let mut late = attributes.filter(|name| name.starts_with("data-"));
        late.find_map(|name| {
            let value = attribute(el, &name).filter(|v| is_image_address(v))?;
            web_url(base, &value)
        })
    };
    from_set("data-srcset")
        .or_else(|| from_set("data-lazy-srcset"))
        .or_else(|| from_set("srcset").filter(|url| !is_placeholder(url)))
        .or_else(|| LATE_SOURCES.iter().find_map(|name| plain(name)))
        .or_else(|| src.clone().filter(|url| !is_placeholder(url)))
        .or_else(any_late)
        .or(src)
}

/// Whether an image is there to count readers. Loading it would tell on them and show nothing.
pub(crate) fn is_tracker(el: &Element) -> bool {
    let tiny = |name| {
        let size = el
            .get_attribute(name)
            .and_then(|v| v.trim().parse::<u32>().ok());
        size.is_some_and(|size| size <= 2)
    };
    let style = el.get_attribute("style").unwrap_or_default();
    // With a `srcset`, a width and height of 1 only say that the picture is square.
    let pixel = tiny("width") && tiny("height") && !el.has_attribute("srcset");
    pixel || style.replace(' ', "").contains("display:none")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srcset_picks_the_size_for_a_phone() {
        assert_eq!(
            pick_srcset("a.jpg 320w, b.jpg 800w, c.jpg 1600w"),
            Some("b.jpg")
        );
        assert_eq!(pick_srcset("a.jpg 320w"), Some("a.jpg"));
        assert_eq!(pick_srcset("a.jpg, b.jpg 2x"), Some("a.jpg"));
        assert_eq!(
            pick_srcset("/w_1,h_2/a.jpg 90w,/w_3,h_4/b.jpg 700w"),
            Some("/w_3,h_4/b.jpg")
        );
        assert_eq!(pick_srcset(" , "), None);
    }
}
