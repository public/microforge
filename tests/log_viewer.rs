//! The CI page's log viewer (mf-ypd7): its parser's own tests run in node.

use std::process::Command;

#[test]
fn the_log_parser_reads_a_log_as_a_terminal_does() {
    if Command::new("node").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        eprintln!("SKIP: no node here: the log parser's tests are skipped");
        return;
    }
    let out = Command::new("node").arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/log_parser_test.js")).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}
