//! Links and searches for a reader who has no client, and reads on the relay's own website.

use super::forms::escape;
use skymux_net::{read_address, Address};

/// How links and searches start in a page. The client answers these addresses.
const PAGE_HREF: &str = "href=\"/page?url=";
const FIND_ACTION: &str = "action=\"/find\"";

/// Whether this holds only what an address in a query is written with.
fn is_encoded(address: &str) -> bool {
    let is_plain = |b: u8| b.is_ascii_alphanumeric() || b"*-._+%".contains(&b);
    address.bytes().all(is_plain)
}

/// Send the links and searches of a finished page to `home` on this relay. Links that may hold a
/// secret go straight to their site.
pub(super) fn lead_through(html: &[u8], home: &str) -> Vec<u8> {
    let html = String::from_utf8_lossy(html);
    let html = html.replace(FIND_ACTION, &format!("action=\"{home}/find\""));
    let mut parts = html.split(PAGE_HREF);
    let mut out = parts.next().unwrap_or("").to_string();
    for part in parts {
        // A hostile page can hold this text inside an attribute of its own. Changing anything but an
        // address that the relay wrote could end that attribute and bring back what was removed.
        let link = part.split_once('"');
        let Some((address, after)) = link.filter(|(address, _)| is_encoded(address)) else {
            out += PAGE_HREF;
            out += part;
            continue;
        };
        let query = format!("url={address}");
        let url = url::form_urlencoded::parse(query.as_bytes()).next();
        match url.map(|(_, url)| read_address(&url)) {
            Some(Address::Private(url)) => {
                let url = escape(url.as_str()).replace('\'', "&#39;");
                out += &format!("href=\"{url}\"");
            }
            _ => out += &format!("href=\"{home}?url={address}\""),
        }
        out += after;
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_and_searches_go_to_the_website_and_secrets_to_their_site() {
        let page = "<a href=\"/page?url=https%3A%2F%2Fa.b%2Fc\">1</a>\
                    <a href=\"/page?url=https%3A%2F%2Fa.b%2F%3Ftoken%3D%27x\">2</a>\
                    <form action=\"/find\"></form><a href=\"#top\">3</a>";
        assert_eq!(
            String::from_utf8(lead_through(page.as_bytes(), "/read/k")).unwrap(),
            "<a href=\"/read/k?url=https%3A%2F%2Fa.b%2Fc\">1</a>\
             <a href=\"https://a.b/?token=%27x\">2</a>\
             <form action=\"/read/k/find\"></form><a href=\"#top\">3</a>"
        );
    }

    #[test]
    fn text_that_only_looks_like_a_link_stays_as_it_is() {
        for page in [
            "<p title='href=\"/page?url=https%3A%2F%2Fa.b%2F%3Ftoken%3D1' class='<input type=password>\"'>",
            "<p title='href=\"/page?url=https%3A%2F%2Fa.b%2F%3Ftoken%3D1'>",
            "<p title='href=\"/page?url=https%3A%2F%2Fa.b%2F%3Ftoken%3D1 x\"'>",
        ] {
            assert_eq!(lead_through(page.as_bytes(), "/read/k"), page.as_bytes());
        }
    }
}
