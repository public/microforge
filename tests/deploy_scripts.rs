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
    // mf-0g0l: start it as a merge queue job does, so its own run() must clear the candidate env
    // for the non-candidate cases instead of inheriting it and rerunning.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("deploy/test-ci-tests.sh");
    let out = Command::new("sh")
        .arg(&script)
        .env("MF_QUEUE_CANDIDATE", "1")
        .env("MF_REF", "refs/heads/agent/x")
        .env("MF_BISECT", "1")
        .env("MF_PRIOR_FAILURES", "/nonexistent")
        .output()
        .expect("run ci-tests.sh test");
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
    // mf-j9wr: dolt is DOLT, else the one on PATH, and it must be the binary dolt.lock pins (a
    // wrong one fails, always). The repo carries none, and our CI image has none yet: with no dolt
    // at all the round trip did not run, and says so in a SKIP line (shown on success too:
    // .config/nextest.toml). MF_REQUIRE_DOLT=1 (the GitHub job's, which fetches dolt with
    // fetch-dolt.sh --github) makes that a failure.
    let which = Command::new("sh").args(["-c", "command -v dolt"]).output().unwrap();
    let real = match std::env::var("DOLT") {
        Ok(d) if !d.is_empty() => d,
        _ if which.status.success() => String::from_utf8_lossy(&which.stdout).trim().to_string(),
        _ => {
            let why = "no dolt (DOLT unset, none on PATH): the Beads dump/restore round trip did NOT run; deploy/wicket/beads/fetch-dolt.sh -o <path> fetches the dolt dolt.lock pins (from mf, or --github), then set DOLT=<path>";
            if std::env::var("MF_REQUIRE_DOLT").is_ok_and(|v| !v.is_empty() && v != "0") {
                panic!("MF_REQUIRE_DOLT is set and {why}");
            }
            eprintln!("SKIP: the_beads_dump_and_restore_round_trip_works: {why}. MF_REQUIRE_DOLT=1 makes this a failure.");
            return;
        }
    };
    let check = Command::new("sh").arg(root.join("deploy/wicket/beads/fetch-dolt.sh")).args(["--check", &real]).output().unwrap();
    assert!(
        check.status.success(),
        "the dolt this test would run ({real}) is not the one dolt.lock pins:\n{}",
        String::from_utf8_lossy(&check.stderr)
    );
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

/// sha256 of some bytes, as fetch-dolt.sh and dolt.lock write it.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn dolt_lock_pins_both_architectures_and_the_ci_image_agrees() {
    // mf-j9wr: the repo names dolt's version and one sha256 per architecture the Beads deploy and
    // CI fetch it by. The amd64 one is the binary the repo carried (program/dolt until mf-j9wr),
    // and the CI image installs that same version at that same sha256.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock = std::fs::read_to_string(root.join("deploy/wicket/beads/dolt.lock")).unwrap();
    let field = |key: &str, arch: Option<&str>| -> Vec<String> {
        lock.lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .filter(|w| w.first() == Some(&key) && arch.is_none_or(|a| w.get(1) == Some(&a)))
            .map(|w| w.last().unwrap().to_string())
            .collect()
    };
    let version = field("version", None);
    assert_eq!(version.len(), 1, "dolt.lock names one version: {lock}");
    let hex = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    for arch in ["amd64", "arm64"] {
        let sha = field("sha256", Some(arch));
        assert!(sha.len() == 1 && hex(&sha[0]), "dolt.lock pins one sha256 for linux-{arch}: {sha:?}");
    }
    assert_eq!(field("sha256", Some("amd64"))[0], "1a2860c712b6f82ec631a3fa3a6d4f50d630e99ee4399b5862d8ba466acb2a36", "the binary the repo carried");
    let dockerfile = std::fs::read_to_string(root.join("deploy/wicket/ci-image/Dockerfile")).unwrap();
    assert!(dockerfile.contains(&format!("ARG DOLT_VERSION={}\n", version[0])), "the CI image's dolt is dolt.lock's version");
    assert!(dockerfile.contains(&format!("ARG DOLT_SHA256={}\n", field("sha256", Some("amd64"))[0])), "the CI image's dolt is dolt.lock's amd64 sha256");
}

#[test]
fn fetch_dolt_takes_only_the_pinned_sha256_from_every_source() {
    // mf-j9wr: the Beads deploy (build.sh) and anyone restoring get dolt through fetch-dolt.sh, from
    // mf's package, GitHub's release or a file; whichever it is, a binary whose sha256 isn't
    // dolt.lock's is refused loudly and nothing is written. Fake mf and curl stand in for the
    // network; a lock of the test's own pins the fake binary.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("deploy/wicket/beads/fetch-dolt.sh");
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    let good = b"#!/bin/sh\necho dolt version 9.9.9\n";
    std::fs::write(d.join("good"), good).unwrap();
    std::fs::write(d.join("bad"), b"#!/bin/sh\necho not dolt\n").unwrap();
    let lock = d.join("dolt.lock");
    std::fs::write(&lock, format!("version 9.9.9\nsha256 amd64 {}\nsha256 arm64 {}\n", sha256_hex(good), sha256_hex(b"other"))).unwrap();
    // A release tarball for each, as dolthub lays it out.
    for (name, file) in [("good", "good"), ("bad", "bad")] {
        let tree = d.join(format!("tar-{name}/dolt-linux-amd64/bin"));
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::copy(d.join(file), tree.join("dolt")).unwrap();
        let st = Command::new("tar").arg("-czf").arg(d.join(format!("{name}.tar.gz"))).arg("-C").arg(d.join(format!("tar-{name}"))).arg("dolt-linux-amd64").status().unwrap();
        assert!(st.success());
    }
    // fake mf: records its arguments and writes $SERVE to -o; fake curl the same for $SERVE_TAR.
    let bin = d.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("mf"), format!("#!/bin/sh\necho \"$*\" >> '{}'\nwhile [ $# -gt 1 ]; do [ \"$1\" = -o ] && cp \"$SERVE\" \"$2\"; shift; done\n", d.join("mf-args").display())).unwrap();
    std::fs::write(bin.join("curl"), format!("#!/bin/sh\necho \"$*\" >> '{}'\nwhile [ $# -gt 1 ]; do [ \"$1\" = -o ] && cp \"$SERVE_TAR\" \"$2\"; shift; done\n", d.join("curl-args").display())).unwrap();
    assert!(Command::new("chmod").arg("755").arg(bin.join("mf")).arg(bin.join("curl")).status().unwrap().success());
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let run = |args: &[&str], serve: &str| {
        Command::new("sh")
            .arg(&script)
            .args(["--arch", "amd64"])
            .args(args)
            .env("DOLT_LOCK", &lock)
            .env("PATH", &path)
            .env("SERVE", d.join(serve))
            .env("SERVE_TAR", d.join(format!("{serve}.tar.gz")))
            .output()
            .unwrap()
    };
    let out = |name: &str| d.join("out").join(name);
    for (how, args) in [("a file", vec!["--from", d.join("bad").to_str().unwrap()]), ("mf", vec!["--mf"]), ("GitHub", vec!["--github"])] {
        let target = out(&format!("bad-{}", how.replace(' ', "-")));
        let mut a = args.clone();
        a.extend(["-o", target.to_str().unwrap()]);
        let o = run(&a, "bad");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "a wrong sha256 from {how} was taken");
        assert!(err.contains("WRONG SHA256 for dolt 9.9.9 linux-amd64"), "{how}: {err}");
        assert!(!target.exists(), "{how}: a refused dolt was written");
        let left: Vec<_> = std::fs::read_dir(d.join("out")).unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().starts_with(".fetch-dolt")).collect();
        assert!(left.is_empty(), "{how}: left {left:?}");
        let target = out(&format!("good-{}", how.replace(' ', "-")));
        let mut a = args.clone();
        if how == "a file" {
            a[1] = d.join("good").to_str().unwrap().to_string().leak();
        }
        a.extend(["-o", target.to_str().unwrap()]);
        let o = run(&a, "good");
        assert!(o.status.success(), "{how}: {}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(std::fs::read(&target).unwrap(), good, "{how}");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755, "{how}");
    }
    let mf_args = std::fs::read_to_string(d.join("mf-args")).unwrap();
    assert!(mf_args.lines().all(|l| l.starts_with("package download -R microforge dolt 9.9.9 dolt-linux-amd64 -o ")), "{mf_args}");
    let curl_args = std::fs::read_to_string(d.join("curl-args")).unwrap();
    assert!(curl_args.lines().all(|l| l.contains("https://github.com/dolthub/dolt/releases/download/v9.9.9/dolt-linux-amd64.tar.gz")), "{curl_args}");
    // --check: the restore's and the round trip's check of a dolt already there.
    assert!(run(&["--check", d.join("good").to_str().unwrap()], "good").status.success());
    let o = run(&["--check", d.join("bad").to_str().unwrap()], "good");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("WRONG SHA256"));
    // The other architecture's pin is its own: the amd64 binary is refused as arm64.
    let o = Command::new("sh").arg(&script).args(["--arch", "arm64", "--check"]).arg(d.join("good")).env("DOLT_LOCK", &lock).output().unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("linux-arm64"));
    // A lock with no sha256 for the architecture refuses before fetching anything.
    std::fs::write(&lock, "version 9.9.9\nsha256 amd64 PENDING\n").unwrap();
    let o = run(&["--mf", "-o", out("pending").to_str().unwrap()], "good");
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("pins no sha256 for linux-amd64"));
    assert!(!out("pending").exists());
}

#[test]
fn the_beads_build_takes_dolt_through_fetch_dolt() {
    // mf-j9wr: build.sh no longer copies whatever dolt it is given into program/: it goes through
    // fetch-dolt.sh (the mf package by default), so a wrong sha256 stops the Beads deploy.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let build = std::fs::read_to_string(root.join("deploy/wicket/beads/build.sh")).unwrap();
    assert!(!build.contains("install -m 0755 \"$dolt\""), "build.sh copies dolt unchecked");
    assert!(build.contains("\"$here/fetch-dolt.sh\" ${DOLT_ARCH:+--arch \"$DOLT_ARCH\"} --mf -o \"$here/program/dolt\""), "build.sh fetches the mf package");
    assert!(build.contains("--from \"$1\" -o \"$here/program/dolt\""), "a given dolt is checked too");
}

#[test]
fn the_third_party_notices_are_current_and_in_the_binary() {
    // mf-7eky: the crates section is generated from Cargo.lock's normal dependencies and the
    // registry licence files; the binary carries the notices so a copy without the repository
    // still has them via `mf license`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = std::process::Command::new("python3")
        .arg(root.join("scripts/third-party-notices.py"))
        .arg("--check")
        .current_dir(root)
        .output()
        .expect("run the notices generator");
    assert!(
        out.status.success(),
        "third-party notices are stale:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mf"))
        .arg("license")
        .output()
        .expect("run mf license");
    assert!(out.status.success(), "mf license failed: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Copyright (c) 2026 Alex Stapleton"), "mf license prints the MIT licence");
    assert!(text.contains("# Third-party notices"), "mf license prints THIRD-PARTY-NOTICES.md");
    assert!(text.contains("| `webpki-roots` | 1.0.12 | `CDLA-Permissive-2.0` |"), "the chosen crate licences are in the binary");
    assert!(text.contains("Copyright (c) 2003-2008 Yuta Mori All Rights Reserved."), "zstd-sys's divsufsort MIT notice is in the binary");
    assert!(text.contains("Copyright (c) The Rust Project Developers"), "the Rust standard library notice is in the binary");
}
