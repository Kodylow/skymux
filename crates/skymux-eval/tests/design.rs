//! Keeps every app and page on the colors and spacing of `docs/design-system.md`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Light and dark, as upper-case `RRGGBB`.
type Palette = BTreeMap<String, (String, String)>;

const ANDROID: &str = "mobile/android/app/src/main";
const IPHONE: &str = "mobile/ios/Sources/Screens";
const MAC: &str = "macos/SkyMuxMenuBar/Sources/SkyMuxMenuBar";
const PAGES: [&str; 10] = [
    "crates/skymux-service/src/landing.html",
    "crates/skymux-service/src/not_found.html",
    "crates/skymux-service/src/race.html",
    "crates/skymux-service/src/billing/assets/pricing.html",
    "crates/skymux-service/src/billing/assets/checkout_success.html",
    "crates/skymux-service/src/billing/assets/privacy.html",
    "crates/skymux-relay/src/visitors/page.html",
    "crates/skymux-client/src/status.html",
    "crates/skymux-client/src/proxy/express.css",
    "extension/popup.css",
];

/// What the pages call a role. Their names are short, because they pay for every byte.
const WEB_NAMES: [(&str, &str); 14] = [
    ("bg", "bg"),
    ("field", "surface"),
    ("soft", "surface_2"),
    ("surface-2", "surface_2"),
    ("ink", "ink"),
    ("muted", "ink_muted"),
    ("ink-muted", "ink_muted"),
    ("edge", "control_line"),
    ("main", "action"),
    ("on-main", "on_action"),
    ("warn", "caution_soft"),
    ("bad", "danger_soft"),
    ("danger", "danger"),
    ("live", "live"),
];
/// The extension spells these like the guide, with a hyphen.
const SAME_NAMES: [&str; 5] = ["line", "control-line", "action", "on-action", "on-live"];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// Files with this ending in a folder and below it, with their paths from the root.
fn files(folder: &str, ending: &str) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root().join(folder)).unwrap() {
        let entry = entry.unwrap();
        let path = format!("{folder}/{}", entry.file_name().to_string_lossy());
        if entry.file_type().unwrap().is_dir() {
            found.extend(files(&path, ending));
        } else if path.ends_with(ending) {
            found.push(path);
        }
    }
    found
}

fn guide() -> Palette {
    let palette: Palette = read("docs/design-system.md")
        .lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let light = cells.get(2)?.strip_prefix('#')?;
            let dark = cells.get(3)?.strip_prefix('#')?;
            Some((cells[1].to_owned(), (light.to_owned(), dark.to_owned())))
        })
        .collect();
    assert_eq!(palette.len(), 15, "the guide's color table");
    palette
}

/// The text between `start` and `end`, for every place it occurs.
fn between<'a>(text: &'a str, start: &'a str, end: &'a str) -> impl Iterator<Item = &'a str> {
    text.split(start)
        .skip(1)
        .filter_map(move |rest| rest.split(end).next())
}

fn android_colors(folder: &str) -> BTreeMap<String, String> {
    between(
        &read(&format!("{ANDROID}/res/{folder}/colors.xml")),
        "<color name=\"sky_",
        "</color>",
    )
    .filter_map(|color| {
        let (name, value) = color.split_once("\">#")?;
        Some((name.to_owned(), value.to_uppercase()))
    })
    .collect()
}

#[test]
fn android_uses_the_guides_colors() {
    let (light, dark) = (android_colors("values"), android_colors("values-night"));
    let found: Palette = light
        .into_iter()
        .map(|(name, light)| {
            // A color that is the same in the dark is written once.
            let dark = dark.get(&name).unwrap_or(&light).clone();
            (name, (light, dark))
        })
        .collect();
    assert_eq!(found, guide());
}

#[test]
fn iphone_and_mac_use_the_guides_colors() {
    for folder in [IPHONE, MAC] {
        let path = format!("{folder}/SkyColor.swift");
        let source = read(&path);
        let found: Palette = between(&source, "static let ", ")\n")
            .filter_map(|line| {
                let (name, values) = line.split_once(" = make(0x")?;
                let (light, dark) = values.split_once(", 0x")?;
                let mut role = String::new();
                for c in name.chars() {
                    if c.is_ascii_uppercase() || c.is_ascii_digit() {
                        role.push('_');
                    }
                    role.push(c.to_ascii_lowercase());
                }
                Some((role, (light.to_owned(), dark.to_owned())))
            })
            .collect();
        assert_eq!(found, guide(), "{path}");
    }
}

/// The `--name: #value` pairs of a style rule.
fn variables(rule: &str) -> BTreeMap<&str, String> {
    rule.split(['{', ';', '}'])
        .filter_map(|part| part.trim().strip_prefix("--")?.split_once(':'))
        .filter_map(|(name, value)| {
            let hex = value.trim().strip_prefix('#')?.to_uppercase();
            Some((name, hex))
        })
        .collect()
}

#[test]
fn pages_use_the_guides_colors() {
    let guide = guide();
    for path in PAGES {
        let text = read(path);
        let mut rules = between(&text, ":root", "}");
        let light = variables(rules.next().unwrap());
        let dark = variables(rules.next().unwrap());
        assert!(
            light.contains_key("bg") && dark.contains_key("bg"),
            "{path}"
        );
        for (name, light) in light {
            let role = WEB_NAMES
                .iter()
                .find(|(web, _)| *web == name)
                .map(|(_, role)| (*role).to_owned())
                .or_else(|| SAME_NAMES.contains(&name).then(|| name.replace('-', "_")))
                .unwrap_or_else(|| panic!("{path}: --{name} isn't in the guide"));
            let dark = dark.get(name).unwrap_or(&light).clone();
            assert_eq!((light, dark), guide[&role], "{path}: --{name}");
        }
    }
}

fn luminance(hex: &str) -> f64 {
    let channel = |at: usize| {
        let value = f64::from(u8::from_str_radix(&hex[at..at + 2], 16).unwrap()) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
}

fn contrast(a: &str, b: &str) -> f64 {
    let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
    a.max(b) / a.min(b)
}

#[test]
fn text_and_controls_can_be_read() {
    let guide = guide();
    let check = |front: &str, back: &str, least: f64| {
        let (front_pair, back_pair) = (&guide[front], &guide[back]);
        for (look, front_hex, back_hex) in [
            ("light", &front_pair.0, &back_pair.0),
            ("dark", &front_pair.1, &back_pair.1),
        ] {
            let ratio = contrast(front_hex, back_hex);
            assert!(ratio >= least, "{front} on {back}, {look}: {ratio:.2}");
        }
    };
    // WCAG AA: 4.5 for text, 3 for the edge of a control.
    for back in ["bg", "surface", "surface_2", "caution_soft", "danger_soft"] {
        check("ink", back, 4.5);
    }
    for back in ["bg", "surface", "surface_2"] {
        check("ink_muted", back, 4.5);
    }
    for back in ["bg", "surface"] {
        check("danger", back, 4.5);
        check("control_line", back, 3.0);
        check("live", back, 3.0);
    }
    check("on_action", "action", 4.5);
    check("caution", "caution_soft", 3.0);
    check("danger", "danger_soft", 3.0);
    check("on_live", "live", 3.0);
    check("on_live", "control_line", 3.0);
}

const SCALE: [f64; 8] = [0.0, 4.0, 8.0, 12.0, 16.0, 24.0, 32.0, 48.0];

/// The number at the start of a text, and what follows it.
fn number(text: &str) -> Option<(f64, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')
        .unwrap_or(text.len());
    Some((text[..end].parse().ok()?, &text[end..]))
}

fn assert_all_on_the_scale(found: Vec<(String, f64)>) {
    assert!(found.len() > 20, "the check finds what it looks for");
    let off: Vec<_> = found
        .into_iter()
        .filter(|(_, value)| !SCALE.contains(value))
        .map(|(place, value)| format!("{place}: {value}"))
        .collect();
    assert!(off.is_empty(), "not on the scale:\n{}", off.join("\n"));
}

#[test]
fn android_gaps_are_on_the_scale() {
    let mut found = Vec::new();
    for path in files(&format!("{ANDROID}/res"), ".xml") {
        let text = read(&path);
        for name in ["android:padding", "android:layout_margin"] {
            for rest in text.split(name).skip(1) {
                // `="16dp"` in a layout, `">16dp<` in a style.
                let value = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
                let value = value.trim_start_matches(['=', '"', '>']);
                let Some((value, "dp")) = number(value).map(|(n, unit)| (n, &unit[..2])) else {
                    continue;
                };
                // The one exception: an icon button's touch area sticks out.
                if value != -12.0 {
                    found.push((format!("{path} {name}"), value));
                }
            }
        }
    }
    assert_all_on_the_scale(found);
}

#[test]
fn iphone_and_mac_gaps_are_on_the_scale() {
    for folder in [IPHONE, MAC] {
        let mut found = Vec::new();
        for path in files(folder, ".swift") {
            for (at, line) in read(&path).lines().enumerate() {
                for name in ["spacing: ", ".padding(", "minLength: ", "cornerRadius: "] {
                    for rest in line.split(name).skip(1) {
                        let rest = match rest.rsplit_once(", ") {
                            Some((edge, value)) if name == ".padding(" && edge.contains('.') => {
                                value
                            }
                            _ => rest,
                        };
                        let Some((value, _)) = number(rest) else {
                            continue;
                        };
                        // The hairline between rows, and a note's button that reaches into its padding.
                        let is_line = name == "spacing: " && value == 1.0;
                        if !is_line {
                            found.push((format!("{path}:{}", at + 1), value.abs()));
                        }
                    }
                }
            }
        }
        assert_all_on_the_scale(found);
    }
}

#[test]
fn page_gaps_are_on_the_scale() {
    let mut found = Vec::new();
    for path in PAGES {
        for rule in read(path).split(['{', ';', '}', '\n']) {
            let Some((name, values)) = rule.trim().split_once(':') else {
                continue;
            };
            if !["padding", "margin", "gap"]
                .iter()
                .any(|n| name.starts_with(n))
            {
                continue;
            }
            for value in values.split([' ', ',', '(', ')']) {
                let value = match number(value) {
                    Some((value, "px" | "")) => value,
                    Some((value, "rem")) => value * 16.0,
                    _ => continue,
                };
                found.push((format!("{path} {}", rule.trim()), value.abs()));
            }
        }
    }
    assert_all_on_the_scale(found);
}
