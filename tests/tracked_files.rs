//! What git tracks (mf-l187): build output never. A tracked target-b5a/ (1.2 GB, d5065c9) went into
//! every CI job's checkout and payload until it was untracked.

use std::path::Path;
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

/// mf-j9wr: GitHub refuses files over 100 MB, and the 126 MB dolt binary kept microforge off it.
/// Other branches still carry it; nothing brings it (or anything like it) back unnoticed.
const MAX_TRACKED_BYTES: u64 = 50 * 1024 * 1024;

#[test]
fn no_tracked_file_is_over_50_mb() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let out = Command::new("git").args(["-C", dir, "ls-files", "-s", "-z"]).output().expect("running git ls-files");
    if !out.status.success() {
        eprintln!("not a git checkout: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    let mut big = Vec::new();
    let mut n = 0;
    for entry in listing.split('\0').filter(|e| !e.is_empty()) {
        let (meta, path) = entry.split_once('\t').expect("ls-files -s: mode oid stage\\tpath");
        n += 1;
        // The checkout's file (what CI and a push carry) and, where the object is here, the blob.
        let on_disk = std::fs::symlink_metadata(Path::new(dir).join(path)).map(|m| m.len()).unwrap_or(0);
        let oid = meta.split_whitespace().nth(1).unwrap_or("");
        let blob = Command::new("git")
            .args(["-C", dir, "cat-file", "-s", oid])
            .env("GIT_NO_LAZY_FETCH", "1")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
            .unwrap_or(0);
        let size = on_disk.max(blob);
        if size > MAX_TRACKED_BYTES {
            big.push(format!("{path} ({} MB)", size / 1_000_000));
        }
    }
    assert!(n > 0, "git ls-files listed nothing");
    assert!(big.is_empty(), "tracked files over 50 MB (GitHub refuses over 100 MB; fetch them as a package instead, as dolt is): {big:?}");
}
