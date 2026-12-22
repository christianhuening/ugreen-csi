//! The program that is shipped can start itself as the helper process that writes back and unmounts.

use std::io;
use std::path::Path;
use std::process::{Command, Output};

use ugreen_csi::node::helper;

fn run_helper(task: &str, path: &Path) -> io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_ugreen-csi"))
        .args([helper::SUBCOMMAND, task])
        .arg(path)
        .output()
}

#[test]
fn sync_refuses_a_directory_without_a_mount() {
    let directory = tempfile::tempdir().unwrap();
    let output = run_helper("sync", directory.path()).unwrap();
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("nothing is mounted there"), "{message}");
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn unmount_has_nothing_to_do_without_a_mount() {
    let directory = tempfile::tempdir().unwrap();
    let output = run_helper("unmount", directory.path()).unwrap();
    assert!(output.status.success(), "{output:?}");
}
