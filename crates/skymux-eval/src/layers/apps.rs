//! Which file of an Android, iPhone or Mac app uses which, by the names they declare.

use super::files::source_files;
use super::tokens::{at, closing, tokens, Token};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const DECLARATIONS: [&str; 13] = [
    "class",
    "object",
    "interface",
    "struct",
    "enum",
    "protocol",
    "actor",
    "typealias",
    "func",
    "fun",
    "val",
    "var",
    "let",
];

pub(super) struct Source {
    pub(super) lines: usize,
    tokens: Vec<Token>,
    declares: BTreeSet<String>,
}

fn declared(tokens: &[Token]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut is_private = false;
    let mut i = 0;
    while i < tokens.len() {
        match at(tokens, i) {
            "private" | "fileprivate" => is_private = true,
            "(" | "[" | "{" => {
                is_private &= at(tokens, i) != "{";
                i = closing(tokens, i);
            }
            word if DECLARATIONS.contains(&word) && !DECLARATIONS.contains(&at(tokens, i + 1)) => {
                let mut name = i + 1;
                if at(tokens, name) == "<" {
                    while name < tokens.len() && at(tokens, name) != ">" {
                        name += 1;
                    }
                    name += 1;
                }
                // `fun View.show()` declares `show`.
                while at(tokens, name + 1) == "." {
                    name += 2;
                }
                if !is_private && tokens.get(name).is_some_and(Token::is_word) {
                    found.insert(at(tokens, name).to_string());
                }
                is_private = false;
                i = name;
            }
            _ => {}
        }
        i += 1;
    }
    found
}

/// The files of an app, by their path under `root`.
pub(super) fn read(root: &Path, ext: &str) -> Result<BTreeMap<String, Source>> {
    let mut files = BTreeMap::new();
    for path in source_files(root, ext)? {
        let source = std::fs::read_to_string(&path)
            .with_context(|| format!("can't read {}", path.display()))?;
        let code: Vec<&str> = source
            .lines()
            .map(|line| match line.split(' ').next() {
                Some("package" | "import") => "",
                _ => line,
            })
            .collect();
        let tokens = tokens(&code.join("\n"));
        let file = Source {
            lines: source.lines().count(),
            declares: declared(&tokens),
            tokens,
        };
        let name = path.strip_prefix(root)?.to_string_lossy().into_owned();
        files.insert(name, file);
    }
    Ok(files)
}

/// The files that `name` uses, each with the first line and name.
pub(super) fn uses(files: &BTreeMap<String, Source>, name: &str) -> Vec<(String, (usize, String))> {
    let file = &files[name];
    let mut found = Vec::new();
    for (there, other) in files.iter().filter(|(there, _)| *there != name) {
        let used = file.tokens.iter().find(|token| {
            other.declares.contains(&token.text) && !file.declares.contains(&token.text)
        });
        if let Some(used) = used {
            found.push((there.clone(), (used.line, used.text.clone())));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shared_top_level_names_count() {
        let kotlin = "private val A = 1\nfun <T> View.show(t: T) { val inner = 1 }\n\
                      data class Page(val url: String)\nobject Engine { fun start() {} }";
        let expected = ["Engine", "Page", "show"].map(str::to_string);
        assert_eq!(declared(&tokens(kotlin)), expected.into());
        let swift = "@MainActor final class Model { let x = 1 }\nfileprivate struct No {}\n\
                     enum Mode { case on }\nextension Mode { func f() {} }";
        let expected = ["Mode", "Model"].map(str::to_string);
        assert_eq!(declared(&tokens(swift)), expected.into());
    }
}
