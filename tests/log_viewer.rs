//! The CI page's log viewer (mf-ypd7): its parser is packages/term-log, whose tests run in node:
//! its own cases, and a comparison with a real terminal emulator (mf-di0v). In a CI job
//! (`MF_SHA` set) missing node or a missing package is a failure; elsewhere the test is skipped.

use std::path::Path;
use std::process::{Command, Output};

/// Whether `what` can run here: false, saying why, outside CI; in CI, a failure.
fn can_run(what: std::io::Result<Output>, needs: &str) -> bool {
    let why = match what {
        Ok(o) if o.status.success() => return true,
        Ok(o) => format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
        Err(e) => e.to_string(),
    };
    assert!(std::env::var_os("MF_SHA").is_none(), "this CI job needs {needs}:\n{why}");
    eprintln!("SKIP: no {needs} here:\n{why}");
    false
}

fn node(dir: &Path, test: &str) {
    let out = Command::new("node").arg(test).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    // What it ran (cases, comparisons, the seed), for the test's own output.
    print!("{}", String::from_utf8_lossy(&out.stdout));
}

fn package() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/packages/term-log"))
}

#[test]
fn the_log_parser_reads_a_log_as_a_terminal_does() {
    if can_run(Command::new("node").arg("--version").output(), "node") {
        node(package(), "log-parser.test.js");
    }
}

#[test]
fn the_log_parser_agrees_with_a_terminal_emulator() {
    // Installed in a directory of its own: nothing is written in the checkout. A CI job box has no
    // network and reads the packages from the cache mf's fetch box filled from the lockfile, for the
    // jobs package.json lists.
    let dir = tempfile::tempdir().unwrap();
    for file in ["package.json", "package-lock.json", "log-parser.js", "compare.test.js"] {
        std::fs::copy(package().join(file), dir.path().join(file)).unwrap();
    }
    let install = Command::new("npm").args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"]).current_dir(dir.path()).output();
    if can_run(install, "node, npm and packages/term-log's locked packages") {
        node(dir.path(), "compare.test.js");
    }
}
