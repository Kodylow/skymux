//! Finds the videos of a page, and puts a link in the place of each. The link opens a small copy
//! that the relay makes while it plays (see [`super::player`]).

use super::sources::{attribute, web_url};
use lol_html::html_content::{ContentType, Element};
use serde_json::Value;
use url::Url;

const MAX_JSON_BYTES: usize = 256 * 1024;
/// Endings of files that hold a whole video.
const VIDEO_FILES: [&str; 5] = [".mp4", ".m4v", ".mov", ".webm", ".mkv"];
const STYLE: &str = "display:inline-block;margin:8px 0;padding:10px 16px;border-radius:8px;\
    background:#102742;color:#fff;font:600 16px/1.4 system-ui;text-decoration:none";

fn is_video_file(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    VIDEO_FILES.iter().any(|ending| path.ends_with(ending))
}

/// A link that plays the video. The client's own address for it leaves out the check for secrets,
/// because the relay found the address on the page.
pub(super) fn link(url: &Url) -> String {
    let url: String = url::form_urlencoded::byte_serialize(url.as_str().as_bytes()).collect();
    format!("<a style=\"{STYLE}\" href=\"/watch?url={url}\">▶ Play video</a>")
}

/// The videos of a page, while it is being read.
#[derive(Default)]
pub(super) struct Videos {
    /// The open `<video>` still needs a link, if one of its sources can be played.
    wants_source: bool,
    has_link: bool,
}

impl Videos {
    /// For each `<video>`.
    pub(super) fn replace(&mut self, el: &mut Element, base: &Url) {
        let has = |name| el.get_attribute(name).is_some();
        // Moving decoration, which says nothing.
        let is_decoration = has("autoplay") && (has("muted") || has("loop")) && !has("controls");
        self.wants_source = !is_decoration;
        self.add_source(el, base);
        // Its content is only for browsers that cannot play videos.
        el.remove_and_keep_content();
    }

    /// For each `<source>` in a `<video>`, and for the `<video>` itself.
    pub(super) fn add_source(&mut self, el: &mut Element, base: &Url) {
        let source = attribute(el, "src").or_else(|| attribute(el, "data-src"));
        let source = source.and_then(|src| web_url(base, &src));
        let Some(url) = source.filter(|url| self.wants_source && is_video_file(url)) else {
            return;
        };
        self.wants_source = false;
        self.has_link = true;
        el.before(&link(&url), ContentType::Html);
    }

    /// The video that the page's description in `data` names, unless a link is already there.
    pub(super) fn described(&self, data: &[String], base: &Url) -> Option<Url> {
        let mut data = data.iter().filter(|data| data.len() <= MAX_JSON_BYTES);
        let find = |data: &String| find_video(&serde_json::from_str(data).ok()?, base);
        data.find_map(find).filter(|_| !self.has_link)
    }
}

fn find_video(data: &Value, base: &Url) -> Option<Url> {
    match data {
        Value::Object(fields) => {
            let here = fields.get("contentUrl").and_then(Value::as_str);
            let here = here.and_then(|url| web_url(base, &url.replace("&amp;", "&")));
            here.filter(is_video_file)
                .or_else(|| fields.values().find_map(|value| find_video(value, base)))
        }
        Value::Array(items) => items.iter().find_map(|item| find_video(item, base)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::express::html::simplify;
    use url::Url;

    fn body(html: &str, has_player: bool) -> String {
        let base = Url::parse("https://news.example/a/").unwrap();
        let html = format!("<body>{html}</body>");
        let mut page = simplify(html.as_bytes(), "", &base, has_player).unwrap();
        page.finish_forms();
        let html = String::from_utf8(page.html).unwrap();
        html.split_once("-->").unwrap().1.to_string()
    }

    fn links(html: &str) -> Vec<String> {
        let page = body(html, true);
        assert!(
            !page.contains("<video") && !page.contains("<source"),
            "{page}"
        );
        assert!(!page.contains("cannot play"), "{page}");
        let links = page.split("href=\"/watch?url=").skip(1);
        links
            .map(|l| l.split('"').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn each_video_gets_one_link_and_decoration_none() {
        let first = "https%3A%2F%2Fnews.example%2Fa%2Fone.mp4";
        let html = "<video src=one.mp4 poster=p.jpg>You cannot play this<a href=/x>x</a></video>";
        assert_eq!(links(html), [first]);
        let html = "<video controls>cannot play<source src=live.m3u8><source src=one.mp4>\
                    <source src=two.webm></video><p>Text</p>";
        assert_eq!(links(html), [first]);
        assert!(links("<video autoplay muted loop src=one.mp4></video>").is_empty());
        assert!(links("<video src='javascript:x.mp4'></video>").is_empty());
        assert!(!body("<video src=one.mp4></video>", false).contains("watch"));
    }

    #[test]
    fn a_video_that_the_page_only_describes_gets_a_link() {
        let data = |file: &str| {
            format!(
                "<script type=application/ld+json>{{\"@graph\":[{{\"@type\":\"VideoObject\",\
                 \"contentUrl\":\"{file}\"}}]}}</script>"
            )
        };
        assert_eq!(links(&data("https://cdn.example/v.mp4")).len(), 1);
        assert!(links(&data("https://cdn.example/v.m3u8")).is_empty());
        let both = data("https://cdn.example/v.mp4") + "<video src=one.mp4></video>";
        assert_eq!(links(&both).len(), 1);
    }
}
