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
