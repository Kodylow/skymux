//! Which file of a crate uses which.

use super::files::source_files;
use super::tokens::{at, closing, tokens, Token};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// A module by its path from the crate's root, so the root itself is empty.
pub(super) type Module = Vec<String>;

/// One place where a file uses another: the line, and the name used.
pub(super) type Place = (usize, String);

/// The source files of one crate, without tests.
pub(super) struct Crate {
    pub(super) folder: String,
    pub(super) files: BTreeMap<Module, File>,
}

pub(super) struct File {
    pub(super) lines: usize,
    tokens: Vec<Token>,
    /// Names brought in by `use`, and what they stand for.
    imports: HashMap<String, Import>,
    /// The types that this file adds methods to, with those methods.
    methods: HashMap<String, BTreeSet<String>>,
}

struct Import {
    line: usize,
    path: Vec<String>,
    /// Passed on to others, which is no use of it here.
    is_public: bool,
}

/// Drop what is only built for tests. Returns the modules that are.
fn without_tests(tokens: Vec<Token>) -> (Vec<Token>, Vec<String>) {
    let mut kept = Vec::new();
    let mut test_modules = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let is_cfg = at(&tokens, i) == "#" && at(&tokens, i + 2) == "cfg";
        let end = if is_cfg { closing(&tokens, i + 1) } else { i };
        let words = &tokens[i..end];
        let is_test = words.iter().any(|t| t.is("test")) && !words.iter().any(|t| t.is("not"));
        if !is_test {
            kept.push(tokens[i].clone());
            i += 1;
            continue;
        }
        i = end + 1;
        while at(&tokens, i) == "#" {
            i = closing(&tokens, i + 1) + 1;
        }
        if at(&tokens, i) == "mod" && at(&tokens, i + 2) == ";" {
            test_modules.push(at(&tokens, i + 1).to_string());
        }
        // One item, match arm or enum variant.
        while i < tokens.len() {
            match at(&tokens, i) {
                ";" | "," => break,
                "{" => {
                    i = closing(&tokens, i);
                    break;
                }
                "(" | "[" => i = closing(&tokens, i),
                ")" | "]" | "}" => {
                    i -= 1;
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        i += 1;
    }
    (kept, test_modules)
}

/// Every path in the `use` tree at `i`, with the name each goes by.
fn use_tree(tokens: &[Token], i: usize, before: &[String], found: &mut Vec<(String, Vec<String>)>) {
    if at(tokens, i) == "{" {
        let end = closing(tokens, i);
        let mut start = i + 1;
        while start < end {
            use_tree(tokens, start, before, found);
            while start < end && at(tokens, start) != "," {
                start = if at(tokens, start) == "{" {
                    closing(tokens, start)
                } else {
                    start
                } + 1;
            }
            start += 1;
        }
        return;
    }
    let mut path = before.to_vec();
    let word = at(tokens, i);
    if word != "self" || before.is_empty() {
        path.push(word.to_string());
    }
    if at(tokens, i + 1) == "::" {
        return use_tree(tokens, i + 2, &path, found);
    }
    let name = match at(tokens, i + 1) {
        "as" => at(tokens, i + 2).to_string(),
        _ => path.last().cloned().unwrap_or_default(),
    };
    found.push((name, path));
}

/// The type that the `impl` at `i` adds methods to, unless it is for a trait, and where its block
/// opens.
fn impl_block(tokens: &[Token], i: usize) -> (Option<&str>, usize) {
    let mut open = i + 1;
    let (mut angles, mut owner, mut is_trait) = (0, None, false);
    while open < tokens.len() && at(tokens, open) != "{" {
        match at(tokens, open) {
            "<" => angles += 1,
            ">" if !matches!(at(tokens, open - 1), "-" | "=") => angles -= 1,
            "for" if angles == 0 => is_trait = true,
            "where" => {
                while open < tokens.len() && at(tokens, open) != "{" {
                    open += 1;
                }
                break;
            }
            word if angles == 0 && tokens[open].is_word() => owner = Some(word),
            _ => {}
        }
        open += 1;
    }
    (owner.filter(|_| !is_trait), open)
}

impl File {
    fn read(source: &str) -> (Self, Vec<String>) {
        let (tokens, test_modules) = without_tests(tokens(source));
        let mut imports = HashMap::new();
        let mut methods: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut rest = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            let is_item = i == 0 || matches!(at(&tokens, i - 1), ";" | "}" | "{" | "]");
            if at(&tokens, i) == "use" {
                let is_public = !is_item;
                let line = tokens[i].line;
                let mut found = Vec::new();
                use_tree(&tokens, i + 1, &[], &mut found);
                for (name, path) in found {
                    imports.insert(
                        name,
                        Import {
                            line,
                            path,
                            is_public,
                        },
                    );
                }
                while i < tokens.len() && at(&tokens, i) != ";" {
                    i += 1;
                }
            } else if at(&tokens, i) == "impl" && (is_item || at(&tokens, i - 1) == "unsafe") {
                let (owner, open) = impl_block(&tokens, i);
                let end = closing(&tokens, open).min(tokens.len());
                if let Some(owner) = owner {
                    let mut at_item = open + 1;
                    while at_item < end {
                        if at(&tokens, at_item) == "{" {
                            at_item = closing(&tokens, at_item);
                        } else if at(&tokens, at_item) == "fn" {
                            let name = at(&tokens, at_item + 1).to_string();
                            methods.entry(owner.to_string()).or_default().insert(name);
                        }
                        at_item += 1;
                    }
                }
                rest.push(tokens[i].clone());
            } else {
                rest.push(tokens[i].clone());
            }
            i += 1;
        }
        let file = Self {
            lines: source.lines().count(),
            tokens: rest,
            imports,
            methods,
        };
        (file, test_modules)
    }
}

impl Crate {
    pub(super) fn read(folder: &str, src: &Path) -> Result<Self> {
        let mut files = BTreeMap::new();
        let mut tests = Vec::new();
        for path in source_files(src, "rs")? {
            let source = std::fs::read_to_string(&path)
                .with_context(|| format!("can't read {}", path.display()))?;
            let module = module_of(path.strip_prefix(src)?);
            let (file, test_modules) = File::read(&source);
            tests.extend(test_modules.into_iter().map(|name| child(&module, &name)));
            files.insert(module, file);
        }
        files.retain(|module, _| !tests.iter().any(|t| module.starts_with(t)));
        let folder = folder.to_string();
        Ok(Self { folder, files })
    }

    /// The file that holds what `path` names, following what files pass on.
    fn find(&self, path: &[String], hops: usize) -> Option<Module> {
        let len = (0..=path.len())
            .rev()
            .find(|n| self.files.contains_key(&path[..*n]))?;
        let module = &path[..len];
        let import = path
            .get(len)
            .and_then(|name| self.files[module].imports.get(name));
        if let Some(import) = import.filter(|_| hops > 0) {
            if let Some(target) = self.absolute(module, &import.path) {
                let target = [&target, &path[len + 1..]].concat();
                return self.find(&target, hops - 1);
            }
        }
        Some(module.to_vec())
    }

    /// `path` as written in `module`, from the crate's root. `None` if it leaves the crate.
    fn absolute(&self, module: &[String], path: &[String]) -> Option<Vec<String>> {
        let mut base = module.to_vec();
        let mut rest = path;
        match path.first()?.as_str() {
            "crate" => {
                base.clear();
                rest = &path[1..];
            }
            "self" => rest = &path[1..],
            "super" => {
                while rest.first().is_some_and(|word| word == "super") {
                    base.pop();
                    rest = &rest[1..];
                }
            }
            first if self.files.contains_key(&child(module, first)) => {}
            _ => return None,
        }
        base.extend(rest.iter().cloned());
        Some(base)
    }
}

/// Every use of another file, by crate and module: in this crate, or in one of `all`.
pub(super) fn uses(all: &[Crate], krate: &Crate, module: &Module) -> Vec<(String, Module, Place)> {
    let file = &krate.files[module];
    let mut found = Vec::new();
    let mut add = |path: &[String], line: usize| {
        let other = path.first().and_then(|first| {
            let folder = first.replace('_', "-");
            all.iter().find(|c| c.folder == folder)
        });
        let target = match (krate.absolute(module, path), other) {
            (Some(path), _) => Some((krate, path)),
            (None, Some(other)) => Some((other, path[1..].to_vec())),
            _ => None,
        };
        let Some((target, path_there)) = target else {
            return;
        };
        if let Some(there) = target.find(&path_there, 8) {
            if target.folder != krate.folder || there != *module {
                let name = path.last().cloned().unwrap_or_default();
                found.push((target.folder.clone(), there, (line, name)));
            }
        }
    };
    for import in file.imports.values().filter(|import| !import.is_public) {
        add(&import.path, import.line);
    }
    let tokens = &file.tokens;
    for (i, token) in tokens.iter().enumerate() {
        if !token.is_word() || i > 0 && matches!(at(tokens, i - 1), "::" | "." | "mod") {
            continue;
        }
        let mut path = vec![token.text.clone()];
        let mut end = i + 1;
        while at(tokens, end) == "::" && tokens.get(end + 1).is_some_and(Token::is_word) {
            path.push(at(tokens, end + 1).to_string());
            end += 2;
        }
        if let Some(import) = file.imports.get(&token.text) {
            path.splice(..1, import.path.iter().cloned());
        } else if path.len() == 1 {
            continue;
        }
        add(&path, token.line);
    }
    let here = |module: &Module, place| (krate.folder.clone(), module.clone(), place);
    found.extend(
        method_calls(krate, module)
            .into_iter()
            .map(|(m, place)| here(&m, place)),
    );
    found
}

/// Calls of methods that another file adds to a type which this file knows.
fn method_calls(krate: &Crate, module: &Module) -> Vec<(Module, Place)> {
    let file = &krate.files[module];
    let is_ours = |name: &String| file.methods.values().any(|ours| ours.contains(name));
    let mut found = Vec::new();
    for (there, other) in krate.files.iter().filter(|(there, _)| *there != module) {
        for (owner, names) in &other.methods {
            let import = file.imports.get(owner);
            let is_known = import.is_some_and(|i| krate.absolute(module, &i.path).is_some());
            if !is_known && !file.methods.contains_key(owner) {
                continue;
            }
            for name in names.iter().filter(|name| !is_ours(name)) {
                let call = file.tokens.windows(3).find(|t| {
                    let on_type = t[0].is("::") || t[0].is(".");
                    on_type && t[1].is(name) && (t[2].is("(") || t[2].is("::"))
                });
                if let Some(call) = call {
                    found.push((there.clone(), (call[1].line, format!("{owner}::{name}"))));
                }
            }
        }
    }
    found
}

fn child(module: &[String], name: &str) -> Module {
    [module, &[name.to_string()]].concat()
}

fn module_of(file: &Path) -> Module {
    let path: PathBuf = file.with_extension("");
    let mut module: Module = path
        .iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    let last = module.last().map(String::as_str);
    if last == Some("mod") || module.len() == 1 && matches!(last, Some("lib" | "main")) {
        module.pop();
    }
    module
}

#[cfg(test)]
mod tests {
    use super::*;

    fn krate(files: &[(&str, &str)]) -> Crate {
        let files = files.iter().map(|(path, source)| {
            let (file, _) = File::read(source);
            (module_of(Path::new(path)), file)
        });
        Crate {
            folder: "skymux-test".to_string(),
            files: files.collect(),
        }
    }

    fn used_by(krate: &Crate, module: &str) -> BTreeSet<String> {
        let module = module.split('/').map(str::to_string).collect();
        let found = uses(&[], krate, &module);
        found.into_iter().map(|(_, m, _)| m.join("/")).collect()
    }

    #[test]
    fn uses_are_followed_through_what_a_folder_passes_on() {
        let krate = krate(&[
            ("lib.rs", "mod pool; mod top;"),
            (
                "pool/mod.rs",
                "mod io; mod state; pub(crate) use state::{Pool, Shared as S};",
            ),
            (
                "pool/io.rs",
                "use super::S; // crate::top::no\nimpl Pool { fn run(&self) {} }",
            ),
            (
                "pool/state.rs",
                "pub struct Pool; #[cfg(test)] mod tests { use crate::top::T; }",
            ),
            (
                "top.rs",
                "use crate::pool::Pool; fn go(p: Pool) { p.run(); \"crate::none\"; }",
            ),
        ]);
        assert_eq!(used_by(&krate, "pool"), BTreeSet::new());
        assert_eq!(
            used_by(&krate, "pool/io"),
            ["pool/state".to_string()].into()
        );
        assert_eq!(used_by(&krate, "pool/state"), BTreeSet::new());
        let top = ["pool/io".to_string(), "pool/state".to_string()];
        assert_eq!(used_by(&krate, "top"), top.into());
    }
}
