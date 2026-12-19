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
fn the_deploy_room_preflight_handles_no_room_and_room() {
    // mf-8o9.4: deploy.sh probes for room; on no room it turns CI's drain on, waits for the probe
    // to pass, then deploys and turns the drain off however it ends. The fakes cover git, sg,
    // systemctl, curl and mf; deploy.sh's own shell and jq run as shipped.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("deploy/wicket/test-deploy-room.sh");
    let out = Command::new("sh").arg(&script).output().expect("run deploy room preflight test");
    assert!(
        out.status.success(),
        "{} failed ({})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        script.display(),
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no room turns CI's drain on"), "{stdout}");
    assert!(stdout.contains("no retry-timer or deferral wording"), "{stdout}");
}

#[test]
fn beads_start_makes_no_git_or_dolt_push() {
    // mf-8i1.2: beads-start no longer clones, pulls or pushes mf's git refs; the background loop
    // only reclaims stale claims. Runs it with fake dolt/git/curl and a fast sleep so the loop
    // runs, and checks a missing database still fails loudly without touching git or dolt.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("deploy/wicket/beads/test-no-push.sh");
    let out = Command::new("sh").arg(&script).output().expect("run beads-start no-push test");
    assert!(
        out.status.success(),
        "{} failed ({})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        script.display(),
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("beads-start invoked no git"), "{stdout}");
    assert!(stdout.contains("beads-start made no dolt clone/pull/push/commit"), "{stdout}");
    assert!(stdout.contains("missing database made no git or dolt push/pull/clone"), "{stdout}");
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
