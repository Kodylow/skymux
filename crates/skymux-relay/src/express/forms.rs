//! Lets a page's search boxes work in Express, and keeps every other form from sending anything.
//!
//! The relay reads what is typed into a form that Express sends, because it loads the answer. So
//! only a form that looks like a public search works: it is sent as an address, and asks for
//! nothing about the person. This goes by names and types, so it can take a harmless form for a
//! private one. The client also withholds typed text that looks private.

use super::described::{self, Described};
use super::sources::{attribute, web_url};
use lol_html::html_content::{ContentType, Element};
use skymux_proto::express::piece_id;
use std::cell::Cell;
use std::rc::Rc;
use url::Url;

/// Forms after this many do nothing.
const MAX_FORMS: usize = 20;
/// Hidden fields that the search box under the bar passes on.
const MAX_HIDDEN: usize = 20;
/// Forms that say where they work. Pages repeat their sign-up form.
const MAX_NOTES: usize = 3;

/// Usual names of the field that holds the words to search for.
const SEARCH_FIELDS: [&str; 10] = [
    "q", "s", "k", "p", "wd", "text", "term", "terms", "kw", "words",
];
const SEARCH_WORDS: [&str; 4] = ["search", "query", "keyword", "find"];
/// Anywhere in a field's name, label or hint, these mean it asks for something about the person.
const PERSONAL_WORDS: [&str; 21] = [
    "passw",
    "passcode",
    "passport",
    "e-mail",
    "email",
    "cvv",
    "cvc",
    "iban",
    "ssn",
    "social security",
    "birth",
    "login",
    "username",
    "user name",
    "first name",
    "firstname",
    "last name",
    "lastname",
    "surname",
    "confirmation",
    "booking",
];
/// So do these, except in a search, where they can be what a shop sells.
const PERSONAL_OR_GOODS: [&str; 4] = ["phone", "mobile", "card", "member"];
/// Attributes that would send a form elsewhere or in another way than its own say.
const REDIRECTING: [&str; 6] = [
    "form",
    "formaction",
    "formmethod",
    "formtarget",
    "formenctype",
    "autofocus",
];

/// A form, or a search that something else describes.
struct Form {
    /// Where it sends a search. `None` when it is sent in another way or nowhere.
    action: Option<Url>,
    is_search: bool,
    is_personal: bool,
    /// Name of the first field to type in.
    field: Option<String>,
    /// That field's `id`, which a label can name.
    field_id: String,
    hidden: Vec<(String, String)>,
}

struct Label {
    /// The `id` of the field that it is for, if it says so.
    target: String,
    /// The form it stands in.
    form: Option<usize>,
    text: String,
}

impl From<Described> for Form {
    fn from(search: Described) -> Self {
        Self {
            action: Some(search.action),
            is_search: true,
            is_personal: false,
            field: Some(search.field),
            field_id: String::new(),
            hidden: search.hidden,
        }
    }
}

impl Form {
    fn works(&self) -> Option<(&Url, &str)> {
        let (action, field) = (self.action.as_ref()?, self.field.as_deref()?);
        (self.is_search && !self.is_personal).then_some((action, field))
    }
}

/// The place of the form that a field now belongs to.
pub(super) type OpenForm = Rc<Cell<Option<usize>>>;

/// The forms of one page, in order.
pub(super) struct Forms {
    found: Vec<Form>,
    labels: Vec<Label>,
    /// The page's descriptions of itself for search engines, as JSON.
    data: Vec<String>,
    /// Searches that the page describes for search engines or browsers, for pages without a usable
    /// form.
    described: Vec<Form>,
    /// Address of the description for browsers.
    description: Option<Url>,
    /// Marks places to fill in once a form has been seen whole. No page can hold its own mark.
    mark: String,
    /// Whether the page has a place for a password.
    pub(super) has_password: bool,
}

pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('"', "&quot;")
}

fn hidden_field(name: &str, value: &str) -> String {
    let (name, value) = (escape(name), escape(value));
    format!("<input type=\"hidden\" name=\"{name}\" value=\"{value}\">")
}

fn has_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.contains(word))
}

/// Whether a field of this name usually holds the words to search for.
pub(super) fn is_search_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SEARCH_FIELDS.contains(&&*name) || has_any(&name, &SEARCH_WORDS)
}

/// Not `/research`, so only where a word starts.
fn is_search_path(path: &str) -> bool {
    let mut words = path.split(|c: char| !c.is_ascii_alphanumeric());
    words.any(|word| SEARCH_WORDS.iter().any(|start| word.starts_with(start)))
}

/// Whether both are the same site, or one is a part of the other.
fn is_same_site(a: &Url, b: &Url) -> bool {
    let host = |url: &Url| {
        let host = url.host_str().unwrap_or_default();
        format!(".{}", host.strip_prefix("www.").unwrap_or(host))
    };
    let (a, b) = (host(a), host(b));
    a.ends_with(&b) || b.ends_with(&a)
}

impl Forms {
    pub(super) fn new(source: &str) -> Self {
        Self {
            found: Vec::new(),
            labels: Vec::new(),
            data: Vec::new(),
            described: Vec::new(),
            description: None,
            mark: format!("skymux-{:x}", piece_id(&[0; 16], source.as_bytes())),
            has_password: false,
        }
    }

    /// Use what an earlier copy of the page describes. Running its scripts loses that.
    pub(super) fn take_described(&mut self, earlier: &mut Self) {
        self.described.append(&mut earlier.described);
        self.description = self.description.take().or(earlier.description.take());
    }

    /// For each `script`. Most hold a program and are skipped.
    pub(super) fn add_script(&mut self, el: &Element, reading: &Cell<bool>) {
        let kind = attribute(el, "type").unwrap_or_default();
        reading.set(kind.trim().eq_ignore_ascii_case("application/ld+json"));
        if reading.get() {
            self.data.push(String::new());
        }
    }

    pub(super) fn add_data_text(&mut self, text: &str) {
        if let Some(data) = self.data.last_mut() {
            data.push_str(text);
        }
    }

    /// What the page says about itself, until [`read_data`](Self::read_data) takes it.
    pub(super) fn data(&self) -> &[String] {
        &self.data
    }

    /// Call this once the page has been read.
    pub(super) fn read_data(&mut self) {
        let data = std::mem::take(&mut self.data);
        self.add_described(data.iter().find_map(|data| described::in_json(data)));
    }

    pub(super) fn add_description(&mut self, url: Option<Url>) {
        self.description = self.description.take().or(url);
    }

    pub(super) fn add_described(&mut self, search: Option<Described>) {
        self.described.extend(search.map(Form::from));
    }

    /// The first search that works. `address` is the page's own.
    fn search(&self, address: &Url) -> Option<(&Form, &Url, &str)> {
        // Anyone who can write on the page can write such a description.
        let described = self.described.iter().filter(|form| {
            let action = form.action.as_ref();
            action.is_some_and(|action| is_same_site(action, address))
        });
        let mut forms = self.found.iter().chain(described);
        forms.find_map(|form| form.works().map(|(action, field)| (form, action, field)))
    }

    /// The description to load, for a page without any other search.
    pub(super) fn missing_description(&mut self, address: &Url) -> Option<Url> {
        self.read_labels();
        let url = self.description.take()?;
        (self.search(address).is_none() && is_same_site(&url, address)).then_some(url)
    }

    /// Where a search box of the relay's own goes, if the page has a search.
    pub(super) fn search_mark(&self) -> String {
        format!("<!--{}-->", self.mark)
    }

    fn form_mark(&self, place: usize) -> String {
        format!("<!--{}-{place}-->", self.mark)
    }

    fn action_mark(&self, place: usize) -> String {
        format!("action=\"{}-{place}\"", self.mark)
    }

    pub(super) fn rewrite_form(
        &mut self,
        el: &mut Element,
        base: &Url,
        address: &Url,
        open: &OpenForm,
    ) {
        let read = |name: &str| attribute(el, name).unwrap_or_default().to_ascii_lowercase();
        let is_get = matches!(read("method").trim(), "" | "get");
        let mut is_search = read("role") == "search";
        let action = attribute(el, "action").filter(|action| !action.trim().is_empty());
        let action = match action {
            Some(action) => {
                let action = web_url(base, &action);
                let path = action.as_ref().map(|url| url.path().to_ascii_lowercase());
                is_search |= path.is_some_and(|path| is_search_path(&path));
                action
            }
            // Goes to the page's own address, which only a search page surely answers. That page
            // can have other forms, so this one has to say itself that it is a search.
            None => {
                let path = address.path().to_ascii_lowercase();
                is_search_path(&path).then(|| address.clone())
            }
        };
        for name in ["method", "action", "enctype", "target", "accept-charset"] {
            el.remove_attribute(name);
        }
        let place = self.found.len();
        if place == MAX_FORMS {
            open.set(None);
            return;
        }
        self.found.push(Form {
            is_search,
            action: action.filter(|_| is_get),
            is_personal: false,
            field: None,
            field_id: String::new(),
            hidden: Vec::new(),
        });
        // Both fail only for names that are not valid.
        let _ = el.set_attribute("action", &format!("{}-{place}", self.mark));
        el.prepend(&self.form_mark(place), ContentType::Html);
        open.set(Some(place));
        let open = open.clone();
        let _ = el.on_end_tag(Box::new(move |_| {
            open.set(None);
            Ok(())
        }));
    }

    /// For anything that a form sends: `input`, `select`, `textarea` and `button`.
    pub(super) fn rewrite_field(&mut self, el: &mut Element, open: &OpenForm) {
        for name in REDIRECTING {
            el.remove_attribute(name);
        }
        let read = |name: &str| attribute(el, name).unwrap_or_default();
        let tag = el.tag_name();
        let kind = match tag.as_str() {
            "input" => read("type").trim().to_ascii_lowercase(),
            _ => tag,
        };
        let name = read("name");
        let is_button = matches!(
            &*kind,
            "button" | "submit" | "reset" | "image" | "checkbox" | "radio" | "select"
        );
        let form = open.get().and_then(|place| self.found.get_mut(place));
        if kind == "hidden" {
            if let Some(form) = form.filter(|f| !name.is_empty() && f.hidden.len() < MAX_HIDDEN) {
                form.hidden.push((name, read("value")));
            }
            return;
        }
        if is_button {
            // A choice counts too, such as one in a form that the browser takes for part of this.
            if !form.is_some_and(|form| form.is_search) {
                el.remove_attribute("name");
            }
            return;
        }
        let lower = name.to_ascii_lowercase();
        let is_search = kind == "search" || is_search_name(&lower);
        let about = [lower, read("id"), read("autocomplete")];
        let hints = [read("placeholder"), read("aria-label")];
        let about = [about.concat(), hints.concat()].map(|text| text.to_ascii_lowercase());
        let is_main = form
            .as_ref()
            .is_some_and(|f| f.is_search && f.field.is_none());
        let goods = if is_search || is_main {
            &about[..1]
        } else {
            &about[..]
        };
        let is_personal = matches!(&*kind, "password" | "email" | "tel" | "file")
            || about.iter().any(|text| has_any(text, &PERSONAL_WORDS))
            || goods.iter().any(|text| has_any(text, &PERSONAL_OR_GOODS));
        self.has_password |= kind == "password";
        if is_personal {
            if let Some(form) = form {
                form.is_personal = true;
            }
            // Whatever form the browser takes it to belong to, it is not sent.
            el.remove_attribute("name");
            let _ = el.set_attribute("disabled", "");
            return;
        }
        let Some(form) = form.filter(|_| !name.is_empty()) else {
            // The browser may still take it to belong to an earlier form.
            el.remove_attribute("name");
            return;
        };
        if form.field.is_some() || !(is_main || is_search) {
            // A search asks for one thing. More, such as a booking code and a name, may be private.
            form.is_personal |= form.field.is_some();
            el.remove_attribute("name");
        }
        // A large box is for a message, except where it is for a search.
        form.is_personal |= kind == "textarea" && !is_search;
        form.is_search |= is_search;
        if form.field.is_none() {
            form.field = Some(name);
            form.field_id = attribute(el, "id").unwrap_or_default();
        }
    }

    pub(super) fn add_label(&mut self, el: &Element, open: &OpenForm) {
        self.labels.push(Label {
            target: attribute(el, "for").unwrap_or_default(),
            form: open.get(),
            text: String::new(),
        });
    }

    pub(super) fn add_label_text(&mut self, text: &str) {
        if let Some(label) = self.labels.last_mut() {
            label.text.push_str(&text.to_ascii_lowercase());
        }
    }

    fn read_labels(&mut self) {
        for label in &self.labels {
            if !has_any(&label.text, &PERSONAL_WORDS) {
                continue;
            }
            for (place, form) in self.found.iter_mut().enumerate() {
                let is_named = !label.target.is_empty() && label.target == form.field_id;
                form.is_personal |= is_named || label.form == Some(place);
            }
        }
    }

    /// Fill in the marks, now that every form is known. `address` is the page's own.
    pub(super) fn finish(&mut self, html: &[u8], address: &Url) -> Vec<u8> {
        self.read_labels();
        let mut html = String::from_utf8_lossy(html).into_owned();
        if self.search(address).is_none() {
            self.add_described(described::of_known_site(address));
        }
        let search = self.search(address);
        let search = search.map(|(form, action, field)| search_box(form, action, field));
        html = html.replacen(&self.search_mark(), &search.unwrap_or_default(), 1);
        let mut notes = 0;
        for (place, form) in self.found.iter().enumerate() {
            let (action, start) = match form.works() {
                Some((action, _)) => ("action=\"/find\"", hidden_field("url", action.as_str())),
                None if form.field.is_some() || form.is_personal => {
                    notes += 1;
                    let note = if notes <= MAX_NOTES {
                        note(address)
                    } else {
                        String::new()
                    };
                    ("", note)
                }
                None => ("", String::new()),
            };
            html = html.replacen(&self.action_mark(place), action, 1);
            html = html.replacen(&self.form_mark(place), &start, 1);
        }
        html.into_bytes()
    }
}

/// Under a form that does not work here.
fn note(address: &Url) -> String {
    let address = escape(address.as_str());
    format!(
        "<p style=\"margin:4px 0;font:15px/1.4 system-ui\"><a href=\"{address}\" \
         style=\"color:#102742;text-decoration:underline\">Open the full page to use this form</a></p>"
    )
}

/// The page's search as one line under the client's bar. Pages often hide theirs behind a button
/// that needs a script.
fn search_box(form: &Form, action: &Url, field: &str) -> String {
    let host = action.host_str().unwrap_or_default();
    let host = escape(host.strip_prefix("www.").unwrap_or(host));
    let hidden = form
        .hidden
        .iter()
        .map(|(name, value)| hidden_field(name, value));
    let hidden: String = hidden.collect();
    // `all:revert` undoes what the page's own styles do to its fields.
    format!(
        "<form action=\"/find\" style=\"all:revert;display:flex;gap:8px;margin:0;padding:0 16px 12px;\
         background:#f0e8d6\">{}{hidden}<input type=\"search\" name=\"{}\" required \
         placeholder=\"Search {host}\" aria-label=\"Search {host}\" style=\"all:revert;flex:1;min-width:0;\
         box-sizing:border-box;padding:8px 12px;font:16px/1.4 system-ui;color:#102742;background:#fff;\
         border:1px solid #102742;border-radius:8px\"><button style=\"all:revert;padding:8px 16px;\
         font:600 16px/1.4 system-ui;color:#fff;background:#102742;border:0;border-radius:8px\">\
         Search</button></form>",
        hidden_field("url", action.as_str()),
        escape(field),
    )
}

#[cfg(test)]
mod tests {
    use super::super::html::simplify;
    use url::Url;

    /// The page's body once its forms are done.
    fn body(html: &str) -> String {
        let base = Url::parse("https://shop.example/a?b=1&c=2").unwrap();
        let mut page = simplify(format!("<body>{html}").as_bytes(), "", &base, true).unwrap();
        page.finish_forms();
        let html = String::from_utf8(page.html).unwrap();
        assert_eq!(
            html.matches("<!--").count(),
            1,
            "only the bar's mark: {html}"
        );
        html
    }

    #[test]
    fn searches_are_sent_through_the_client() {
        for form in [
            "<form action=/s><input name=q></form>",
            "<form action='/s?old=1' method=GET><input type=search name=x formaction=//evil.example></form>",
            "<form action=/search target=_blank><input type=text name=x><select name=in></select></form>",
            "<form action=/s role=search><input name=x placeholder='Phones'></form>",
            "<form action=/s><textarea name=q placeholder='Phones'></textarea></form>",
        ] {
            let html = body(&format!("{form}<form id=after></form>"));
            assert_eq!(html.matches("action=\"/find\"").count(), 2, "{html}");
            let address = "name=\"url\" value=\"https://shop.example/s";
            assert_eq!(html.matches(address).count(), 2, "{html}");
            assert!(html.contains("placeholder=\"Search shop.example\""), "{html}");
            for gone in ["evil", "_blank", "Open the full page"] {
                assert!(!html.contains(gone), "{html}");
            }
        }
    }

    #[test]
    fn the_search_under_the_bar_keeps_hidden_fields() {
        let html = body(
            "<form action=/s><input type=hidden name=lang value='a&quot;b&amp;c'><input name=q></form>",
        );
        let field = "<input type=\"hidden\" name=\"lang\" value=\"a&quot;b&amp;c\">";
        assert!(html.contains(field), "{html}");
    }

    #[test]
    fn a_search_that_the_page_only_describes_works() {
        let html = body(
            r#"<script>let a = 1;</script><script type="application/ld+json">{"potentialAction":
            {"@type":"SearchAction","target":
            {"urlTemplate":"https:\/\/shop.example\/find?in=all&words={search_term_string}"},
            "query-input":"required name=search_term_string"}}</script><script>let b = 2;</script>"#,
        );
        for field in [
            "name=\"url\" value=\"https://shop.example/find\"",
            "name=\"in\" value=\"all\"",
            "type=\"search\" name=\"words\"",
        ] {
            assert!(html.contains(field), "{field} in {html}");
        }
        for other in [
            "/search/{search_term_string}",
            "app:x?q={search_term_string}",
        ] {
            let data = format!("{{\"@type\":\"SearchAction\",\"target\":\"{other}\"}}");
            let html = format!("<script type=application/ld+json>{data}</script>");
            assert!(!body(&html).contains("/find"));
        }
    }

    #[test]
    fn other_forms_send_nothing() {
        for form in [
            "<form action=/search method=post><input name=q></form>",
            "<form action=/search><input name=q><input type=password name=pw></form>",
            "<form action=/search><input name=q><input name=x placeholder='Your phone'></form>",
            "<form action=/subscribe><input type=email name=q></form>",
            "<form action=/find-booking><input name=code placeholder='Confirmation number'></form>",
            "<form action=/contact role=search><input name=x><textarea name=message></textarea></form>",
            "<form action=/feedback><input name=x></form>",
            "<form><input name=q></form>",
            "<form action=/s><label>Your <b>email</b> address <input name=q></label></form>",
            "<label for=x>Password</label><form action=/s><input name=q id=x></form>",
            "<form action=javascript:x()><input name=q></form>",
        ] {
            let html = body(form);
            assert!(!html.contains("/find\"") && !html.contains("action="), "{html}");
            assert!(html.contains("Open the full page to use this form"), "{html}");
            assert!(html.contains("href=\"https://shop.example/a?b=1&amp;c=2\""), "{html}");
        }
    }

    #[test]
    fn private_fields_never_have_a_name() {
        let html = body(
            "<form action=/s><input name=q></form><div><input type=password name=pw form=f>\
             <input name=card-number></div>",
        );
        assert!(
            !html.contains("name=pw") && !html.contains("card-number"),
            "{html}"
        );
        assert_eq!(html.matches("disabled").count(), 2, "{html}");
    }

    #[test]
    fn sign_in_pages_are_noticed() {
        let base = Url::parse("https://a.example/").unwrap();
        let is_sign_in = |html: &str| {
            simplify(html.as_bytes(), "", &base, true)
                .unwrap()
                .is_sign_in()
        };
        let form = "<form><input name=user><input type=password></form>";
        assert!(is_sign_in(&format!("<body>{form}")));
        let story = "word ".repeat(200);
        assert!(!is_sign_in(&format!("<body>{story}{form}")));
        assert!(!is_sign_in("<body>Hello"));
    }

    #[test]
    fn a_search_asks_for_one_thing() {
        for form in [
            "<form action=/find-trip><input name=pnr><input name=name></form>",
            "<form action=/research/join><input name=diagnosis></form>",
        ] {
            assert!(!body(form).contains("/find\""), "{form}");
        }
    }

    /// Browsers ignore a form inside another, and a form outlives an element that it began in.
    #[test]
    fn a_search_gets_no_fields_of_other_forms() {
        for rest in [
            "<form method=post action=/contact><input name=who><textarea name=message></textarea></form>",
            "</div><textarea name=message></textarea>",
            "</div><select name=who></select>",
            "<form action=/join><select name=who></select><input type=radio name=message>",
        ] {
            let html = body(&format!("<div><form action=/s><input name=q>{rest}"));
            assert!(html.contains("action=\"/find\""), "{html}");
            assert!(!html.contains("name=who") && !html.contains("name=message"), "{html}");
        }
    }

    #[test]
    fn a_visitors_text_adds_no_search_of_another_site() {
        let comment = "<p>\"https://evil.shop.example/?q={search_term_string}\"</p>";
        assert!(!body(comment).contains("/find"), "{}", body(comment));
        let data = "{\"@type\":\"SearchAction\",\"target\":\"https://b.example/?q={search_term}\"}";
        let foreign = format!("<script type=application/ld+json>{data}</script>");
        assert!(!body(&foreign).contains("/find"), "{}", body(&foreign));
    }

    #[test]
    fn a_search_page_may_leave_out_where_its_form_goes() {
        let body = |address: &str| {
            let base = Url::parse(address).unwrap();
            let form = b"<body><form role=search><input name=q></form>";
            let mut page = simplify(form, "", &base, true).unwrap();
            page.finish_forms();
            String::from_utf8(page.html).unwrap()
        };
        assert!(body("https://a.example/search?x=1").contains("action=\"/find\""));
        assert!(!body("https://a.example/research").contains("action=\"/find\""));
        for form in [
            "<form><input name=message placeholder='Tell us what went wrong'></form>",
            "<form method=get action=''><input name=reference placeholder='Your reference number'></form>",
        ] {
            let base = Url::parse("https://a.example/search?q=x").unwrap();
            let mut page = simplify(format!("<body>{form}").as_bytes(), "", &base, true).unwrap();
            page.finish_forms();
            let html = String::from_utf8(page.html).unwrap();
            assert!(!html.contains("/find\"") && !html.contains("name=message"), "{html}");
        }
    }

    #[test]
    fn a_description_is_loaded_only_when_needed() {
        let link = "<link rel=search type=application/opensearchdescription+xml href=";
        let wanted = |html: &str| {
            let base = Url::parse("https://a.example/x").unwrap();
            let mut page = simplify(html.as_bytes(), "", &base, true).unwrap();
            page.missing_description().map(String::from)
        };
        let description = Some("https://a.example/os.xml".to_string());
        assert_eq!(wanted(&format!("{link}/os.xml><body>Hi")), description);
        let post = "<form method=post action=/s><input name=q></form>";
        assert_eq!(wanted(&format!("{link}/os.xml><body>{post}")), description);
        let search = "<form action=/s><input name=q></form>";
        assert_eq!(wanted(&format!("{link}/os.xml><body>{search}")), None);
        assert_eq!(
            wanted(&format!("{link}//evil.example/os.xml><body>Hi")),
            None
        );
        assert_eq!(wanted("<link rel=search href=/search.html><body>Hi"), None);
    }
}
