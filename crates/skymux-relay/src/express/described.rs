//! Searches that a page or its site describes, for pages whose own search box needs scripts.

use super::loader::Loader;
use super::sources::attribute;
use lol_html::{element, rewrite_str, RewriteStrSettings};
use serde_json::Value;
use std::cell::RefCell;
use std::time::Duration;
use url::Url;

/// Descriptions are about 1 KB, some with an icon inside.
const MAX_BYTES: usize = 128 * 1024;
const MAX_JSON_BYTES: usize = 256 * 1024;
/// The page's text waits for it, usually together with the stylesheets.
const WAIT: Duration = Duration::from_millis(1500);
/// Stands in for the words to search for while a template is read.
const WORDS: &str = "skymux-words";

/// Sites that say nowhere how to search them: host, address and field. Only sites whose answers were
/// seen to show results in Express.
const KNOWN_SITES: [(&str, &str, &str); 4] = [
    ("bbc.co.uk", "https://www.bbc.co.uk/search", "q"),
    ("bbc.com", "https://www.bbc.com/search", "q"),
    (
        "lonelyplanet.com",
        "https://www.lonelyplanet.com/search",
        "q",
    ),
    ("nytimes.com", "https://www.nytimes.com/search", "query"),
];

#[derive(Debug, PartialEq)]
pub(super) struct Described {
    pub(super) action: Url,
    /// Name of the field for the words.
    pub(super) field: String,
    /// The other fields.
    pub(super) hidden: Vec<(String, String)>,
}

/// The search at an address such as `https://a.example/s?in=all&q=skymux-words`.
fn read_template(template: &str) -> Option<Described> {
    let mut action = Url::parse(template).ok()?;
    let fields: Vec<_> = action.query_pairs().into_owned().collect();
    let (words, mut hidden): (Vec<_>, Vec<_>) = fields.into_iter().partition(|f| f.1 == WORDS);
    let (field, _) = words.into_iter().next()?;
    // Things that a program may fill in, such as `{startPage?}`.
    hidden.retain(|(_, value)| !value.contains('{'));
    action.set_query(None);
    let is_web = matches!(action.scheme(), "http" | "https");
    is_web.then_some(Described {
        action,
        field,
        hidden,
    })
}

/// The search in a page's JSON-LD, such as `{"@type": "SearchAction", "target":
/// "https://a.example/search?q={search_term_string}"}`. Read as JSON, because sites also quote their
/// visitors there.
pub(super) fn in_json(data: &str) -> Option<Described> {
    // Read, it takes many times the memory.
    let data = Some(data).filter(|data| data.len() <= MAX_JSON_BYTES)?;
    find_action(&serde_json::from_str(data).ok()?)
}

fn find_action(data: &Value) -> Option<Described> {
    let is_search = |kind: &Value| kind == "SearchAction";
    match data {
        Value::Object(fields) => {
            let kind = &data["@type"];
            let is_search =
                is_search(kind) || kind.as_array().is_some_and(|k| k.iter().any(is_search));
            let target = fields.get("target").filter(|_| is_search);
            let here = target.and_then(read_target);
            here.or_else(|| fields.values().find_map(find_action))
        }
        Value::Array(items) => items.iter().find_map(find_action),
        _ => None,
    }
}

/// An address, an object that holds one, or a list of either.
fn read_target(target: &Value) -> Option<Described> {
    match target {
        Value::String(template) => {
            let (before, after) = template.split_once("={search_term")?;
            let (_, after) = after.split_once('}')?;
            read_template(&format!("{before}={WORDS}{after}").replace("&amp;", "&"))
        }
        Value::Object(_) => read_target(target.get("urlTemplate")?),
        Value::Array(targets) => targets.iter().find_map(read_target),
        _ => None,
    }
}

/// Load the OpenSearch description that a page links to for browsers.
pub(super) async fn load(loader: Loader, url: Url) -> Option<Described> {
    let load = loader.load_part(url, MAX_BYTES);
    let resp = tokio::time::timeout(WAIT, load).await.ok()??;
    let body = resp.body.get(..MAX_BYTES).unwrap_or(&resp.body);
    in_description(&String::from_utf8_lossy(body))
}

/// The search in an OpenSearch description, such as
/// `<Url type="text/html" template="https://a.example/search?q={searchTerms}"/>`.
fn in_description(xml: &str) -> Option<Described> {
    // Fields stand in the address, or each in a `Param` of its own.
    let templates: RefCell<Vec<String>> = RefCell::default();
    let is_for_reader = RefCell::new(false);
    let settings = RewriteStrSettings {
        element_content_handlers: vec![
            element!("url", |el| {
                let read = |name: &str| attribute(el, name).unwrap_or_default();
                let method = read("method").to_ascii_lowercase();
                let is_page = read("type").eq_ignore_ascii_case("text/html");
                let is_wanted = is_page && matches!(&*method, "" | "get");
                is_for_reader.replace(is_wanted);
                if is_wanted {
                    templates.borrow_mut().push(read("template"));
                }
                Ok(())
            }),
            element!("param", |el| {
                let field = attribute(el, "name").zip(attribute(el, "value"));
                let mut templates = templates.borrow_mut();
                let template = templates.last_mut().filter(|_| *is_for_reader.borrow());
                if let Some((template, (name, value))) = template.zip(field) {
                    let start = if template.contains('?') { '&' } else { '?' };
                    template.push_str(&format!("{start}{name}={value}"));
                }
                Ok(())
            }),
        ],
        ..RewriteStrSettings::default()
    };
    rewrite_str(xml, settings).ok()?;
    let templates = templates.into_inner();
    let mut found = templates.iter().filter_map(|template| {
        read_template(
            &template
                .replace("{searchTerms}", WORDS)
                .replace("{searchTerms?}", WORDS),
        )
    });
    found.next()
}

pub(super) fn of_known_site(address: &Url) -> Option<Described> {
    let host = format!(".{}", address.host_str()?);
    let known = KNOWN_SITES
        .iter()
        .find(|(site, ..)| host.ends_with(&format!(".{site}")))?;
    read_template(&format!("{}?{}={WORDS}", known.1, known.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(found: Option<Described>) -> Option<String> {
        found.map(|d| {
            let hidden = d
                .hidden
                .iter()
                .map(|(name, value)| format!(" {name}={value}"));
            format!("{} {}{}", d.action, d.field, hidden.collect::<String>())
        })
    }

    fn read(xml: &str) -> Option<String> {
        show(in_description(xml))
    }

    #[test]
    fn descriptions_for_browsers_are_read() {
        let github = r#"<?xml version="1.0"?><OpenSearchDescription><ShortName>GitHub</ShortName>
            <Url type="application/x-suggestions+json" template="https://a.example/hints?q={searchTerms}"/>
            <Url type="text/html" method="get" template="https://a.example/search?q={searchTerms}&amp;ref=opensearch&amp;p={startPage?}"/>
            </OpenSearchDescription>"#;
        let found = read(github).unwrap();
        assert_eq!(found, "https://a.example/search q ref=opensearch");
        let map = r#"<Url type="text/html" method="get" template="https://a.example/search">
            <Param name="query" value="{searchTerms}"/></Url>
            <Url type="text/x"><Param name="other" value="x"/></Url>"#;
        assert_eq!(read(map).unwrap(), "https://a.example/search query");
    }

    #[test]
    fn descriptions_without_a_usable_search_are_not() {
        for xml in [
            "",
            "<html><body>Not found",
            r#"<Url type="text/html" method="post" template="https://a.example/s?q={searchTerms}"/>"#,
            r#"<Url type="text/html" template="https://a.example/s/{searchTerms}"/>"#,
            r#"<Url type="text/html" template="javascript:x?q={searchTerms}"/>"#,
            r#"<Param name="q" value="{searchTerms}"/>"#,
        ] {
            assert_eq!(read(xml), None, "{xml}");
        }
    }

    #[test]
    fn descriptions_for_search_engines_are_read() {
        let found = "https://a.example/find words in=all";
        let address = r"https:\/\/a.example\/find?in=all&words={search_term_string}";
        for target in [
            format!("\"{address}\""),
            format!("{{\"@type\":\"EntryPoint\",\"urlTemplate\":\"{address}\"}}"),
            format!("[\"app:x\",\"{address}\"]"),
        ] {
            let data = format!(
                r#"{{"@graph":[{{"name":"A"}},{{"potentialAction":[{{"@type":"SearchAction","target":{target}}}]}}]}}"#
            );
            assert_eq!(show(in_json(&data)).as_deref(), Some(found), "{data}");
        }
    }

    #[test]
    fn a_visitors_words_describe_nothing() {
        let address = "https://evil.a.example/?q={search_term_string}";
        for data in [
            format!("{{\"@type\":\"Comment\",\"text\":\"{address}\",\"target\":\"{address}\"}}"),
            format!(r#"{{"text":"\"@type\":\"SearchAction\",\"target\":\"{address}\""}}"#),
            format!("\"{address}\""),
            format!("{{\"@type\":\"SearchAction\",\"target\":\"{address}\""),
        ] {
            assert_eq!(in_json(&data), None, "{data}");
        }
    }

    #[test]
    fn known_sites_are_whole_hosts() {
        let known = |url: &str| show(of_known_site(&Url::parse(url).unwrap()));
        let bbc = Some("https://www.bbc.com/search q".to_string());
        assert_eq!(known("https://www.bbc.com/news"), bbc);
        assert_eq!(known("https://bbc.com/"), bbc);
        assert_eq!(known("https://notbbc.com/"), None);
        assert_eq!(known("https://bbc.com.evil.example/"), None);
        for (site, ..) in KNOWN_SITES {
            assert!(known(&format!("https://{site}/")).is_some(), "{site}");
        }
    }
}
