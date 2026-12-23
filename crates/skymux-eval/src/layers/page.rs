//! Draws the layers as one web page.

use super::graph::Graph;
use anyhow::Result;

/// The page, which holds the graph and needs nothing else.
pub fn draw(graph: &Graph) -> Result<String> {
    // `</script>` in a name would end the data early.
    let data = serde_json::to_string(graph)?.replace('<', "\\u003c");
    Ok(include_str!("page.html").replace("/*GRAPH*/", &data))
}
