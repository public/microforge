//! Shell checks shipped with the deploy scripts. They use only sh and git, and run here so a broken
//! advisory-database pin can't rot outside CI.

use std::path::Path;
use std::process::Command;

#[test]
fn the_ci_image_advisory_database_pin_check_passes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("deploy/wicket/ci-image/test-advisory-db-pin.sh");
    let out = Command::new("sh").arg(&script).output().expect("run advisory database pin check");
    assert!(
        out.status.success(),
        "{} failed ({})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        script.display(),
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn the_beads_dump_and_restore_round_trip_works() {
    // mf-8i1.1: a live Dolt database goes through dolt dump, gzip, and restore-beads.sh into a
    // fresh Dolt server (and bd serve where bd is installed), checking the issue count and one
    // issue's comments. The script starts only its own local servers, never the live Beads one.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("deploy/wicket/beads/test-restore.sh");
    let out = Command::new("sh").arg(&script).output().expect("run Beads dump restore test");
    assert!(
        out.status.success(),
        "{} failed ({})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        script.display(),
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("dump and restore round trip checked: 2 issues"), "{stdout}");
}
