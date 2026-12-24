//! The local page: an address box, and what this device keeps.

use super::pack_page::megabytes;
use super::page::{describe_age, escape, local_link, post_button};
use super::send::ReceivedPages;
use crate::saved::SavedPage;

/// How the proxy's own pages look.
pub(super) const STYLE: &str = include_str!("../express.css");

/// What a form of ours, or the query of an address, holds under this name.
pub(super) fn find_field(form: &[u8], field: &str) -> Option<String> {
    url::form_urlencoded::parse(form)
        .find(|(name, _)| name == field)
        .map(|(_, value)| value.trim().to_string())
}

pub(super) fn open_button(href: &str, label: &str) -> String {
    let href = escape(href);
    format!("<p><a class=\"button\" href=\"{href}\">{label}</a></p>")
}

/// Goes straight to the search engine, because what someone looks for is not the relay's business.
pub(super) fn search_button(typed: &str) -> String {
    let query: String = url::form_urlencoded::byte_serialize(typed.as_bytes()).collect();
    open_button(
        &format!("https://duckduckgo.com/?q={query}"),
        "Search the web",
    )
}

/// One of the proxy's own pages: an address box, with a message that also explains failures.
#[derive(Default)]
pub(super) struct FormPage<'a> {
    pub(super) status: &'a str,
    pub(super) title: &'a str,
    pub(super) message: &'a str,
    pub(super) typed: &'a str,
    /// HTML that goes under the message.
    pub(super) action: String,
    /// HTML that goes under the address box.
    pub(super) list: String,
    pub(super) can_save: bool,
    /// The operator of the server cannot read pages.
    pub(super) is_sealed: bool,
}

impl FormPage<'_> {
    pub(super) fn render(&self) -> String {
        let reader = if self.is_sealed {
            "A sealed SkyMux server loads the page and sends a small copy of it, so whoever runs the server can't read that page. SkyMux checks that first, and loads nothing if the check fails."
        } else {
            "The SkyMux server loads the page and sends a small copy of it, so the server can read that page."
        };
        let save = if self.can_save {
            "<button class=\"second\" formaction=\"/save\" formmethod=\"post\">Save for the flight</button>\
             <p class=\"hint\">Saving can take up to a minute.</p>"
        } else {
            ""
        };
        // The address goes in last, so nothing in it is taken for a placeholder. Neither is
        // anything in the list, which holds titles.
        let html = include_str!("../express.html")
            .replace("{style}", STYLE)
            .replace("{title}", self.title)
            .replace("{message}", &escape(self.message))
            .replace("{action}", &self.action)
            .replace("{save}", save)
            .replace("{reader}", reader);
        let (start, end) = html.split_once("{list}").unwrap_or((&html, ""));
        let start = start.replace("{url}", &escape(self.typed));
        let body = format!("{start}{}{end}", self.list);
        own_page(self.status, "", &body)
    }
}

/// `body` as a response with the rules that hold for all of the proxy's own pages. `more` holds
/// whole header lines.
pub(super) fn own_page(status: &str, more: &str, body: &str) -> String {
    // The browser names this page as the origin of its forms only under this referrer policy.
    format!(
        "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
         base-uri 'none'; frame-ancestors 'none'\r\nReferrer-Policy: same-origin\r\n\
         X-Content-Type-Options: nosniff\r\n{more}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub(super) fn saved_list(pages: &[SavedPage]) -> String {
    let (packed, asked_for): (Vec<_>, Vec<_>) = pages.iter().partition(|p| p.kind.is_packed());
    let mut list = String::new();
    if !asked_for.is_empty() {
        let update = post_button("/update", "", "Update all", "Update all saved pages");
        let rows = rows(&asked_for);
        list = format!(
            "<h2>Saved for your flight</h2><ul>{rows}</ul>{update}{}",
            post_button(
                "/send",
                "",
                "Send all to another device",
                "Send all saved pages to another device"
            )
        );
    }
    if !packed.is_empty() {
        let bytes = megabytes(packed.iter().map(|page| page.bytes).sum());
        list.push_str(&format!(
            "<details><summary>Packed for you: {}, {bytes}</summary><ul>{}</ul></details>",
            packed.len(),
            rows(&packed)
        ));
    }
    list
}

fn rows(pages: &[&SavedPage]) -> String {
    let rows = pages.iter().map(|page| {
        let (href, title) = (local_link("/page", &page.url), escape(&page.title));
        let (age, kb) = (describe_age(page.age()), page.bytes.div_ceil(1024));
        let origin = if page.is_unchecked {
            ", from another device, not checked yet"
        } else {
            ""
        };
        let send = post_button(
            "/send",
            &page.url,
            "Send",
            &format!("Send {} to another device", page.title),
        );
        let remove = post_button(
            "/remove",
            &page.url,
            "Remove",
            &format!("Remove {}", page.title),
        );
        format!(
            "<li><a href=\"{}\">{title}</a><small>Saved {age}, {kb} KB{origin}</small><div>{send}{remove}</div></li>",
            escape(&href)
        )
    });
    rows.collect()
}

/// Where someone adds the pages that another device sent.
pub(super) fn receive_section() -> String {
    "<h2>Pages from another device</h2>\
     <p>Send saved pages with AirDrop, Quick Share or a cable, then add the file here. \
     SkyMux checks each page with the server when you open it.</p>\
     <form action=\"/receive\" method=\"post\" enctype=\"multipart/form-data\">\
     <label for=\"file\">File with pages</label>\
     <input id=\"file\" name=\"file\" type=\"file\" accept=\".skymuxpages\" required>\
     <button class=\"second\">Add pages</button></form>"
        .to_string()
}

pub(super) fn describe_received(received: ReceivedPages) -> String {
    let pages = |n: usize| format!("{n} page{}", if n == 1 { "" } else { "s" });
    let mut text = format!("{} added.", pages(received.added));
    if received.had > 0 {
        text.push_str(&format!(" {} you had already.", pages(received.had)));
    }
    if received.left_out > 0 {
        let left_out = pages(received.left_out);
        text.push_str(&format!(
            " {left_out} left out, because of damage or no room."
        ));
    }
    text
}

/// Before saving from a link, which another site could have made.
pub(super) fn ask_to_save(typed: &str, is_sealed: bool) -> String {
    FormPage {
        status: "200 OK",
        title: "Save this page for the flight?",
        message: "It will open at once, even without Wi-Fi. This device keeps the copy.",
        typed,
        can_save: true,
        is_sealed,
        ..FormPage::default()
    }
    .render()
}
