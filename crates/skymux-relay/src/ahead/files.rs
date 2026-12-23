//! Finds the files that a page asks for as soon as a browser reads it.

use crate::express::sources::{attribute, is_tracker, web_url};
use lol_html::html_content::Element;
use lol_html::{element, text, HtmlRewriter, MemorySettings, Settings};
use skymux_proto::ahead::{AheadFile, FileKind, MAX_AHEAD_FILES};
use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use url::Url;

const PIECE_BYTES: usize = 16 * 1024;
const MAX_PARSER_MEMORY: usize = 256 * 1024;
/// A small page can be made to take minutes to read.
const CPU_BUDGET: Duration = Duration::from_secs(1);
/// Longer addresses are mostly for counting readers, and differ each time.
const MAX_URL_BYTES: usize = 500;
/// Images further down are often never seen.
const MAX_IMAGES: usize = 20;
/// A stylesheet with more fonts than this offers a choice, and nobody can tell which are used.
const MAX_FONTS: usize = 4;

/// What a page needs, in the order in which it asks.
#[derive(Default)]
pub(super) struct Found {
    pub(super) files: Vec<AheadFile>,
    /// Hosts that the page itself says it will need.
    pub(super) hosts: Vec<String>,
    seen: HashSet<String>,
}

impl Found {
    fn add(&mut self, url: Option<Url>, kind: FileKind, cors: bool) {
        let Some(mut url) = url.filter(is_worth_asking) else {
            return;
        };
        url.set_fragment(None);
        if self.files.len() < MAX_AHEAD_FILES && self.seen.insert(url.to_string()) {
            let url = url.to_string();
            self.files.push(AheadFile { url, kind, cors });
        }
    }

    fn images(&self) -> usize {
        let images = self.files.iter().filter(|f| f.kind == FileKind::Image);
        images.count()
    }
}

/// Only encrypted files on the usual port and without a name and password.
fn is_worth_asking(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.domain().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.as_str().len() <= MAX_URL_BYTES
}

fn has(el: &Element, name: &str) -> bool {
    el.has_attribute(name)
}

fn script_kind(el: &Element) -> Option<FileKind> {
    let kind = el.get_attribute("type").unwrap_or_default();
    let is_module = kind.eq_ignore_ascii_case("module");
    let runs = is_module || kind.is_empty() || kind.to_ascii_lowercase().contains("javascript");
    if !runs || has(el, "nomodule") {
        return None;
    }
    Some(if has(el, "async") {
        FileKind::LateScript
    } else if is_module || has(el, "defer") {
        FileKind::Script
    } else {
        FileKind::BlockingScript
    })
}

fn add_link(el: &Element, base: &Url, found: &mut Found) {
    let url = attribute(el, "href").and_then(|href| web_url(base, &href));
    let cors = has(el, "crossorigin");
    let is_print = el
        .get_attribute("media")
        .is_some_and(|m| m.contains("print"));
    let rel = el
        .get_attribute("rel")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let rel: Vec<&str> = rel.split_whitespace().collect();
    if rel.contains(&"stylesheet") && !rel.contains(&"alternate") && !is_print {
        found.add(url, FileKind::Style, cors);
    } else if rel.contains(&"modulepreload") {
        found.add(url, FileKind::Script, true);
    } else if rel.contains(&"preload") && !has(el, "media") && !has(el, "imagesrcset") {
        match el.get_attribute("as").unwrap_or_default().as_str() {
            "style" => found.add(url, FileKind::Style, cors),
            "script" => found.add(url, FileKind::Script, cors),
            "font" => found.add(url, FileKind::Font, true),
            "image" => found.add(url, FileKind::Image, cors),
            _ => {}
        }
    } else if rel.contains(&"preconnect") {
        let host = url.filter(is_worth_asking);
        let host = host.and_then(|url| url.domain().map(str::to_string));
        found.hosts.extend(host);
    }
}

fn add_image(el: &Element, base: &Url, found: &mut Found) {
    let is_lazy = el
        .get_attribute("loading")
        .is_some_and(|l| l.eq_ignore_ascii_case("lazy"));
    // Which one of a set a browser picks depends on the screen.
    if is_lazy || has(el, "srcset") || is_tracker(el) || found.images() >= MAX_IMAGES {
        return;
    }
    let url = attribute(el, "src").and_then(|src| web_url(base, &src));
    found.add(url, FileKind::Image, has(el, "crossorigin"));
}

/// Whatever could be read of `html`, the page at `address`.
pub(super) fn in_page(html: &str, address: &Url) -> Found {
    let base = RefCell::new(address.clone());
    let found = RefCell::new(Found::default());
    let css = RefCell::new(String::new());
    // A `<picture>` lets the browser choose.
    let in_picture = RefCell::new(false);
    let settings = Settings {
        element_content_handlers: vec![
            element!("base[href]", |el| {
                let href = attribute(el, "href").unwrap_or_default();
                if let Some(url) = web_url(address, &href) {
                    base.replace(url);
                }
                Ok(())
            }),
            element!("link[href]", |el| {
                add_link(el, &base.borrow(), &mut found.borrow_mut());
                Ok(())
            }),
            element!("script[src]", |el| {
                if let Some(kind) = script_kind(el) {
                    let is_module = kind == FileKind::Script && !has(el, "defer");
                    let url = attribute(el, "src").and_then(|src| web_url(&base.borrow(), &src));
                    let cors = is_module || has(el, "crossorigin");
                    found.borrow_mut().add(url, kind, cors);
                }
                Ok(())
            }),
            element!("picture source", |_| {
                in_picture.replace(true);
                Ok(())
            }),
            element!("img[src]", |el| {
                if !in_picture.replace(false) {
                    add_image(el, &base.borrow(), &mut found.borrow_mut());
                }
                Ok(())
            }),
            text!("style", |t| {
                css.borrow_mut().push_str(t.as_str());
                Ok(())
            }),
        ],
        memory_settings: MemorySettings {
            max_allowed_memory_usage: MAX_PARSER_MEMORY,
            ..MemorySettings::default()
        },
        ..Settings::default()
    };
    let started = Instant::now();
    let mut reader = HtmlRewriter::new(settings, |_: &[u8]| {});
    let pieces = html.as_bytes().chunks(PIECE_BYTES);
    let read_all = pieces
        .take_while(|_| started.elapsed() < CPU_BUDGET)
        .all(|piece| reader.write(piece).is_ok());
    if read_all {
        let _ = reader.end();
    } else {
        drop(reader);
    }
    in_styles(&css.borrow(), &base.borrow(), &mut found.borrow_mut());
    found.into_inner()
}

/// Adds the stylesheets and fonts that `css`, which came from `address`, asks for.
pub(super) fn in_styles(css: &str, address: &Url, found: &mut Found) {
    for import in crate::express::css::imports(css) {
        found.add(web_url(address, &import), FileKind::Style, false);
    }
    let faces: Vec<&str> = css
        .split("@font-face")
        .skip(1)
        .filter_map(|rest| rest.split_once('}').map(|(face, _)| face))
        // Big fonts come in parts, one for each kind of writing.
        .filter(|face| !face.contains("unicode-range") || face.contains("U+0000-00FF"))
        .collect();
    if faces.len() > MAX_FONTS {
        return;
    }
    for face in faces {
        let sources = face.split("url(").skip(1);
        let mut addresses = sources.filter_map(|rest| rest.split_once(')').map(|(url, _)| url));
        // Every browser that this is for takes the newest format.
        let newest = addresses.find(|url| url.contains(".woff2"));
        let url = newest.and_then(|url| web_url(address, url.trim().trim_matches(['"', '\''])));
        found.add(url, FileKind::Font, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FileKind::*;

    fn found(html: &str) -> Vec<(String, FileKind, bool)> {
        let page = Url::parse("https://a.example/").unwrap();
        let files = in_page(html, &page).files.into_iter();
        files.map(|f| (f.url, f.kind, f.cors)).collect()
    }

    #[test]
    fn finds_what_a_browser_asks_for_first() {
        let html = r#"<head><link rel="stylesheet" href="/s.css?a=1&amp;b=2#x">
            <link rel=stylesheet href=p.css media=print>
            <link rel=preload as=font href="//f.example/f.woff2">
            <script src="b.js"></script><script defer src="d.js"></script>
            <script async src="t.js"></script><script type=module src="m.js"></script>
            <script nomodule src="old.js"></script><script type="text/template" src="x"></script>
            <style>@font-face{src:url('g.eot'),url("g.woff2") format("woff2")}</style></head>
            <img src=i.jpg><img src=later.jpg loading=lazy><img src=one.jpg srcset="two.jpg 2x">
            <picture><source srcset=p.webp><img src=p.jpg></picture><img src=j.jpg>
            <img src="data:image/gif;base64,AA"><img src="http://a.example/plain.jpg">
            <img src=count.gif width=1 height=1><img src=i.jpg>"#;
        let expected = [
            ("https://a.example/s.css?a=1&b=2", Style, false),
            ("https://f.example/f.woff2", Font, true),
            ("https://a.example/b.js", BlockingScript, false),
            ("https://a.example/d.js", Script, false),
            ("https://a.example/t.js", LateScript, false),
            ("https://a.example/m.js", Script, true),
            ("https://a.example/i.jpg", Image, false),
            ("https://a.example/j.jpg", Image, false),
            ("https://a.example/g.woff2", Font, true),
        ];
        let expected = expected.map(|(url, kind, cors)| (url.to_string(), kind, cors));
        assert_eq!(found(html), expected);
    }

    #[test]
    fn leaves_out_fonts_that_nobody_can_choose_from() {
        let page = Url::parse("https://a.example/css/s.css").unwrap();
        let mut found = Found::default();
        let faces = |n| {
            let face = |i| format!("@font-face{{src:url(../{i}.woff2)}}");
            (0..n).map(face).collect::<String>()
        };
        in_styles(&faces(MAX_FONTS + 1), &page, &mut found);
        assert!(found.files.is_empty());
        in_styles("@import 'more.css';", &page, &mut found);
        in_styles(&faces(1), &page, &mut found);
        let urls: Vec<_> = found.files.iter().map(|f| f.url.as_str()).collect();
        let expected = [
            "https://a.example/css/more.css",
            "https://a.example/0.woff2",
        ];
        assert_eq!(urls, expected);
    }

    #[test]
    fn a_page_cannot_name_too_much() {
        let many: String = (0..1000)
            .map(|i| format!("<script src={i}.js></script><img src={i}.jpg>"))
            .collect();
        let files = found(&many);
        assert_eq!(files.len(), MAX_AHEAD_FILES);
        let images = files.iter().filter(|(_, kind, _)| *kind == Image);
        assert_eq!(images.count(), MAX_IMAGES);
    }
}
