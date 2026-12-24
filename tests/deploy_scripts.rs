//! Shell checks shipped with the deploy scripts. They use only sh and git, and run here so a broken
//! advisory-database pin can't rot outside CI.

use std::path::Path;
use std::process::Command;

/// Processes still alive that reference a `test-restore.sh` temp directory, in their command line
/// or environment. bd serve's `bd db-proxy-child` daemonizes into its own session, so matching the
/// test's path catches leaks that a parent-pid check would miss.
fn leftover_beads_restore_processes() -> Vec<String> {
    let mut left = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else { return left };
    let me = std::process::id().to_string();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmd = String::from_utf8_lossy(&cmd).replace('\0', " ");
        let exe = cmd.split_whitespace().next().unwrap_or("");
        let is_bd_or_dolt = exe == "bd" || exe == "dolt" || exe.ends_with("/bd") || exe.ends_with("/dolt");
        if !is_bd_or_dolt {
            continue;
        }
        let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        let env = String::from_utf8_lossy(&env);
        if cmd.contains("beads-restore-test.") || env.contains("beads-restore-test.") {
            left.push(format!("pid {pid}: {}", cmd.trim()));
        }
    }
    left
}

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
fn ci_tests_runs_prior_failures_first_and_stops_a_failing_bisect() {
    // mf-l2is: CI's tests step runs the tests MF_PRIOR_FAILURES names first, stops a bisect
    // retest (MF_BISECT=1) whose named tests still fail, and otherwise runs the full suite; with
    // neither variable, or a missing or garbled file, it runs the suite once, as before.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("deploy/test-ci-tests.sh");
    let out = Command::new("sh").arg(&script).output().expect("run ci-tests.sh test");
    assert!(
        out.status.success(),
        "{} failed ({})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        script.display(),
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ok   bisect, still failing: stops after the first pass"), "{stdout}");
    assert!(stdout.contains("ok   garbled file: one full run"), "{stdout}");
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
    // mf-9ycu: nothing is stopped during wicket's hourly store collection, with the drain kept leased.
    assert!(stdout.contains("ok   mf is deployed after the window"), "{stdout}");
    assert!(stdout.contains("ok   CI's drain lease is renewed while it waits for the window"), "{stdout}");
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
    // mf-bl5f: dolt reaches out from no box of ours. Started without DOLT_DISABLE_VERSION_CHECKS
    // or DOLT_DISABLE_EVENT_FLUSH, test-restore.sh runs every dolt (its own, beads-dump's and
    // restore-beads.sh's) with both set and metrics.disabled true in its global config: each run
    // goes through a wrapper that records what it saw (its config runs, which set it, aside).
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let which = Command::new("sh").args(["-c", "command -v dolt"]).output().unwrap();
    let real = match std::env::var("DOLT") {
        Ok(d) if !d.is_empty() => d,
        _ if which.status.success() => String::from_utf8_lossy(&which.stdout).trim().to_string(),
        _ => root.join("deploy/wicket/beads/program/dolt").display().to_string(),
    };
    let t = tempfile::tempdir().unwrap();
    let seen = t.path().join("seen");
    let wrapper = t.path().join("dolt");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n[ \"$1\" = config ] || printf '%s %s %s\\n' \"${{DOLT_DISABLE_VERSION_CHECKS-unset}}\" \"${{DOLT_DISABLE_EVENT_FLUSH-unset}}\" \"$('{real}' config --global --get metrics.disabled 2>/dev/null || echo unset)\" >> '{}'\nexec '{real}' \"$@\"\n",
            seen.display()
        ),
    )
    .unwrap();
    assert!(Command::new("chmod").arg("755").arg(&wrapper).status().unwrap().success());
    let script = root.join("deploy/wicket/beads/test-restore.sh");
    let out = Command::new("sh").arg(&script).env("DOLT", &wrapper).env_remove("DOLT_DISABLE_VERSION_CHECKS").env_remove("DOLT_DISABLE_EVENT_FLUSH").output().expect("run Beads dump restore test");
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
    let runs = std::fs::read_to_string(&seen).unwrap();
    assert!(runs.lines().count() >= 3, "test-restore ran dolt through the wrapper: {runs:?}");
    assert!(runs.lines().all(|v| v == "1 1 true"), "a dolt run without DOLT_DISABLE_VERSION_CHECKS=1, DOLT_DISABLE_EVENT_FLUSH=1 and metrics.disabled true: {runs:?}");
    let leftover = leftover_beads_restore_processes();
    assert!(
        leftover.is_empty(),
        "test-restore.sh left bd/dolt processes behind:\n{}",
        leftover.join("\n"),
    );
}

#[test]
fn the_ci_image_and_the_beads_scripts_keep_dolt_from_reaching_out() {
    // mf-bl5f: dolt reaches out from no box of ours (wicket denies it): no check for its latest
    // release, no usage events, no metrics. The CI image sets both variables; the Beads server's,
    // dump's and restore's scripts export them and set metrics.disabled (test-restore.sh's runs
    // are checked by the round trip above).
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dockerfile = std::fs::read_to_string(root.join("deploy/wicket/ci-image/Dockerfile")).unwrap();
    assert!(dockerfile.lines().any(|l| l.trim_start().starts_with("DOLT_DISABLE_VERSION_CHECKS=1 DOLT_DISABLE_EVENT_FLUSH=1 ")), "the CI image's ENV sets both");
    for f in ["deploy/wicket/beads/program/beads-start", "deploy/wicket/beads/program/beads-dump", "deploy/restore-beads.sh", "deploy/wicket/beads/test-restore.sh"] {
        let text = std::fs::read_to_string(root.join(f)).unwrap();
        assert!(text.lines().any(|l| l == "export DOLT_DISABLE_VERSION_CHECKS=1 DOLT_DISABLE_EVENT_FLUSH=1"), "{f} exports both");
        assert!(text.contains("config --global --add metrics.disabled true"), "{f} sets metrics.disabled");
    }
}

#[test]
fn beads_manifest_names_oval_and_serves_every_database_it_lists() {
    // mf-8zc: oval's Beads database is served like pen's and ducat's. Every --db needs its own
    // --serve port and --project-id for bd serve and the HTTPS front, its dump-upload path in
    // the zone's reach, and its name in the docs (pen once lacked --serve and the front said 404).
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let raw = std::fs::read_to_string(root.join("deploy/wicket/beads/beads.yaml")).unwrap();
    let doc: serde_yaml::Value = serde_yaml::from_str(&raw).unwrap();
    let cmd: Vec<String> = doc
        .get("program")
        .and_then(|p| p.get("command"))
        .and_then(|c| c.as_sequence())
        .expect("beads.yaml has program.command")
        .iter()
        .map(|v| {
            if let Some(s) = v.as_str() {
                s.to_string()
            } else if let Some(n) = v.as_i64() {
                n.to_string()
            } else {
                panic!("program.command entries are strings or numbers: {v:?}")
            }
        })
        .collect();
    let mut dbs = Vec::new();
    let mut serves = std::collections::BTreeMap::new();
    let mut project_ids = std::collections::BTreeMap::new();
    let mut i = 0;
    while i < cmd.len() {
        match cmd[i].as_str() {
            "--db" => {
                dbs.push(cmd[i + 1].clone());
                i += 2;
            }
            "--serve" => {
                let (db, port) = cmd[i + 1].split_once('=').expect("--serve <db>=<port>");
                serves.insert(db.to_string(), port.to_string());
                i += 2;
            }
            "--project-id" => {
                let (db, id) = cmd[i + 1].split_once('=').expect("--project-id <db>=<id>");
                project_ids.insert(db.to_string(), id.to_string());
                i += 2;
            }
            _ => i += 1,
        }
    }
    let zone = doc.get("zone").expect("beads.yaml has a zone");
    let mut paths = Vec::new();
    for rule in zone.get("reach").and_then(|r| r.as_sequence()).expect("zone.reach is a list") {
        if let Some(ps) = rule.get("paths").and_then(|p| p.as_sequence()) {
            paths.extend(ps.iter().map(|p| p.as_str().expect("paths are strings").to_string()));
        }
    }
    let accept: Vec<String> = zone
        .get("accept_from")
        .and_then(|a| a.as_sequence())
        .expect("zone.accept_from is a list")
        .iter()
        .map(|a| a.as_str().expect("accept_from entries are strings").to_string())
        .collect();
    let readme = std::fs::read_to_string(root.join("deploy/wicket/beads/README.md")).unwrap();
    let restore = std::fs::read_to_string(root.join("deploy/RESTORE.md")).unwrap();
    let names = |text: &str, name: &str| text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').any(|w| w == name);
    for db in &dbs {
        assert!(serves.contains_key(db), "{db}: --db without --serve (the HTTPS front would 404)");
        assert!(project_ids.contains_key(db), "{db}: --db without --project-id");
        assert!(paths.iter().any(|p| p == &format!("/git/{db}.git/**")), "{db}: no /git/{db}.git/** in zone.reach");
        assert!(paths.iter().any(|p| p == &format!("/api/repos/{db}/beads-dump")), "{db}: no dump path in zone.reach");
        assert!(names(&readme, db), "deploy/wicket/beads/README.md does not name {db}");
        assert!(names(&restore, db), "deploy/RESTORE.md does not name {db}");
        let port = serves.get(db).unwrap();
        assert!(restore.contains(&format!("--serve {db}={port}")), "deploy/RESTORE.md's restore example lacks --serve {db}={port}");
    }
    assert!(dbs.iter().any(|d| d == "oval"), "oval is one of the Beads databases");
    assert_eq!(serves.get("oval").map(String::as_str), Some("8096"), "oval's bd serve port");
    assert_eq!(project_ids.get("oval").map(String::as_str), Some("c44995c4-2d3f-46b3-bade-1c70dfa48dee"), "oval's project id");
    assert!(accept.iter().any(|a| a == "oval-coordinator"), "the Beads zone accepts oval-coordinator's boxes");
}
