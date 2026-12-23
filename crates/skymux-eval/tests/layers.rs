use skymux_eval::layers::Graph;
use std::path::Path;

#[test]
fn nothing_uses_a_layer_above_its_own() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let problems = Graph::read(&root).unwrap().problems;
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}
