//! The command line, without a cluster.

#![allow(clippy::unwrap_used)]

use std::process::{Command, Output};

fn proreus(argument: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_proreus"));
    command.arg(argument).output().unwrap()
}

#[test]
fn prints_the_version() {
    let output = proreus("--version");
    assert!(output.status.success());
    let expected = concat!("proreus ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(str::from_utf8(&output.stdout).unwrap(), expected);
}

#[test]
fn explains_the_usage() {
    let help = proreus("--help");
    assert!(help.status.success());
    let usage = str::from_utf8(&help.stdout).unwrap();
    assert!(usage.starts_with("usage: proreus"));
    for command in ["install", "uninstall", "takeover", "restore"] {
        assert!(usage.contains(&format!("\n       proreus {command} ")));
    }

    let unknown = proreus("--unknown");
    assert!(!unknown.status.success());
    assert!(unknown.stdout.is_empty());
}
