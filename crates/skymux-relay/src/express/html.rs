//! Rewrites a page's HTML so that it needs nothing else, and lists what must be sent with it.

use super::images::MAX_WIDTH;
use encoding_rs::Encoding;
use lol_html::html_content::{ContentType, Element};
use lol_html::{doc_comments, element, text, HtmlRewriter, MemorySettings, Settings};
use std::cell::RefCell;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use url::Url;

const MAX_IMAGES: usize = 40;
/// How far into a page browsers look for its encoding.
const CHARSET_SCAN_BYTES: usize = 1024;
/// Below this much text, a page that has scripts is probably empty until they run.
const MIN_TEXT_CHARS: usize = 200;

/// Unclosed elements and huge tags cost the square of their number, so a small page could hold a
/// core for minutes. The work stops at the first piece that ends after the budget. The memory
/// limit bounds one tag, and with it one piece.
const CPU_BUDGET: Duration = Duration::from_secs(2);
const PIECE_BYTES: usize = 16 * 1024;
const MAX_REWRITER_MEMORY: usize = 256 * 1024;

pub(super) struct Page {
    pub(super) html: Vec<u8>,
    pub(super) parts: Parts,
}

#[derive(Default)]
pub(super) struct Parts {
    pub(super) stylesheets: Vec<Url>,
    pub(super) images: Vec<Url>,
    pub(super) inline_css: String,
    /// Class and id names in the page, for dropping CSS that cannot match.
    pub(super) names: HashSet<String>,
    has_scripts: bool,
}

impl Page {
    /// True when the page shows next to nothing without its scripts.
    pub(super) fn needs_scripts(&self) -> bool {
        self.parts.has_scripts
            && self.parts.images.len() < 2
            && !has_text(&self.html, MIN_TEXT_CHARS)
    }

    /// Put `css` at the end of the head.
    pub(super) fn add_css(&mut self, css: &str) {
        // A stylesheet must not be able to close the element it is put in.
        let css = css.replace("</", "<\\/");
        let style = format!("<style>{css}\nimg{{max-width:100%;height:auto}}</style>");
        let at = find(&self.html, b"</head").unwrap_or(0);
        self.html.splice(at..at, style.into_bytes());
    }
}

fn find(html: &[u8], tag: &[u8]) -> Option<usize> {
    html.windows(tag.len())
        .position(|w| w.eq_ignore_ascii_case(tag))
}

/// Whether the body has at least `min` characters of text, not counting `<noscript>`.
fn has_text(html: &[u8], min: usize) -> bool {
    let mut rest = &html[find(html, b"<body").unwrap_or(0)..];
    let mut seen = 0;
    while seen < min && !rest.is_empty() {
        let text = rest.iter().position(|b| *b == b'<').unwrap_or(rest.len());
        // Count characters, not the extra bytes that non-Latin scripts take in UTF-8.
        let visible = |b: &&u8| !b.is_ascii_whitespace() && (**b & 0xc0) != 0x80;
        seen += rest[..text].iter().filter(visible).count();
        rest = &rest[text..];
        let noscript = rest
            .get(..9)
            .is_some_and(|t| t.eq_ignore_ascii_case(b"<noscript"));
        let end = if noscript {
            find(rest, b"</noscript>").map(|at| at + b"</noscript>".len())
        } else {
            rest.iter().position(|b| *b == b'>').map(|at| at + 1)
        };
        rest = end.map_or(&[], |end| &rest[end..]);
    }
    seen >= min
}

/// The page as UTF-8, whatever encoding it came in.
fn decode(body: &[u8], content_type: &str) -> String {
    let label = |s: &str| {
        let at = s.to_ascii_lowercase().find("charset=")? + "charset=".len();
        let value = s[at..].trim_start_matches(['"', '\'', ' ']);
        let end = value.find(|c: char| !(c.is_ascii_alphanumeric() || "-_:.+".contains(c)));
        Encoding::for_label(&value.as_bytes()[..end.unwrap_or(value.len())])
    };
    let start = String::from_utf8_lossy(&body[..body.len().min(CHARSET_SCAN_BYTES)]);
    let encoding = label(content_type)
        .or_else(|| label(&start))
        .unwrap_or(encoding_rs::UTF_8);
    // A byte order mark wins over both labels.
    encoding.decode(body).0.into_owned()
}

fn web_url(base: &Url, href: &str) -> Option<Url> {
    let url = base.join(href.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// Smallest `srcset` candidate that still fills the column, or the largest there is.
fn pick_srcset(srcset: &str) -> Option<&str> {
    let mut sized: Vec<(u32, &str)> = srcset
        .split(", ")
        .filter_map(|c| {
            let mut words = c.split_whitespace();
            let src = words.next()?;
            let width = words.next()?.strip_suffix('w')?.parse().ok()?;
            Some((width, src))
        })
        .collect();
    sized.sort_unstable();
    let fit = sized.iter().find(|(w, _)| *w >= MAX_WIDTH);
    fit.or(sized.last()).map(|(_, src)| *src)
}

fn image_source(el: &Element, base: &Url) -> Option<Url> {
    let sets = ["srcset", "data-srcset"];
    let from_set = sets.iter().filter_map(|a| el.get_attribute(a));
    let mut from_set = from_set.filter_map(|s| web_url(base, pick_srcset(&s)?));
    // Pages that load images late keep the real address in `data-src`.
    let plain = ["data-src", "src"];
    let mut plain = plain.iter().filter_map(|a| el.get_attribute(a));
    from_set
        .next()
        .or_else(|| plain.find_map(|s| web_url(base, &s)))
}

/// Turn an image into an empty slot, which a style sent later fills.
fn empty_slot(el: &mut Element, base: &Url, images: &mut Vec<Url>) {
    if let Some(url) = image_source(el, base) {
        let known = images.iter().position(|u| *u == url);
        let slot = known.unwrap_or(images.len());
        if known.is_none() && slot < MAX_IMAGES {
            images.push(url);
        }
        if slot < images.len() {
            let class = el.get_attribute("class").unwrap_or_default();
            // Fails only for an invalid attribute name.
            let _ = el.set_attribute("class", &format!("{class} skymux-i{slot}"));
        }
    }
    for attr in ["src", "srcset", "sizes", "loading"] {
        el.remove_attribute(attr);
    }
}

/// Send links back through Express, so the next page is as quick as this one.
fn rewrite_link(el: &mut Element, base: &Url) {
    // The page may not open windows.
    el.remove_attribute("target");
    let Some(href) = el.get_attribute("href").filter(|h| !h.starts_with('#')) else {
        return;
    };
    match web_url(base, &href) {
        Some(url) => {
            let url = url::form_urlencoded::byte_serialize(url.as_str().as_bytes());
            let _ = el.set_attribute("href", &format!("/page?url={}", url.collect::<String>()));
        }
        None => el.remove_attribute("href"),
    }
}

/// `None` when the page cannot be read.
pub(super) fn simplify(body: &[u8], content_type: &str, base: &Url) -> Option<Page> {
    let source = decode(body, content_type);
    let parts = RefCell::new(Parts::default());
    let mut html = Vec::with_capacity(source.len());
    let original = base.as_str().replace('&', "&amp;").replace('"', "&quot;");
    let bar = format!(
        "<p style=\"margin:0;padding:12px 16px;font:15px/1.4 system-ui;background:#ddf3ef;color:#0f1b2d\">\
         Express page, loaded without your sign-in. \
         <a style=\"color:#0b7268;text-decoration:underline\" href=\"{original}\">Open the full page</a></p>"
    );
    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                element!("script", |_| {
                    parts.borrow_mut().has_scripts = true;
                    Ok(())
                }),
                element!(
                    "script, iframe, object, embed, video, audio, source, template, base, meta[http-equiv], meta[charset]",
                    |el| {
                        el.remove();
                        Ok(())
                    }
                ),
                element!("*", |el| {
                    let mut parts = parts.borrow_mut();
                    for attr in ["class", "id"] {
                        if let Some(v) = el.get_attribute(attr) {
                            parts.names.extend(v.split_whitespace().map(str::to_string));
                        }
                    }
                    if el.tag_name() == "img" {
                        empty_slot(el, base, &mut parts.images);
                    }
                    let useless: Vec<String> = el
                        .attributes()
                        .iter()
                        .map(|a| a.name())
                        .filter(|n| n.starts_with("on") || n.starts_with("data-") || n == "integrity")
                        .collect();
                    for name in useless {
                        el.remove_attribute(&name);
                    }
                    Ok(())
                }),
                element!("a[href], area[href]", |el| {
                    rewrite_link(el, base);
                    Ok(())
                }),
                element!("link", |el| {
                    let rel = el.get_attribute("rel").unwrap_or_default();
                    let print = el.get_attribute("media").is_some_and(|m| m == "print");
                    if rel.eq_ignore_ascii_case("stylesheet") && !print {
                        let url = el.get_attribute("href").and_then(|h| web_url(base, &h));
                        parts.borrow_mut().stylesheets.extend(url);
                    }
                    el.remove();
                    Ok(())
                }),
                element!("style", |el| {
                    el.remove();
                    Ok(())
                }),
                text!("style", |t| {
                    parts.borrow_mut().inline_css.push_str(t.as_str());
                    Ok(())
                }),
                element!("body", |el| {
                    el.prepend(&bar, ContentType::Html);
                    Ok(())
                }),
            ],
            document_content_handlers: vec![doc_comments!(|c| {
                c.remove();
                Ok(())
            })],
            memory_settings: MemorySettings {
                max_allowed_memory_usage: MAX_REWRITER_MEMORY,
                ..MemorySettings::default()
            },
            ..Settings::default()
        },
        |chunk: &[u8]| html.extend_from_slice(chunk),
    );
    let started = Instant::now();
    for piece in source.as_bytes().chunks(PIECE_BYTES) {
        rewriter.write(piece).ok()?;
        if started.elapsed() > CPU_BUDGET {
            return None;
        }
    }
    rewriter.end().ok()?;
    let parts = parts.into_inner();
    Some(Page { html, parts })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str) -> (String, Parts) {
        let base = Url::parse("https://news.example/a/b?c=1&d=2").unwrap();
        let page = simplify(html.as_bytes(), "text/html", &base).unwrap();
        (String::from_utf8(page.html).unwrap(), page.parts)
    }

    #[test]
    fn nothing_that_runs_or_loads_is_left() {
        let (html, parts) = page(
            r#"<head><base href="//evil.example"><meta http-equiv=refresh content="0;url=//evil.example">
            <link rel=stylesheet href=/s.css><link rel=preconnect href=//cdn.example><style>p{a:b}</style></head>
            <body onload=x()><script>x()</script><iframe src=/f></iframe><!-- c -->
            <img src=1.png data-src=/2.png onerror=x()><p id=top class="a b" data-x=1 onclick=x()>Hi</p></body>"#,
        );
        for gone in [
            "<script",
            "x()",
            "iframe",
            "evil",
            "cdn",
            "preconnect",
            "data-",
            "png",
            "<!--",
            "<style",
        ] {
            assert!(!html.contains(gone), "{gone} in {html}");
        }
        assert!(
            html.contains(r#"<p id=top class="a b""#) || html.contains("Hi</p>"),
            "{html}"
        );
        assert_eq!(parts.stylesheets[0].as_str(), "https://news.example/s.css");
        assert_eq!(parts.images[0].as_str(), "https://news.example/2.png");
        assert_eq!(parts.inline_css, "p{a:b}");
        assert!(["top", "a", "b"].iter().all(|n| parts.names.contains(*n)));
    }

    #[test]
    fn links_stay_in_express_and_the_full_page_is_one_tap_away() {
        let (html, _) = page(
            r##"<body><a href="/x?q=a b&amp;r=1" target=_blank>1</a><a href="#s">2</a><a href="javascript:x()">3</a></body>"##,
        );
        assert!(
            html.contains("/page?url=https%3A%2F%2Fnews.example%2Fx%3Fq%3Da%2520b%26"),
            "{html}"
        );
        assert!(html.contains(r##"href="#s""##));
        assert!(!html.contains("javascript:") && !html.contains("_blank"));
        assert!(html.contains(r#"href="https://news.example/a/b?c=1&amp;d=2">Open the full page"#));
    }

    #[test]
    fn repeated_images_share_a_slot_and_extra_ones_stay_empty() {
        let many: String = (0..MAX_IMAGES + 5)
            .map(|i| format!("<img src={i}.png>"))
            .collect();
        let (html, parts) = page(&format!("<body><img src=0.png>{many}</body>"));
        assert_eq!(parts.images.len(), MAX_IMAGES);
        assert_eq!(html.matches("skymux-i0\"").count(), 2);
        assert!(!html.contains(&format!("skymux-i{MAX_IMAGES}")));
    }

    #[test]
    fn srcset_picks_the_size_for_a_phone() {
        assert_eq!(
            pick_srcset("a.jpg 320w, b.jpg 800w, c.jpg 1600w"),
            Some("b.jpg")
        );
        assert_eq!(pick_srcset("a.jpg 320w"), Some("a.jpg"));
        assert_eq!(pick_srcset("a.jpg 2x"), None);
    }

    #[test]
    fn other_encodings_become_utf8() {
        assert_eq!(decode(b"caf\xe9", "text/html; charset=ISO-8859-1"), "café");
        assert_eq!(
            decode(b"<meta charset=\"shift_jis\">\x93\xfa\x96\x7b", "text/html"),
            "<meta charset=\"shift_jis\">日本"
        );
        assert_eq!(decode("日本".as_bytes(), "text/html"), "日本");
        assert_eq!(
            decode("\u{feff}é".as_bytes(), "text/html; charset=latin1"),
            "é"
        );
        decode(b"\xff\xfe\xfd", "text/html; charset=");
    }

    #[test]
    fn pages_that_are_empty_without_scripts_are_noticed() {
        let base = Url::parse("https://app.example/").unwrap();
        let needs = |html: &str| {
            let page = simplify(html.as_bytes(), "text/html", &base).unwrap();
            page.needs_scripts()
        };
        let long = "word ".repeat(100);
        assert!(needs(
            "<body><div id=root></div><script src=a.js></script></body>"
        ));
        assert!(needs(&format!(
            "<body><noscript>{long}</noscript><script>x</script></body>"
        )));
        assert!(!needs(&format!(
            "<body><p>{long}</p><script>x</script></body>"
        )));
        assert!(!needs("<body><h1>Example Domain</h1></body>"));
    }

    #[test]
    fn a_stylesheet_cannot_close_its_element() {
        let base = Url::parse("https://a.example/").unwrap();
        let mut page = simplify(b"<head></head><body>x</body>", "", &base).unwrap();
        page.add_css("p{content:\"</style><script>\"}");
        let html = String::from_utf8(page.html).unwrap();
        assert_eq!(html.matches("</style").count(), 1);
        assert!(html.find("</style>").unwrap() < html.find("</head>").unwrap());
    }

    #[test]
    fn a_page_built_to_be_slow_is_given_up() {
        let base = Url::parse("https://a.example/").unwrap();
        let n = 256 * 1024;
        let nested = "<b>".repeat(n) + &"</i>".repeat(n);
        let attributes: String = (0..n).map(|i| format!("on{i:x} ")).collect();
        for html in [nested, format!("<p {attributes}>x</p>")] {
            let started = Instant::now();
            assert!(simplify(html.as_bytes(), "text/html", &base).is_none());
            assert!(started.elapsed() < CPU_BUDGET * 5);
        }
    }
}
