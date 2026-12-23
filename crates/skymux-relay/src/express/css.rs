//! Drops the CSS rules that a page cannot use. Most of a site's stylesheet is for its other pages.

use std::collections::HashSet;

const MAX_NESTING: usize = 8;

/// Whether every class and id in `selector` occurs in the page.
fn may_match(selector: &str, names: &HashSet<String>) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii();
    // Escapes and functional pseudo-classes such as `:not(.x)` are kept rather than understood.
    if selector.contains(['\\', '(', '[']) {
        return true;
    }
    selector.match_indices(['.', '#']).all(|(i, _)| {
        let rest = &selector[i + 1..];
        let end = rest.find(|c| !is_name(c)).unwrap_or(rest.len());
        names.contains(&rest[..end])
    })
}

/// Append the rules of `css` that a page with these class and id names can use.
pub(super) fn prune(css: &str, names: &HashSet<String>, out: &mut String) {
    prune_nested(&strip_comments(css), names, out, 0);
}

fn prune_nested(css: &str, names: &HashSet<String>, out: &mut String, depth: usize) {
    let mut rest = css;
    while let Some(open) = rest.find('{') {
        let prelude = rest[..open].trim();
        // A statement such as `@import "x";` or `@charset` may precede the selector.
        let prelude = prelude.rsplit(';').next().unwrap_or("").trim();
        let mut open_braces = 0;
        let close = rest[open..].char_indices().find_map(|(i, c)| {
            open_braces += match c {
                '{' => 1,
                '}' => -1,
                _ => 0,
            };
            (open_braces == 0).then_some(open + i)
        });
        let Some(close) = close else { return };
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
                if prelude.split(',').any(|s| may_match(s, names)) {
                    out.push_str(&format!("{prelude}{{{body}}}"));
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
        let names = ["card", "top", "a_b"].map(String::from).into();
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
        assert_eq!(pruned(".gone,#top{a:b}"), ".gone,#top{a:b}");
        assert_eq!(pruned(".a_b:not(.gone){a:b}"), ".a_b:not(.gone){a:b}");
        assert_eq!(pruned("@charset \"x\"; .card{a:b}"), ".card{a:b}");
        assert_eq!(
            pruned("@media (width>1px){.gone{a:b}.card{c:d}} @media print{p{a:b}}"),
            "@media (width>1px){.card{c:d}}"
        );
        assert_eq!(pruned("@font-face{src:url(x)}/* { */p{a:b}"), "p{a:b}");
    }

    #[test]
    fn broken_or_hostile_css_ends_quietly() {
        for css in ["p{", "}}}", "{", "/*", ".", "@media{{{{", "é{ü:ö"] {
            pruned(css);
        }
        pruned(&"@media x{".repeat(200_000));
        let deep = "@media x{".repeat(1_000) + &"}".repeat(1_000);
        assert!(pruned(&deep).is_empty());
    }
}
