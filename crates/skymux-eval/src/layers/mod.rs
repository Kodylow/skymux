//! Checks that code uses only layers below its own, and draws the layers.
//!
//! `.config/layers.json` names the layers from the bottom up. A crate may use only crates in lower
//! layers. Inside a crate or an app, a file may use only the modules or folders listed before its
//! own, and no two files may use each other, directly or in a circle.
//!
//! When the check fails, move the code to the layer it belongs to, not the entry to suit the code.

mod apps;
mod files;
mod graph;
mod page;
mod rust;
mod tokens;

pub use graph::Graph;

use anyhow::{bail, Result};
use std::path::Path;

/// Check the repository in the current folder, and write the graph to `out` as a web page.
pub fn run(out: Option<&Path>) -> Result<()> {
    let graph = Graph::read(Path::new("."))?;
    if let Some(out) = out {
        std::fs::write(out, page::draw(&graph)?)?;
        println!("Drew the layers in {}", out.display());
    }
    if !graph.problems.is_empty() {
        bail!("{}", graph.problems.join("\n"));
    }
    println!("{} files use only what is below them", graph.file_count());
    Ok(())
}
