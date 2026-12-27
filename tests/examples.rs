//! The cloud-init examples contain copies, because cloud-init cannot include files.

#![allow(clippy::unwrap_used)]

use std::fs;

const FIRST_CP_NODE: &str = "examples/cloud-init/first-cp-node.yaml";
const JOINING_NODE: &str = "examples/cloud-init/joining-node.yaml";

#[test]
fn the_examples_contain_the_current_service() {
    assert_contains_copy(FIRST_CP_NODE, "deploy/proreus.service");
    assert_contains_copy(JOINING_NODE, "deploy/proreus.service");
}

#[test]
fn the_example_for_the_first_cp_node_contains_the_current_permissions() {
    assert_contains_copy(FIRST_CP_NODE, "deploy/rbac.yaml");
}

fn assert_contains_copy(example: &str, file: &str) {
    let copy = indent(&fs::read_to_string(file).unwrap());
    let example_content = fs::read_to_string(example).unwrap();
    assert!(
        example_content.contains(&format!("content: |\n{copy}")),
        "{example} does not contain the current {file}"
    );
}

/// As the content of a file in `write_files`.
fn indent(content: &str) -> String {
    let lines = content.lines().map(|line| match line {
        "" => "\n".to_owned(),
        line => format!("      {line}\n"),
    });
    lines.collect()
}
