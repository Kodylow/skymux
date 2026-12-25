//! Rewrites a page's HTML so that it needs nothing else, and lists what must be sent with it.

use super::described::Described;
use super::forms::{escape, Forms, OpenForm};
use super::pieces::BAR_MARK;
use super::sources::{attribute, image_source, is_tracker, pick_srcset, web_url};
use super::text_length::{find, text_length, TextLength};
use super::videos::{self, Videos};
use encoding_rs::Encoding;
use lol_html::html_content::{ContentType, Element, TextType};
use lol_html::{doc_comments, element, text, HtmlRewriter, MemorySettings, Settings};
use skymux_net::{read_address, Address};
use skymux_proto::express::piece_id;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use url::Url;

const MAX_IMAGES: usize = 60;
/// How many of them may be pictures behind something, which matter less.
const MAX_BACKGROUNDS: usize = 12;
/// How far into a page browsers look for its encoding.
const CHARSET_SCAN_BYTES: usize = 1024;
/// Below this much text, a page that has scripts is probably empty until they run.
const MIN_TEXT_CHARS: usize = 150;
/// The same for a page whose scripts have run, which may really be that short.
const MIN_RENDERED_CHARS: usize = 40;
/// Below this much text outside links and buttons, a page that has scripts may be a frame of menus
/// around content that they load.
const MIN_PROSE_CHARS: usize = 600;
/// A page with this much text is an index, such as a front page, even if it is all links.
const INDEX_CHARS: usize = 1500;
/// Images inside the page's own HTML, such as icons and drawings, are left there up to this.
const MAX_DATA_URL_BYTES: usize = 48 * 1024;
/// How links and searches start here. The client answers these addresses.
const PAGE_HREF: &str = "href=\"/page?url=";
const FIND_ACTION: &str = "action=\"/find\"";
/// Stands in for `<noscript>`, whose content a parser would otherwise treat as text.
const NOSCRIPT: &str = "skymux-noscript";
/// Undoes what pages do to hide text until a script shows it. Common animation libraries mark such
/// text with these names.
const REVEAL_CSS: &str = "[data-aos],.wow,.elementor-invisible,.reveal,.fade-in,.animate-on-scroll\
    {opacity:1!important;visibility:visible!important;transform:none!important}";

/// Unclosed elements and huge tags cost the square of their number, so a small page could hold a
/// core for minutes. The work stops at the first piece that ends after the budget. The memory
/// limit bounds one tag, and with it one piece.
const CPU_BUDGET: Duration = Duration::from_secs(2);
const PIECE_BYTES: usize = 16 * 1024;
const MAX_REWRITER_MEMORY: usize = 256 * 1024;

pub(super) struct Page {
    pub(super) html: Vec<u8>,
    pub(super) parts: Parts,
    forms: Forms,
    address: Url,
    /// The video that the page is about, if no link in it plays one.
    video: Option<Url>,
}

#[derive(Default)]
pub(super) struct Parts {
    pub(super) stylesheets: Vec<Url>,
    pub(super) images: Vec<Slot>,
    pub(super) inline_css: String,
    /// Class and id names in the page, for dropping CSS that cannot match.
    pub(super) names: HashSet<String>,
    has_scripts: bool,
}

/// The site marks its main picture.
const HINT_FIRST: u8 = 0;
const HINT_NONE: u8 = 1;
/// The site says that it can wait, or it is behind something.
const HINT_LATER: u8 = 2;

/// An image to send after the text, and where the page shows it.
#[derive(Debug, PartialEq)]
pub(super) struct Slot {
    pub(super) url: Url,
    /// In an `<img>`, which has the class `skymux-i` and the slot's id.
    pub(super) content: bool,
    /// Behind something, which has the class `skymux-b` and the slot's id.
    pub(super) background: bool,
    /// How early the site's own hints put it. The smallest comes first.
    pub(super) hint: u8,
}

impl Slot {
    /// Comes from the address, not from the image's place in the page, so a new image at the top
    /// doesn't change the text around all the others.
    pub(super) fn id(&self) -> String {
        format!("{:x}", self.number())
    }

    pub(super) fn number(&self) -> u64 {
        piece_id(&[0; 16], self.url.as_str().as_bytes())
    }
}

impl Page {
    /// True when the page shows next to nothing without its scripts.
    pub(super) fn needs_scripts(&self) -> bool {
        self.parts.has_scripts && self.parts.images.len() < 2 && self.text().all < MIN_TEXT_CHARS
    }

    /// True when there is next to nothing to see even though the scripts have run.
    pub(super) fn is_empty(&self) -> bool {
        self.parts.images.is_empty() && self.text().all < MIN_RENDERED_CHARS
    }

    pub(super) fn has_scripts(&self) -> bool {
        self.parts.has_scripts
    }

    /// True when its scripts probably add something worth reading.
    pub(super) fn wants_scripts(&self) -> bool {
        let text = self.text();
        self.parts.has_scripts && text.prose < MIN_PROSE_CHARS && text.all < INDEX_CHARS
    }

    /// True when the page is mainly for signing in, which works only on the full page.
    pub(super) fn is_sign_in(&self) -> bool {
        let text = self.text();
        self.forms.has_password && text.prose < MIN_PROSE_CHARS && text.all < INDEX_CHARS
    }

    /// Call this on a page whose scripts have run, with the page as it was before.
    pub(super) fn keep_described(&mut self, earlier: &mut Self) {
        self.video = self.video.take().or(earlier.video.take());
        self.forms.take_described(&mut earlier.forms);
    }

    /// Where the site describes its search, if the page has none that works.
    pub(super) fn missing_description(&mut self) -> Option<Url> {
        self.forms.missing_description(&self.address)
    }

    pub(super) fn add_search(&mut self, search: Option<Described>) {
        self.forms.add_described(search);
    }

    /// Turn on the page's searches. What this adds is not part of the page's own text.
    pub(super) fn finish_forms(&mut self) {
        self.html = self.forms.finish(&self.html, &self.address);
        let bar = find(&self.html, BAR_MARK.as_bytes());
        if let (Some(url), Some(at)) = (&self.video, bar) {
            let at = at + BAR_MARK.len();
            self.html.splice(at..at, videos::link(url).into_bytes());
        }
    }

    /// Send links and searches to `home` on this relay, for a reader who has no client. Links that
    /// may hold a secret go straight to their site. Call this last.
    pub(super) fn lead_through(&mut self, home: &str) {
        let html = String::from_utf8_lossy(&self.html);
        let html = html.replace(FIND_ACTION, &format!("action=\"{home}/find\""));
        let mut parts = html.split(PAGE_HREF);
        let mut out = parts.next().unwrap_or("").to_string();
        for part in parts {
            let (address, after) = part.split_once('"').unwrap_or((part, ""));
            let typed = url::form_urlencoded::parse(format!("url={address}").as_bytes())
                .next()
                .map(|(_, url)| read_address(&url));
            match typed {
                Some(Address::Private(url)) => {
                    // The text can stand anywhere in a hostile page, so no quote may survive.
                    let url = escape(url.as_str()).replace('\'', "&#39;");
                    out += &format!("href=\"{url}\"");
                }
                _ => out += &format!("href=\"{home}?url={address}\""),
            }
            out += after;
        }
        self.html = out.into_bytes();
    }

    /// How much there is to read.
    pub(super) fn text(&self) -> TextLength {
        text_length(&self.html)
    }

    /// Put `css` at the end of the head.
    pub(super) fn add_css(&mut self, css: &str) {
        // A stylesheet must not be able to close the element it is put in.
        let css = css.replace("</", "<\\/");
        let style = format!("<style>{css}\nimg{{max-width:100%;height:auto}}{REVEAL_CSS}</style>");
        let at = find(&self.html, b"</head").unwrap_or(0);
        self.html.splice(at..at, style.into_bytes());
    }
}

fn replace_ignoring_case(text: &str, from: &str, to: &str) -> String {
    // Lowering only ASCII keeps every position the same.
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (at, _) in lower.match_indices(from) {
        out.push_str(&text[done..at]);
        out.push_str(to);
        done = at + from.len();
    }
    out + &text[done..]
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

impl Parts {
    /// The slot that shows `url`, or `None` when the page is full.
    fn slot(&mut self, url: Url) -> Option<&mut Slot> {
        let known = self.images.iter().position(|slot| slot.url == url);
        let at = known.unwrap_or(self.images.len());
        if known.is_none() && at < MAX_IMAGES {
            self.images.push(Slot {
                url,
                content: false,
                background: false,
                hint: HINT_LATER,
            });
        }
        self.images.get_mut(at)
    }
}

fn add_class(el: &mut Element, class: &str) {
    let classes = el.get_attribute("class").unwrap_or_default();
    // Fails only for an invalid attribute name.
    let _ = el.set_attribute("class", format!("{classes} {class}").trim());
}

/// Turn an image into an empty slot, which a style sent later fills. `from_picture` is the last
/// `<source>` of the `<picture>` around it.
fn empty_slot(el: &mut Element, base: &Url, from_picture: Option<Url>, parts: &mut Parts) {
    let source = image_source(el, base).or(from_picture);
    let inline = el.get_attribute("src").filter(|src| {
        source.is_none() && src.starts_with("data:image/") && src.len() <= MAX_DATA_URL_BYTES
    });
    let says = |name, value| {
        let given = el.get_attribute(name);
        given.is_some_and(|v| v.eq_ignore_ascii_case(value))
    };
    let hint = if says("fetchpriority", "high") {
        HINT_FIRST
    } else if says("loading", "lazy") {
        HINT_LATER
    } else {
        HINT_NONE
    };
    for attr in ["srcset", "sizes", "loading", "fetchpriority"] {
        el.remove_attribute(attr);
    }
    if inline.is_some() {
        return;
    }
    el.remove_attribute("src");
    if let Some(slot) = source.and_then(|url| parts.slot(url)) {
        slot.content = true;
        slot.hint = slot.hint.min(hint);
        add_class(el, &format!("skymux-i{}", slot.id()));
    }
}

/// The declarations of a `style` attribute. A semicolon inside brackets or quotes ends nothing.
fn declarations(style: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0;
    let mut quote = None;
    style.split(move |c| {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            _ => {}
        }
        c == ';' && depth <= 0 && quote.is_none()
    })
}

/// Show what waits for a script to fade it in, and give a background picture a slot.
fn rewrite_style(el: &mut Element, base: &Url, parts: &mut Parts) {
    let Some(style) = attribute(el, "style") else {
        return;
    };
    let mut kept = Vec::new();
    let mut fades_in = false;
    let mut background = None;
    for declaration in declarations(&style) {
        let (name, value) = declaration.split_once(':').unwrap_or((declaration, ""));
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        let address = value.split_once("url(").and_then(|(before, rest)| {
            let (address, after) = rest.split_once(')')?;
            let address = web_url(base, address.trim_matches(['"', '\'', ' ']))?;
            Some((address, format!("{name}:{before}{after}")))
        });
        match address {
            Some((address, rest)) if name.starts_with("background") => {
                background = Some(address);
                if name == "background" {
                    kept.push(rest);
                }
            }
            _ if name == "opacity" && value.parse() == Ok(0.0) => fades_in = true,
            _ if !name.is_empty() => kept.push(declaration.trim().to_string()),
            _ => {}
        }
    }
    if fades_in {
        // Such text usually also starts a little out of place.
        kept.retain(|d| !d.starts_with("transform") && !d.starts_with("visibility"));
    }
    let backgrounds = parts.images.iter().filter(|slot| slot.background).count();
    let background = background.filter(|_| backgrounds < MAX_BACKGROUNDS);
    if let Some(slot) = background.and_then(|url| parts.slot(url)) {
        slot.background = true;
        add_class(el, &format!("skymux-b{}", slot.id()));
    }
    let _ = el.set_attribute("style", &kept.join(";").replace('"', "&quot;"));
}

/// Whether an attribute does nothing without scripts. Styles may refer to a short `data-` one, so
/// those stay.
fn is_useless(name: &str, value: &str) -> bool {
    name.starts_with("on")
        || name == "integrity"
        || (name.starts_with("data-") && (value.len() > 24 || value.contains(['/', '{'])))
}

/// Send links back through Express, so the next page is as quick as this one.
fn rewrite_link(el: &mut Element, base: &Url) {
    // The page may not open windows.
    el.remove_attribute("target");
    let Some(href) = attribute(el, "href").filter(|h| !h.starts_with('#')) else {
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

/// `None` when the page cannot be read. With `has_player`, links play its videos.
pub(super) fn simplify(
    body: &[u8],
    content_type: &str,
    address: &Url,
    has_player: bool,
) -> Option<Page> {
    let source = decode(body, content_type);
    let source = replace_ignoring_case(&source, "<noscript", &format!("<{NOSCRIPT}"));
    let source = replace_ignoring_case(&source, "</noscript", &format!("</{NOSCRIPT}"));
    let base = RefCell::new(address.clone());
    // The last `<source>` seen, for an `<img>` that has no address of its own.
    let picture = RefCell::new(None);
    let parts = RefCell::new(Parts::default());
    let forms = RefCell::new(Forms::new(&source));
    let videos = RefCell::new(Videos::default());
    let open_form = OpenForm::default();
    // Whether the open script describes the page.
    let in_data = Cell::new(false);
    let mut html = Vec::with_capacity(source.len());
    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: vec![
                element!("script", |el| {
                    parts.borrow_mut().has_scripts = true;
                    forms.borrow_mut().add_script(el, &in_data);
                    Ok(())
                }),
                text!("script", |t| {
                    if in_data.get() {
                        forms.borrow_mut().add_data_text(t.as_str());
                    }
                    Ok(())
                }),
                element!("base[href]", |el| {
                    let href = attribute(el, "href").unwrap_or_default();
                    if let Some(url) = web_url(address, &href) {
                        base.replace(url);
                    }
                    Ok(())
                }),
                element!("picture", |_| {
                    picture.replace(None);
                    Ok(())
                }),
                element!("picture source", |el| {
                    let set = attribute(el, "srcset").or_else(|| attribute(el, "data-srcset"));
                    let src = set.as_deref().and_then(pick_srcset);
                    if let Some(url) = src.and_then(|src| web_url(&base.borrow(), src)) {
                        picture.replace(Some(url));
                    }
                    Ok(())
                }),
                // Images and styles for readers without scripts are just right. The text there
                // only asks to turn scripts on.
                element!(NOSCRIPT, |el| {
                    el.remove_and_keep_content();
                    Ok(())
                }),
                text!(NOSCRIPT, |t| {
                    if !matches!(t.text_type(), TextType::RawText) {
                        t.remove();
                    }
                    Ok(())
                }),
                element!("video", |el| {
                    if has_player {
                        videos.borrow_mut().replace(el, &base.borrow());
                    } else {
                        el.remove();
                    }
                    Ok(())
                }),
                element!("video source", |el| {
                    videos.borrow_mut().add_source(el, &base.borrow());
                    Ok(())
                }),
                // Only for browsers that cannot play videos.
                text!("video", |t| {
                    t.remove();
                    Ok(())
                }),
                element!("video *", |el| {
                    el.remove();
                    Ok(())
                }),
                element!(
                    "script, iframe, object, embed, audio, source, template, base, meta[http-equiv], meta[charset]",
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
                    let base = &base.borrow();
                    rewrite_style(el, base, &mut parts);
                    if el.tag_name() == "img" && is_tracker(el) {
                        el.remove();
                    } else if el.tag_name() == "img" {
                        empty_slot(el, base, picture.take(), &mut parts);
                    }
                    let useless: Vec<String> = el
                        .attributes()
                        .iter()
                        .filter(|a| is_useless(&a.name(), &a.value()))
                        .map(|a| a.name())
                        .collect();
                    for name in useless {
                        el.remove_attribute(&name);
                    }
                    Ok(())
                }),
                element!("a[href], area[href]", |el| {
                    rewrite_link(el, &base.borrow());
                    Ok(())
                }),
                element!("form", |el| {
                    forms.borrow_mut().rewrite_form(el, &base.borrow(), address, &open_form);
                    Ok(())
                }),
                element!("input, select, textarea, button", |el| {
                    forms.borrow_mut().rewrite_field(el, &open_form);
                    Ok(())
                }),
                element!("label", |el| {
                    forms.borrow_mut().add_label(el, &open_form);
                    Ok(())
                }),
                text!("label", |t| {
                    forms.borrow_mut().add_label_text(t.as_str());
                    Ok(())
                }),
                element!("link", |el| {
                    let rel = el.get_attribute("rel").unwrap_or_default();
                    let print = el.get_attribute("media").is_some_and(|m| m == "print");
                    if rel.eq_ignore_ascii_case("stylesheet") && !print {
                        let url = attribute(el, "href").and_then(|h| web_url(&base.borrow(), &h));
                        parts.borrow_mut().stylesheets.extend(url);
                    }
                    let kind = el.get_attribute("type").unwrap_or_default();
                    if kind.eq_ignore_ascii_case("application/opensearchdescription+xml") {
                        let url = attribute(el, "href").and_then(|h| web_url(&base.borrow(), &h));
                        forms.borrow_mut().add_description(url);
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
                element!("html, body", |el| {
                    // Pages that hide themselves until a script has run, or that a box covered.
                    // Only the window may scroll: a body that also scrolls swallows the first swipe.
                    let style = el.get_attribute("style").unwrap_or_default();
                    let overflow = if el.tag_name() == "html" {
                        "overflow:visible!important"
                    } else {
                        "overflow-y:auto!important"
                    };
                    let shown = "visibility:visible!important;opacity:1!important";
                    let _ = el.set_attribute("style", &format!("{style};{shown};{overflow}"));
                    Ok(())
                }),
                element!("body", |el| {
                    let marks = format!("{BAR_MARK}{}", forms.borrow().search_mark());
                    el.prepend(&marks, ContentType::Html);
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
    let mut forms = forms.into_inner();
    let described = videos.into_inner().described(forms.data(), address);
    let video = described.filter(|_| has_player);
    forms.read_data();
    Some(Page {
        html,
        parts,
        forms,
        address: address.clone(),
        video,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str) -> (String, Parts) {
        let base = Url::parse("https://news.example/a/b?c=1&d=2").unwrap();
        let page = simplify(html.as_bytes(), "text/html", &base, true).unwrap();
        (String::from_utf8(page.html).unwrap(), page.parts)
    }

    #[test]
    fn nothing_that_runs_or_loads_is_left() {
        let (html, parts) = page(
            r#"<head><base href="//base.example/dir/"><meta http-equiv=refresh content="0;url=//evil.example">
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
            "data-src",
            "png",
            "<!-- c",
            "<style",
        ] {
            assert!(!html.contains(gone), "{gone} in {html}");
        }
        assert!(
            html.contains(r#"<p id=top class="a b""#) || html.contains("Hi</p>"),
            "{html}"
        );
        assert_eq!(parts.stylesheets[0].as_str(), "https://base.example/s.css");
        assert_eq!(parts.images[0].url.as_str(), "https://base.example/2.png");
        assert_eq!(parts.inline_css, "p{a:b}");
        assert!(["top", "a", "b"].iter().all(|n| parts.names.contains(*n)));
    }

    #[test]
    fn links_stay_in_express() {
        let (html, _) = page(
            r##"<body><a href="/x?q=a b&amp;r=1" target=_blank>1</a><a href="#s">2</a><a href="javascript:x()">3</a></body>"##,
        );
        assert!(
            html.contains("/page?url=https%3A%2F%2Fnews.example%2Fx%3Fq%3Da%2520b%26"),
            "{html}"
        );
        assert!(html.contains(r##"href="#s""##));
        assert!(!html.contains("javascript:") && !html.contains("_blank"));
    }

    #[test]
    fn repeated_images_share_a_slot_and_extra_ones_stay_empty() {
        let many: String = (0..MAX_IMAGES + 5)
            .map(|i| format!("<img src={i}.png>"))
            .collect();
        let (html, parts) = page(&format!("<body><img src=0.png>{many}</body>"));
        assert_eq!(parts.images.len(), MAX_IMAGES);
        let first = parts.images[0].id();
        assert_eq!(html.matches(&first).count(), 2);
        assert_eq!(html.matches("skymux-i").count(), MAX_IMAGES + 1);
    }

    #[test]
    fn images_are_found_where_pages_keep_them() {
        for img in [
            "<img src=/a.jpg>",
            "<img src='/a.jpg?'>",
            "<img src=/blank.gif data-lazy-src=/a.jpg>",
            "<img src=data:image/gif;base64,R0 data-src=/a.jpg>",
            "<img data-srcset='/s.jpg 90w,/a.jpg 700w' src=/s.jpg>",
            "<img class=lazy data-source-standard=/a.jpg>",
            "<picture><source srcset='/a.jpg 1x, /b.jpg 2x'><img></picture>",
            "<noscript><img src=/a.jpg></noscript>",
            "<img width=1 height=1 src=/s.jpg srcset='/a.jpg 700w'>",
            "<div style=\"color:red;background-image:url('/a.jpg')\">x</div>",
            "<div style='background:red url(/a.jpg) no-repeat'>x</div>",
        ] {
            let (html, parts) = page(&format!("<body>{img}</body>"));
            assert_eq!(parts.images.len(), 1, "{img}");
            let url = parts.images[0].url.as_str().trim_end_matches('?');
            assert_eq!(url, "https://news.example/a.jpg", "{img}");
            assert!(
                html.contains("skymux-i") || html.contains("skymux-b"),
                "{html}"
            );
            assert!(!html.contains(".jpg"), "{html}");
        }
        let entity = page("<body><img src='/i?a=1&amp;b=2'></body>").1;
        assert_eq!(
            entity.images[0].url.as_str(),
            "https://news.example/i?a=1&b=2"
        );
        let small = "<img src=\"data:image/gif;base64,R0lG\">";
        assert!(page(&format!("<body>{small}</body>")).0.contains(small));
        let tracker = page("<body><noscript><img height=1 width=1 src=/t.gif></noscript></body>").1;
        assert!(tracker.images.is_empty());
    }

    #[test]
    fn text_that_waits_for_a_script_is_shown() {
        let (html, _) = page(
            "<body style='opacity:0'><noscript>Turn on JavaScript<link rel=stylesheet href=/n.css></noscript>\
             <p style='opacity:0;transform:translateY(20px);color:red'>Hi</p></body>",
        );
        assert!(html.contains("<p style=\"color:red\">Hi</p>"), "{html}");
        assert!(html.contains("opacity:1!important"), "{html}");
        assert!(
            !html.contains("JavaScript") && !html.contains("noscript"),
            "{html}"
        );
    }

    #[test]
    fn only_the_window_scrolls() {
        let (html, _) =
            page("<html style='overflow:hidden'><body style='overflow:hidden'><p>Hi</p>");
        let root = html.split_once("<body").expect("has a body");
        assert!(root.0.contains("overflow:visible!important"), "{html}");
        assert!(root.1.contains("overflow-y:auto!important"), "{html}");
        assert!(!root.0.contains("overflow-y"), "{html}");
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
            let page = simplify(html.as_bytes(), "text/html", &base, true).unwrap();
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
        let mut page = simplify(b"<head></head><body>x</body>", "", &base, true).unwrap();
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
            assert!(simplify(html.as_bytes(), "text/html", &base, true).is_none());
            assert!(started.elapsed() < CPU_BUDGET * 5);
        }
    }
}
