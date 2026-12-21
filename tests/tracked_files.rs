//! What git tracks (mf-l187): build output never. A tracked target-b5a/ (1.2 GB, d5065c9) went into
//! every CI job's checkout and payload until it was untracked.

use std::process::Command;

#[test]
fn no_build_output_is_tracked() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let out = Command::new("git").args(["-C", dir, "ls-files", "-z"]).output().expect("running git ls-files");
    if !out.status.success() {
        // A source tree that isn't a git checkout (a packaged crate) tracks nothing.
        eprintln!("not a git checkout: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    let tracked = String::from_utf8_lossy(&out.stdout);
    let build: Vec<&str> = tracked.split('\0').filter(|p| p.split('/').next().is_some_and(|top| top == "target" || top.starts_with("target-"))).collect();
    assert!(build.is_empty(), "build output is tracked ({} files), e.g. {:?}: git rm -r --cached it", build.len(), &build[..build.len().min(5)]);
}
