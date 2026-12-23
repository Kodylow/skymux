//! Drops the CSS rules that a page cannot use. Most of a site's stylesheet is for its other pages.

use std::collections::HashSet;

const MAX_NESTING: usize = 8;
const MAX_KEYFRAMES_BYTES: usize = 2 * 1024;

/// The name that starts `text`, with its escapes undone, as in `md\:flex`. `None` when it has a
/// numeric escape.
fn name(text: &str) -> Option<String> {
    let mut name = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => name.push(chars.next().filter(|c| !c.is_ascii_hexdigit())?),
            _ if c.is_alphanumeric() || matches!(c, '-' | '_') || !c.is_ascii() => name.push(c),
            _ => break,
        }
    }
    Some(name)
}

/// Whether the page has every class and id that `selector` demands. What follows the first bracket
/// is not looked at, because names inside `:not()` or `:is()` demand nothing.
fn may_match(selector: &str, names: &HashSet<String>) -> bool {
    let mut previous = ' ';
    for (i, c) in selector.char_indices() {
        let escaped = std::mem::replace(&mut previous, c) == '\\';
        match c {
            _ if escaped => previous = ' ',
            '(' | '[' => return true,
            '.' | '#' => {
                let known = name(&selector[i + 1..]).is_none_or(|name| names.contains(&name));
                if !known {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

/// `selectors` without those that cannot match, or `None` when nothing is left.
fn matching(selectors: &str, names: &HashSet<String>) -> Option<String> {
    // A comma inside brackets separates nothing.
    if selectors.contains(['(', '[']) {
        let any = selectors.split(',').any(|s| may_match(s, names));
        return any.then(|| selectors.to_string());
    }
    let kept = selectors.split(',').filter(|s| may_match(s, names));
    let kept: Vec<_> = kept.map(str::trim).collect();
    (!kept.is_empty()).then(|| kept.join(","))
}

/// The stylesheets that `css` pulls in with `@import`, which may only stand at its start.
pub(super) fn imports(css: &str) -> Vec<String> {
    let css = strip_comments(css);
    let mut found = Vec::new();
    for statement in css.split(';').map(str::trim) {
        if statement.starts_with("@charset") || statement.starts_with("@layer") {
            continue;
        }
        let Some(rest) = statement.strip_prefix("@import") else {
            break;
        };
        let rest = rest.trim_start().trim_start_matches("url(");
        let quotes = ['"', '\''];
        let address = rest.trim_start_matches(quotes);
        let end = address.find([')', '"', '\'', ' ']).unwrap_or(address.len());
        found.push(address[..end].to_string());
    }
    found
}

/// Append the rules of `css` that a page with these class and id names can use.
pub(super) fn prune(css: &str, names: &HashSet<String>, out: &mut String) {
    let css = strip_comments(css);
    prune_nested(&css, names, out, 0);
}

/// Append the `@keyframes` of `css` that the rules in `out` use. Without them, text that fades in
/// would never show.
pub(super) fn add_keyframes(css: &str, out: &mut String) {
    let used: HashSet<String> = out
        .match_indices("animation")
        .flat_map(|(at, _)| {
            let start = start_of(&out[at..]);
            let declaration = start.split([';', '}']).next().unwrap_or("");
            let words = declaration.split([':', ',', ' ']).map(str::to_string);
            words.collect::<Vec<_>>()
        })
        .collect();
    let css = strip_comments(css);
    let mut done = 0;
    for (at, _) in css.match_indices("@keyframes") {
        // One inside another is already copied. Copying each would multiply the stylesheet.
        if at < done {
            continue;
        }
        let rule = &css[at..];
        let Some(open) = start_of(rule).find('{') else {
            continue;
        };
        let block = &rule.as_bytes()[open..];
        let block = &block[..block.len().min(MAX_KEYFRAMES_BYTES)];
        let Some(end) = closing_brace(block) else {
            continue;
        };
        if used.contains(rule["@keyframes".len()..open].trim()) {
            out.push_str(&rule[..=open + end]);
            done = at + open + end;
        }
    }
}

/// Enough of `css` for a name or a declaration. Looking further each time would let a small
/// stylesheet cost a lot.
fn start_of(css: &str) -> &str {
    let end = css.char_indices().nth(200).map_or(css.len(), |(i, _)| i);
    &css[..end]
}

/// Where the block that starts `css` ends.
fn closing_brace(css: &[u8]) -> Option<usize> {
    let mut open = 0;
    css.iter().position(|b| {
        open += match b {
            b'{' => 1,
            b'}' => -1,
            _ => 0,
        };
        open == 0
    })
}

fn prune_nested(css: &str, names: &HashSet<String>, out: &mut String, depth: usize) {
    let mut rest = css;
    while let Some(open) = rest.find('{') {
        let prelude = rest[..open].trim();
        // A statement such as `@import "x";` or `@charset` may precede the selector.
        let prelude = prelude.rsplit(';').next().unwrap_or("").trim();
        let Some(length) = closing_brace(&rest.as_bytes()[open..]) else {
            return;
        };
        let close = open + length;
        let body = rest[open + 1..close].trim();
        rest = &rest[close + 1..];
        let name = prelude.split([' ', '(']).next().unwrap_or("");
        match name {
            // Print styles never apply, and nothing real nests deeper than the limit.
            "@media" if prelude.contains("print") => {}
            "@media" | "@supports" | "@layer" | "@container" if depth == MAX_NESTING => {}
            "@media" | "@supports" | "@layer" | "@container" => {
                let mut inner = String::new();
                prune_nested(body, names, &mut inner, depth + 1);
                if !inner.is_empty() {
                    out.push_str(&format!("{prelude}{{{inner}}}"));
                }
            }
            "@font-face" | "@keyframes" | "@-webkit-keyframes" => {}
            _ if body.is_empty() => {}
            _ if name.starts_with('@') => out.push_str(&format!("{prelude}{{{body}}}")),
            _ => {
                if let Some(selectors) = matching(prelude, names) {
                    out.push_str(&format!("{selectors}{{{body}}}"));
                }
            }
        }
    }
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("*/") else {
            return out;
        };
        rest = &rest[start + end + 2..];
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pruned(css: &str) -> String {
        let names = ["card", "top", "a_b", "md:flex"].map(String::from).into();
        let mut out = String::new();
        prune(css, &names, &mut out);
        out
    }

    #[test]
    fn keeps_only_rules_that_can_match() {
        assert_eq!(
            pruned("p{a:b} .card p{c:d} .gone{e:f}"),
            "p{a:b}.card p{c:d}"
        );
        assert_eq!(pruned(".gone,#top{a:b}"), "#top{a:b}");
        assert_eq!(pruned(".a_b:not(.gone){a:b}"), ".a_b:not(.gone){a:b}");
        assert_eq!(pruned(".gone:not(.card),.gone[x]{a:b}"), "");
        assert_eq!(pruned(r".md\:flex,.md\:gone{a:b}"), r".md\:flex{a:b}");
        assert_eq!(pruned(r".\31 a{a:b}"), r".\31 a{a:b}");
        assert_eq!(pruned("@charset \"x\"; .card{a:b}"), ".card{a:b}");
        assert_eq!(
            pruned("@media (width>1px){.gone{a:b}.card{c:d}} @media print{p{a:b}}"),
            "@media (width>1px){.card{c:d}}"
        );
        assert_eq!(pruned("@font-face{src:url(x)}/* { */p{a:b}"), "p{a:b}");
    }

    #[test]
    fn keyframes_stay_with_the_rules_that_use_them() {
        let css = "@keyframes in{from{opacity:0}to{opacity:1}}@keyframes other{to{a:b}}";
        let mut out = "p{animation:in 1s forwards}".to_string();
        add_keyframes(css, &mut out);
        assert_eq!(
            out,
            "p{animation:in 1s forwards}@keyframes in{from{opacity:0}to{opacity:1}}"
        );
        add_keyframes("@keyframes", &mut out);
        add_keyframes("@keyframes in{{", &mut out);
    }

    #[test]
    fn imports_stand_at_the_start() {
        let css = "@charset 'x';/* a */@import url(a.css);@import \"b.css\" screen;p{}@import 'c';";
        assert_eq!(imports(css), ["a.css", "b.css"]);
        assert!(imports("p{a:b}").is_empty());
    }

    #[test]
    fn broken_or_hostile_css_ends_quietly() {
        for css in ["p{", "}}}", "{", "/*", ".", "@media{{{{", "é{ü:ö"] {
            pruned(css);
        }
        pruned(&"@media x{".repeat(200_000));
        for css in ["@keyframes ", "animation ", "@keyframes a{", ".a.a"] {
            let css = css.repeat(20_000) + "{x:y}";
            let mut out = css.clone();
            add_keyframes(&css, &mut out);
            pruned(&css);
        }
        let deep = "@media x{".repeat(1_000) + &"}".repeat(1_000);
        assert!(pruned(&deep).is_empty());
    }

    #[test]
    fn nested_keyframes_are_copied_once() {
        let css = "@keyframes a{".repeat(100) + &"}".repeat(100);
        let mut out = "p{animation:a 1s}".to_string();
        add_keyframes(&css, &mut out);
        assert!(out.len() < css.len() + 100);
    }
}
