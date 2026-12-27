//! The examples for cloud-init and Cluster API contain copies, because these
//! cannot include files.

#![allow(clippy::unwrap_used)]

use std::fs;

const FIRST_CP_NODE: &str = "examples/cloud-init/first-cp-node.yaml";
const JOINING_NODE: &str = "examples/cloud-init/joining-node.yaml";
const CLUSTER_API: &str = "examples/cluster-api/cluster.yaml";

const INDENTATION_IN_CLOUD_INIT: usize = 6;
const INDENTATION_IN_CP_NODES: usize = 10;
const INDENTATION_IN_WORKERS: usize = 12;

#[test]
fn the_examples_contain_the_current_service() {
    for (example, indentation) in [
        (FIRST_CP_NODE, INDENTATION_IN_CLOUD_INIT),
        (JOINING_NODE, INDENTATION_IN_CLOUD_INIT),
        (CLUSTER_API, INDENTATION_IN_CP_NODES),
        (CLUSTER_API, INDENTATION_IN_WORKERS),
    ] {
        assert_contains_copy(example, "deploy/proreus.service", indentation);
    }
}

#[test]
fn the_examples_for_cp_nodes_contain_the_current_permissions() {
    assert_contains_copy(FIRST_CP_NODE, "deploy/rbac.yaml", INDENTATION_IN_CLOUD_INIT);
    assert_contains_copy(CLUSTER_API, "deploy/rbac.yaml", INDENTATION_IN_CP_NODES);
}

#[test]
fn cp_nodes_and_workers_install_proreus_in_the_same_way() {
    let example = fs::read_to_string(CLUSTER_API).unwrap();
    let scripts: Vec<String> = example
        .split("- path: ")
        .filter(|file| file.starts_with("/usr/local/sbin/install-proreus"))
        .map(|file| {
            let script = file
                .lines()
                .take_while(|line| !line.contains("# The same as"));
            script
                .map(|line| line.trim_start().to_owned() + "\n")
                .collect()
        })
        .collect();
    assert_eq!(scripts.len(), 2);
    assert_eq!(scripts[0], scripts[1]);
}

fn assert_contains_copy(example: &str, file: &str, indentation: usize) {
    let copy = indent(&fs::read_to_string(file).unwrap(), indentation);
    let example_content = fs::read_to_string(example).unwrap();
    assert!(
        example_content.contains(&format!("content: |\n{copy}")),
        "{example} does not contain the current {file}, indented by {indentation}"
    );
}

fn indent(content: &str, indentation: usize) -> String {
    let lines = content.lines().map(|line| match line {
        "" => "\n".to_owned(),
        line => format!("{:indentation$}{line}\n", ""),
    });
    lines.collect()
}
