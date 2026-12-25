//! The part of the local page about packing: the choices, and the pages that still have to load.

use super::page::{describe_age, escape, post_button};
use crate::pack_list::{LaterPage, PackChoices, PackStatus};
use crate::saved::now;
use std::time::Duration;

pub(super) fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// What a form with the choices says. A box that is not ticked is not in the form.
pub(super) fn read_choices(is_ticked: impl Fn(&str) -> bool) -> PackChoices {
    PackChoices {
        is_on: is_ticked("on"),
        links: is_ticked("links"),
        sites: is_ticked("sites"),
        mobile_data: is_ticked("mobile_data"),
        next_pages: is_ticked("next_pages"),
        // Only apps keep pages that did not open.
        ..PackChoices::default()
    }
}

/// What someone reads after changing the choices.
pub(super) fn saved_choices(choices: PackChoices) -> &'static str {
    if choices.is_on {
        "SkyMux packs whenever the connection is good and it is on."
    } else if choices.next_pages {
        "SkyMux loads the next pages while you read. It doesn't pack by itself."
    } else {
        "SkyMux loads no pages by itself. Pages it packed stay until you remove them."
    }
}

pub(super) fn pack_section(status: &PackStatus, is_sealed: bool) -> String {
    let choices = &status.choices;
    let row = |name: &str, is_ticked: bool, label: &str, hint: &str| {
        let checked = if is_ticked { " checked" } else { "" };
        format!(
            "<label class=\"choice\"><input type=\"checkbox\" name=\"{name}\"{checked}>\
             <span>{label}<small>{hint}</small></span></label>"
        )
    };
    let reader = if is_sealed {
        "A sealed SkyMux server loads these pages, so whoever runs it can't read them."
    } else {
        "The SkyMux server loads these pages, so it can read them."
    };
    let rows = [
        row("on", choices.is_on, "Pack for me", reader),
        row(
            "links",
            choices.links,
            "Stories your pages link to",
            "Up to 12 from each page.",
        ),
        row(
            "sites",
            choices.sites,
            "Sites you open often",
            "Counts the days you open a site in Express. Only this computer keeps that.",
        ),
        row(
            "mobile_data",
            choices.mobile_data,
            "Use a phone's mobile data too",
            "SkyMux notices an iPhone's hotspot. Other hotspots look like Wi-Fi.",
        ),
    ];
    // A sealed server never loads pages that nobody asked for.
    let next = if is_sealed {
        String::new()
    } else {
        let hint =
            "The words of up to 12 stories from the page you are on, so a tap shows them at \
            once. The SkyMux server can read them, and they use more data.";
        let label = "Load the next pages while I read";
        format!(
            "<h2>While you read</h2>{}",
            row("next_pages", choices.next_pages, label, hint)
        )
    };
    let mut state = format!("Saved pages take {}.", megabytes(status.bytes));
    if status.choices.is_on {
        let packed = match (&status.problem, status.packed_at) {
            (Some(problem), _) => format!(" The last packing stopped: {}", escape(problem)),
            (None, 0) => " SkyMux packs at the next good connection.".to_string(),
            (None, at) => {
                let age = Duration::from_secs(now().saturating_sub(at));
                format!(" Last packed {}.", describe_age(age))
            }
        };
        state.push_str(&packed);
    }
    let remove = if status.packed > 0 {
        let label = format!("Remove what SkyMux packed ({})", status.packed);
        post_button("/unpack", "", &label, &label)
    } else {
        String::new()
    };
    format!(
        "<form action=\"/pack\" method=\"post\">{next}<h2>Pack before a flight</h2>\
         <p>On good Wi-Fi, SkyMux keeps your saved pages current and adds what you allow here.</p>\
         {}<button class=\"second\">Save choices</button></form>\
         <p>{state}</p>{remove}",
        rows.concat()
    )
}

pub(super) fn later_list(pages: &[LaterPage]) -> String {
    if pages.is_empty() {
        return String::new();
    }
    let rows = pages.iter().map(|page| {
        let url = escape(&page.url);
        let state = page.problem.as_deref();
        let state = escape(state.unwrap_or("Loads when there is a connection"));
        let name = format!("Do not load {}", page.url);
        let remove = post_button("/forget", &page.url, "Remove", &name);
        format!("<li><span>{url}</span><small>{state}</small>{remove}</li>")
    });
    format!(
        "<h2>To load later</h2><ul>{}</ul>",
        rows.collect::<String>()
    )
}
