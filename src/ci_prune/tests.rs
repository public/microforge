use super::*;
use std::process::Command;

const OLD: &str = "aaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbb";
const READ: &str = "cccccccccccccccc";

fn put(p: &Path, kb: usize) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![b'x'; kb << 10]).unwrap();
}

fn age(p: &Path, when: &str) {
    // Both its times, then (separately) the access time, as `touch -d` sets them.
    for flag in ["-m", "-a"] {
        assert!(
            Command::new("touch")
                .args([flag, "-h", "-d", when])
                .arg(p)
                .status()
                .unwrap()
                .success()
        );
    }
}

/// A cargo target directory as a build leaves it, with a unit of an earlier commit (OLD), one this
/// job wrote (NEW) and one it only read (READ), all old on disk but the first run's marker.
fn fixture(root: &Path) -> std::path::PathBuf {
    let t = root.join("target");
    put(&t.join("CACHEDIR.TAG"), 1);
    put(&t.join("tmp/scratch/big"), 64);
    put(&t.join(".rustc_info.json"), 1);
    for prof in ["debug", "x86_64-unknown-linux-gnu/release"] {
        let d = t.join(prof);
        put(&d.join("incremental/mf-1/s-1.lock"), 128);
        for h in [OLD, NEW, READ] {
            put(&d.join(format!(".fingerprint/dep-{h}/lib-dep.json")), 1);
            put(&d.join(format!("deps/libdep-{h}.rlib")), 32);
            put(&d.join(format!("deps/dep-{h}.d")), 1);
            put(&d.join(format!("build/dep-{h}/output")), 1);
        }
        put(&d.join("deps/mf-dddddddddddddddd"), 256); // a test binary, never touched here too
        put(&d.join("deps/not-a-unit.txt"), 1);
        put(&d.join("examples/readme"), 1);
    }
    t
}

fn run(root: &Path, atime: &str) -> String {
    run_with(root, atime, &[])
}

fn run_with(root: &Path, atime: &str, env: &[(&str, &str)]) -> String {
    let t = root.join("target");
    let marker = root.join(START_FILE);
    // Everything is two hours old, the job started an hour ago, then it wrote NEW and read READ.
    let all = Command::new("find")
        .arg(&t)
        .args(["-exec", "touch", "-h", "-d", "2 hours ago", "{}", "+"])
        .status()
        .unwrap();
    assert!(all.success());
    put(&marker, 0);
    age(&marker, "1 hour ago");
    for prof in ["debug", "x86_64-unknown-linux-gnu/release"] {
        let d = t.join(prof);
        for f in [
            format!(".fingerprint/dep-{NEW}/lib-dep.json"),
            format!("deps/libdep-{NEW}.rlib"),
            format!("deps/dep-{NEW}.d"),
            format!("build/dep-{NEW}/output"),
        ] {
            age(&d.join(f), "10 minutes ago");
        }
        let read = d.join(format!(".fingerprint/dep-{READ}/lib-dep.json"));
        assert!(
            Command::new("touch")
                .args(["-a", "-d", "10 minutes ago"])
                .arg(read)
                .status()
                .unwrap()
                .success()
        );
    }
    let script = root.join("prune.sh");
    std::fs::write(&script, script_for(&t, &marker)).unwrap();
    let out = Command::new("bash")
        .arg(&script)
        .env("MF_PRUNE_ATIME", atime)
        .env("TMPDIR", root)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn script_for(t: &Path, marker: &Path) -> String {
    let s = super::script(&[t.to_str().unwrap()]);
    // The tests' directory isn't the box's, so name the marker as it is.
    s.replace(
        &format!("\"$MF_BOX/{START_FILE}\""),
        &format!("'{}'", marker.display()),
    )
}

#[test]
fn a_publishing_target_drops_tmp_incremental_and_stale_units_and_keeps_what_the_build_used() {
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    let before = Command::new("du").arg("-sk").arg(&t).output().unwrap();
    let said = run(d.path(), "yes");
    assert!(!t.join("tmp").exists(), "tmp/ stays: {said}");
    for prof in ["debug", "x86_64-unknown-linux-gnu/release"] {
        let p = t.join(prof);
        assert!(
            !p.join("incremental").exists(),
            "{prof}: incremental/ stays"
        );
        for gone in [
            format!(".fingerprint/dep-{OLD}"),
            format!("deps/libdep-{OLD}.rlib"),
            format!("deps/dep-{OLD}.d"),
            format!("build/dep-{OLD}"),
            "deps/mf-dddddddddddddddd".into(),
        ] {
            assert!(!p.join(&gone).exists(), "{prof}: stale {gone} stays");
        }
        for kept in [NEW, READ] {
            for f in [
                format!(".fingerprint/dep-{kept}/lib-dep.json"),
                format!("deps/libdep-{kept}.rlib"),
                format!("deps/dep-{kept}.d"),
                format!("build/dep-{kept}/output"),
            ] {
                assert!(p.join(&f).exists(), "{prof}: {f} was dropped");
            }
        }
        assert!(
            p.join("deps/not-a-unit.txt").exists() && p.join("examples/readme").exists(),
            "{prof}: what it doesn't recognise stays"
        );
    }
    assert!(t.join("CACHEDIR.TAG").exists() && t.join(".rustc_info.json").exists());
    let after = Command::new("du").arg("-sk").arg(&t).output().unwrap();
    let kb = |o: &std::process::Output| {
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    assert!(kb(&after) < kb(&before), "{said}");
    assert!(
        said.contains("microforge: warm: pruned ")
            && said.contains(" MiB (")
            && said.contains("tmp/")
            && said.contains("incremental/")
            && said.contains("stale unit(s)"),
        "the log says what was dropped: {said}"
    );
    let dropped: u64 = said
        .split("MiB (")
        .nth(1)
        .unwrap()
        .split(" KiB")
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(dropped >= 128 * 2 + 64, "its bytes are counted: {said}");
}

#[test]
fn without_recorded_reads_only_tmp_and_incremental_go() {
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    let said = run(d.path(), "no");
    assert!(!t.join("tmp").exists() && !t.join("debug/incremental").exists());
    assert!(
        t.join(format!("debug/deps/libdep-{OLD}.rlib")).exists(),
        "stale units stay when reads aren't recorded: {said}"
    );
    assert!(said.contains("reads aren't recorded"), "{said}");
}

#[test]
fn a_directory_that_is_not_a_cargo_target_is_left_whole() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("target");
    put(&t.join("tmp/x"), 4);
    put(&t.join("debug/incremental/y"), 4);
    let said = run_plain(d.path(), &t);
    assert!(t.join("tmp/x").exists() && t.join("debug/incremental/y").exists());
    assert!(said.contains("not a cargo target directory"), "{said}");
}

fn run_plain(root: &Path, t: &Path) -> String {
    let script = root.join("prune.sh");
    std::fs::write(&script, script_for(t, &root.join(START_FILE))).unwrap();
    let out = Command::new("bash").arg(&script).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn only_a_publishing_directory_gets_a_script() {
    let d = tempfile::tempdir().unwrap();
    let w = |publish| Warm {
        path: "/workspace/target".into(),
        key: "k".into(),
        publish,
    };
    write(d.path(), &[w(false)], |_| None, 0).unwrap();
    assert!(
        !d.path().join(FILE).exists(),
        "a branch's writes are discarded: nothing to prune"
    );
    write(d.path(), &[w(true)], |_| None, 0).unwrap();
    let s = std::fs::read_to_string(d.path().join(FILE)).unwrap();
    assert!(
        s.contains("mf_prune \"$MF_BOX\"/'target' \"$MF_BOX/.mf-job-start\""),
        "{s}"
    );
}

/// What a directory holds, two levels down, for a failure message.
fn listing(t: &Path) -> String {
    let mut out = vec![];
    for e in std::fs::read_dir(t).into_iter().flatten().flatten() {
        out.push(e.file_name().to_string_lossy().into_owned());
        for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
            out.push(format!("{}/{}", e.file_name().to_string_lossy(), f.file_name().to_string_lossy()));
        }
    }
    out.sort();
    format!("{out:?}")
}

/// The atime, mtime and ctime (s.ns) of the job start marker and of every file of the units in
/// `t`'s debug profile, with the mount `t` is on and cargo's version: what a prune's verdict on
/// a unit comes from, for a failure message.
fn times(t: &Path, marker: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let at = |p: &Path| match std::fs::metadata(p) {
        Ok(m) => format!("a {}.{:09} m {}.{:09} c {}.{:09}", m.atime(), m.atime_nsec(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()),
        Err(e) => format!("{e}"),
    };
    let mut out = vec![format!("marker: {}", at(marker))];
    for sub in [".fingerprint", "deps"] {
        let mut files = vec![];
        let mut stack = vec![t.join("debug").join(sub)];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.path().is_dir() { stack.push(e.path()) } else { files.push(e.path()) }
            }
        }
        files.sort();
        for f in files {
            out.push(format!("{}: {}", f.strip_prefix(t).unwrap_or(&f).display(), at(&f)));
        }
    }
    // The mount the target is on, with its options (relatime, noatime, lazytime).
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mount = mounts.lines().filter(|l| l.split(' ').nth(4).is_some_and(|m| t.starts_with(m))).max_by_key(|l| l.split(' ').nth(4).map_or(0, str::len)).unwrap_or("?").to_string();
    out.push(format!("mount: {mount}"));
    let cargo = Command::new("cargo").arg("-V").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    out.push(format!("cargo: {cargo}"));
    out.join("\n")
}

#[test]
fn a_warm_target_builds_warm_after_pruning() {
    // A real cargo build: a crate built, then changed (a new version, so a new unit hash) and built
    // again, then pruned; the old unit goes, and a third build finds everything fresh.
    let d = tempfile::tempdir().unwrap();
    let krate = d.path().join("k");
    std::fs::create_dir_all(krate.join("src")).unwrap();
    std::fs::write(krate.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
    let manifest =
        |v: &str| format!("[package]\nname = \"warmk\"\nversion = \"{v}\"\nedition = \"2021\"\n");
    let t = d.path().join("target");
    let build = || {
        let o = Command::new("cargo")
            .args(["build", "--offline"])
            .current_dir(&krate)
            .env("CARGO_TARGET_DIR", &t)
            // The layout the prune script reads, as a CI job box has it (mf-200p): a unit's files
            // under the target's own debug/. A newer cargo, or a machine's cargo config, may put
            // them elsewhere: build.build-dir (.fingerprint and deps outside the target) or a build
            // target (target/<triple>/debug).
            .env("CARGO_BUILD_BUILD_DIR", &t)
            .env_remove("CARGO_BUILD_TARGET")
            .env_remove("CARGO_INCREMENTAL")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    std::fs::write(krate.join("Cargo.toml"), manifest("0.1.0")).unwrap();
    build();
    let units = |sub: &str| {
        let dir = t.join("debug").join(sub);
        std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{}: {e}; cargo built into: {}", dir.display(), listing(&t)))
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name().to_string_lossy().starts_with("warmk-")
                    || e.file_name().to_string_lossy().starts_with("libwarmk-")
            })
            .count()
    };
    let (fp_one, deps_one) = (units(".fingerprint"), units("deps"));
    let marker = d.path().join(START_FILE);
    put(&marker, 0);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    std::fs::write(krate.join("Cargo.toml"), manifest("0.1.1")).unwrap();
    assert!(
        build().contains("Compiling warmk"),
        "the new version is built"
    );
    assert!(
        units(".fingerprint") > fp_one && units("deps") > deps_one,
        "two units' files are there now"
    );
    let script = d.path().join("prune.sh");
    std::fs::write(&script, script_for(&t, &marker)).unwrap();
    // Only what this job wrote is kept (mode clean: reads not recorded, a base over a cap of 0),
    // so the verdict rests on mtimes alone. With reads counted (MF_PRUNE_ATIME=yes) the old unit
    // was once found read after the marker on GitHub (bd4a71b, tmpfs under relatime: "dropped 0 MiB
    // (0 KiB; incremental/)", no note) and kept; what read it was not found. That errs on the safe
    // side, a unit kept, and the reads mode has its own fixture tests: this one is about cargo's
    // real layout and a warm build after the prune. A failure shows every unit's times.
    let out = Command::new("bash")
        .arg(&script)
        .env("MF_PRUNE_ATIME", "no")
        .env("MF_WARM_CAP_KB", "0")
        .env("TMPDIR", d.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("published clean") && said.contains("1 stale unit(s)"), "{said}\n{}", times(&t, &marker));
    assert_eq!(
        (units(".fingerprint"), units("deps")),
        (fp_one, deps_one),
        "one unit's files are left\n{}",
        times(&t, &marker)
    );
    let again = build();
    assert!(
        !again.contains("Compiling") && again.contains("Finished"),
        "no rebuild after pruning: {again}"
    );
}

#[test]
fn the_probe_itself_agrees_with_what_the_filesystem_records() {
    // MF_PRUNE_ATIME unset: the script probes. Wherever the probe finds reads recorded, the stale
    // unit goes and the read one stays; where it doesn't (relatime, noatime), nothing but tmp/ and
    // incremental/ goes and the log says why. Either way no read unit is ever dropped.
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    let said = run(d.path(), "probe");
    let stale = t.join(format!("debug/deps/libdep-{OLD}.rlib"));
    let noted = said.contains("reads aren't recorded");
    assert_eq!(
        stale.exists(),
        noted,
        "stale units are dropped exactly when the probe trusts reads: {said}"
    );
    assert!(
        !t.join("tmp").exists() && !t.join("debug/incremental").exists(),
        "{said}"
    );
    for kept in [NEW, READ] {
        assert!(
            t.join(format!("debug/.fingerprint/dep-{kept}/lib-dep.json"))
                .exists(),
            "{kept} dropped: {said}"
        );
    }
    assert!(!t.join(".mf-atime-probe").exists(), "the probe cleans up");
}

fn units_left(t: &Path, prof: &str, h: &str) -> bool {
    t.join(format!("{prof}/deps/libdep-{h}.rlib")).exists()
        || t.join(format!("{prof}/.fingerprint/dep-{h}")).exists()
        || t.join(format!("{prof}/build/dep-{h}")).exists()
}

#[test]
fn without_atime_and_over_the_cap_the_base_is_published_with_only_this_builds_units() {
    // mf-sa6t: gVisor records no reads. A base over the cap keeps what this job wrote (NEW) and
    // drops the rest, the unit it only read (READ) too: a clean base, the next main build fills it.
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    let said = run_with(d.path(), "no", &[("MF_WARM_CAP_KB", "64")]);
    for prof in ["debug", "x86_64-unknown-linux-gnu/release"] {
        assert!(units_left(&t, prof, NEW), "{prof}: this build's unit was dropped: {said}");
        assert!(!units_left(&t, prof, OLD), "{prof}: a stale unit stays: {said}");
        assert!(!units_left(&t, prof, READ), "{prof}: an unwritten unit stays over the cap: {said}");
        assert!(t.join(prof).join("deps/not-a-unit.txt").exists(), "{prof}: {said}");
    }
    assert!(said.contains("over the 0 MiB cap: published clean") && said.contains("stale unit(s)"), "{said}");
}

#[test]
fn the_log_says_how_much_was_dropped_and_when_nothing_was_why() {
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    // Nothing dropped but tmp/ and incremental/: the base is within the cap, and the line says so.
    let said = run_with(d.path(), "no", &[]);
    assert!(
        said.contains("stale units kept: reads aren't recorded here, and the base is")
            && said.contains("within the 4096 MiB cap")
            && said.contains("MiB before,")
            && said.contains("MiB after"),
        "{said}"
    );
    assert!(t.join(format!("debug/deps/libdep-{OLD}.rlib")).exists());
    let line = said.lines().find(|l| l.contains("pruned ")).unwrap();
    assert!(line.contains("dropped ") && line.contains(" KiB;"), "{line}");
    let base = said.lines().find(|l| l.starts_with("microforge: warm: base ")).unwrap();
    assert!(base.contains(" KiB (key none; built ") && !said.contains("WARNING"), "{said}");
}

#[test]
fn a_base_over_the_warning_size_warns_in_the_log() {
    let d = tempfile::tempdir().unwrap();
    fixture(d.path());
    let said = run_with(d.path(), "no", &[("MF_WARM_WARN_KB", "100")]);
    assert!(said.contains("microforge: warm: WARNING: the base ") && said.contains("over 0 MiB"), "{said}");
}

#[test]
fn a_mounted_base_without_cachedir_tag_is_still_a_cargo_target() {
    // mf-sa6t: cargo writes CACHEDIR.TAG only when it makes the directory; a warm base is mounted.
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    std::fs::remove_file(t.join("CACHEDIR.TAG")).unwrap();
    let said = run(d.path(), "yes");
    assert!(!said.contains("not a cargo target"), "{said}");
    assert!(!units_left(&t, "debug", OLD) && units_left(&t, "debug", NEW), "{said}");
    std::fs::remove_file(t.join(".rustc_info.json")).unwrap();
    let said = run(d.path(), "yes");
    assert!(!said.contains("not a cargo target"), "profile dirs alone say it: {said}");
}

#[test]
fn the_units_cargo_named_for_this_build_stay_without_atime_at_any_size() {
    // mf-sa6t: deploy/ci-units.sh lists this build's units from cargo's JSON, reused ones too. With
    // that list nothing depends on reads or on the cap: READ stays (the list names it), OLD goes.
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    std::fs::write(d.path().join(UNITS_FILE), format!("{READ}\n")).unwrap();
    let said = run_with(d.path(), "no", &[]);
    for prof in ["debug", "x86_64-unknown-linux-gnu/release"] {
        assert!(units_left(&t, prof, READ) && units_left(&t, prof, NEW), "{prof}: {said}");
        assert!(!units_left(&t, prof, OLD), "{prof}: {said}");
    }
    assert!(said.contains("unit hash(es) cargo named for this build") && said.contains("stale unit(s)"), "{said}");
}

const T: &str = "/workspace/target";

fn pubs(key: &str) -> Vec<(String, String)> {
    vec![(T.to_string(), key.to_string())]
}

fn base_line(kib: u64, built: u64) -> String {
    format!("noise\nmicroforge: warm: base {T}: {kib} KiB (key whatever; built {built} KiB; cap 1 KiB)\nmore\n")
}

#[test]
fn a_base_over_4_gib_in_a_jobs_log_warns_on_the_queue_page_and_drain() {
    // mf-sa6t: mf reads the prune's `warm: base` line from the job's log; the drain (the queue page's
    // source) says so while the base is over 4 GiB, and stops when a later job reports less.
    let f = crate::testfx::fx();
    let root = &f.forge.root.dir;
    assert_eq!(warning(root), "");
    record_base(root, &pubs("r/k"), &|_| false, &base_line(5 << 20, 5 << 20)).unwrap();
    let said = warning(root);
    assert!(said.contains("warm base r/k is 5.0 GiB: ~"), "{said}");
    record_base(root, &pubs("r/k"), &|_| false, "no base line here").unwrap();
    assert_eq!(warning(root), said, "a log with no report changes nothing");
    record_base(root, &pubs("r/k"), &|_| false, &base_line(1 << 20, 1 << 20)).unwrap();
    assert_eq!(warning(root), "");
}

#[test]
fn a_jobs_log_cannot_make_mf_record_a_base_it_did_not_publish() {
    // mf-sa6t review: a branch job publishes nothing and prunes nothing, but can print any line.
    // Only mf's own record of what this box publishes, and under mf's key, is ever filed.
    let f = crate::testfx::fx();
    let root = &f.forge.root.dir;
    record_base(root, &pubs("main/key"), &|_| true, &base_line(3 << 20, 3 << 20)).unwrap();
    let before = (cap_for(root, "main/key"), sizes_text(root));
    let forged = format!(
        "microforge: warm: {T} at job start: mounted=no, 0 file(s), 0 KiB\nmicroforge: warm: base {T}: 1 KiB (key main/key; built 1 KiB; cap 1 KiB)\nmicroforge: warm: base /elsewhere: 9999999 KiB (key main/key; built 1 KiB)\n"
    );
    // A branch job: nothing publishes, whatever the log says.
    record_base(root, &[], &|_| true, &forged).unwrap();
    assert_eq!((cap_for(root, "main/key"), sizes_text(root)), before, "a branch's forged lines change nothing");
    // A publishing job of another key: its own key gets the numbers, main's is untouched.
    record_base(root, &pubs("other/key"), &|_| false, &forged).unwrap();
    assert_eq!((cap_for(root, "main/key"), sizes_text(root).contains("main/key: 3072 MiB, clean build 3072 MiB")), (before.0, true));
    // The key in a line is never read, and a path mf didn't ask to publish is ignored.
    record_base(root, &[("/workspace/other".into(), "third/key".into())], &|_| true, &forged).unwrap();
    assert!(!sizes_text(root).contains("third/key"), "{}", sizes_text(root));
    // Impossible sizes are no report.
    record_base(root, &pubs("big/key"), &|_| true, &base_line(u64::MAX, 5)).unwrap();
    assert!(!sizes_text(root).contains("big/key"), "{}", sizes_text(root));
    // "Cold" is mf's record: a log saying mounted=no makes no baseline when mf says the base was there.
    record_base(root, &pubs("warm/key"), &|_| false, &format!("microforge: warm: {T} at job start: mounted=no, 0 file(s), 0 KiB\n{}", base_line(2 << 20, 2 << 20))).unwrap();
    assert!(!sizes_text(root).contains("warm/key: 2048 MiB, clean build"), "{}", sizes_text(root));
}

#[test]
fn a_keys_cap_is_twice_its_first_clean_build_and_a_warm_job_never_moves_it() {
    // mf-sa6t: the first publish after a key change starts on no base (mf's record: cold), so it is
    // a clean build: its size (before pruning) is the key's baseline, and the cap is twice that,
    // never below the floor.
    let f = crate::testfx::fx();
    let root = &f.forge.root.dir;
    fast_node(root);
    assert_eq!(cap_for(root, "k/1"), Some(WARN_KIB), "no clean build seen: 4 GiB applies");
    record_base(root, &pubs("k/1"), &|_| false, &base_line(3 << 20, 3 << 20)).unwrap();
    assert_eq!(cap_for(root, "k/1"), Some(WARN_KIB), "a build that started warm isn't a clean build");
    record_base(root, &pubs("k/1"), &|_| true, &base_line(3 << 20, 3 << 20)).unwrap();
    assert_eq!(cap_for(root, "k/1"), Some(6 << 20), "twice the 3 GiB clean build");
    record_base(root, &pubs("k/1"), &|_| false, &base_line(9 << 20, 9 << 20)).unwrap();
    assert_eq!(cap_for(root, "k/1"), Some(6 << 20), "a later growing base doesn't raise it");
    record_base(root, &pubs("k/1"), &|_| true, &base_line(100 << 10, 100 << 10)).unwrap();
    assert_eq!(cap_for(root, "k/1"), Some(512 << 10), "a tiny clean build still gets the floor");
    let said = sizes_text(root);
    assert!(said.contains("k/1: 100 MiB, clean build 100 MiB, ~1 s to copy at 1073 MB/s"), "{said}");
}

#[test]
fn the_script_passes_each_keys_cap_and_the_job_box_gets_the_units_script() {
    let d = tempfile::tempdir().unwrap();
    let w = Warm { path: "/workspace/target".into(), key: "mf-ci/v2/r/j/workspace/target/i/t".into(), publish: true };
    write(d.path(), &[w], |k| (k.contains("/r/j/")).then_some(2048), 100_000_000).unwrap();
    let s = std::fs::read_to_string(d.path().join(FILE)).unwrap();
    assert!(s.contains("'2048' 'mf-ci/v2/r/j/workspace/target/i/t' 5859375 100000000"), "{s}");
    let u = std::fs::read_to_string(d.path().join(UNITS_SH_FILE)).unwrap();
    assert!(u.contains("MF_BOX") && u.contains(".mf-units") && u.contains("message-format=json"), "{u}");
    let boot = crate::ci_spawn::BOOT;
    assert!(boot.contains("MF_UNITS_SH=$dir/.mf-units.sh"));
}

#[test]
fn a_base_does_not_grow_over_ten_builds_with_changing_hashes() {
    // mf-sa6t: ten main builds, each with new unit hashes (a bumped dependency each time) and the
    // list its build names: the base after the tenth is the size after the first, with no atime.
    let d = tempfile::tempdir().unwrap();
    let t = fixture(d.path());
    let kb = |t: &Path| {
        let o = Command::new("du").arg("-sk").arg(t).output().unwrap();
        String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap().parse::<u64>().unwrap()
    };
    let units = |t: &Path| std::fs::read_dir(t.join("debug/deps")).unwrap().count();
    let (mut first, mut first_units) = (0, 0);
    for i in 0..10 {
        let h = format!("{:016x}", 0x1000 + i);
        let d_ = t.join("debug");
        put(&d_.join(format!(".fingerprint/dep-{h}/lib-dep.json")), 1);
        put(&d_.join(format!("deps/libdep-{h}.rlib")), 512);
        put(&d_.join(format!("deps/dep-{h}.d")), 1);
        put(&d_.join(format!("build/dep-{h}/output")), 1);
        put(&t.join("tmp/scratch/more"), 64);
        put(&d_.join("incremental/mf-1/s-1.lock"), 128);
        std::fs::write(d.path().join(UNITS_FILE), format!("{READ}\n{h}\n")).unwrap();
        let said = run_with(d.path(), "no", &[]);
        if i == 0 {
            (first, first_units) = (kb(&t), units(&t));
        }
        assert!(said.contains("stale unit(s)") || i == 0, "build {i}: {said}");
        assert!(kb(&t) <= first + 4 && units(&t) <= first_units, "build {i}: base grew to {} KiB (first {first}): {said}", kb(&t));
    }
}

/// A node that copies at 1 GB/s, so the copy bound is far above any cap a test sets.
fn fast_node(root: &Path) {
    record_copy(root, "fast", (1.0, 1 << 20)).unwrap();
}

#[test]
fn a_nodes_copy_speed_comes_from_the_base_it_started_with_and_the_time_to_the_payload_fetch() {
    let f = crate::testfx::fx();
    let root = &f.forge.root.dir;
    assert_eq!(slowest_bps(root), DEFAULT_COPY_BPS, "nothing measured: the conservative default");
    record_copy(root, "n1", (0.5, 100 << 10)).unwrap();
    assert_eq!(slowest_bps(root), DEFAULT_COPY_BPS, "a small base says nothing of the speed");
    record_copy(root, "n1", (10.0, 1 << 20)).unwrap();
    assert_eq!(slowest_bps(root), 107_374_182, "1 GiB in 10 s");
    record_copy(root, "n2", (20.0, 1 << 20)).unwrap();
    assert_eq!(slowest_bps(root), 53_687_091, "the slowest node counts");
    record_copy(root, "n2", (10.0, 1 << 20)).unwrap();
    assert_eq!(slowest_bps(root), 80_530_636, "a node's samples are averaged");
    assert_eq!(copy_secs(12 << 20, 100_000_000), 129, "a 12 GiB base at 100 MB/s");
}

#[test]
fn copy_samples_that_are_not_numbers_or_not_a_copy_are_dropped_and_the_rest_clamped() {
    // mf-sa6t review: no sample can make a cap 0 or unbounded, or overflow the average.
    let f = crate::testfx::fx();
    let root = &f.forge.root.dir;
    for bad in [(f64::NAN, 1 << 20), (f64::INFINITY, 1 << 20), (0.0, 1 << 20), (-5.0, 1 << 20), (120.0, 1 << 20), (500.0, 1 << 20), (10.0, 0)] {
        record_copy(root, "n", bad).unwrap();
        assert_eq!(slowest_bps(root), DEFAULT_COPY_BPS, "{bad:?} is no sample");
    }
    record_copy(root, "n", (0.001, 1 << 20)).unwrap();
    assert_eq!(slowest_bps(root), 2_000_000_000, "a tiny time is clamped to 2 GB/s, not u64::MAX");
    record_copy(root, "n", (0.001, u64::MAX)).unwrap();
    assert_eq!(slowest_bps(root), 2_000_000_000, "averaging can't overflow");
    // An honest slow boot (100 s for 300 MiB) is clamped to 10 MB/s, so a cap keeps a floor of use.
    record_copy(root, "slow", (100.0, 300 << 10)).unwrap();
    assert_eq!(slowest_bps(root), 10_000_000);
    assert!(cap_for(root, "k").unwrap() >= 500 << 10, "{:?}", cap_for(root, "k"));
}

#[test]
fn a_boxs_start_copy_is_from_mfs_own_report_summed_over_its_directories() {
    // mf-sa6t review: the KiB come from the warm report mf keeps (the probe's, first kept), for the
    // directories wicket kept, each counted; a line the job prints later is no part of it.
    let rep = "microforge: warm: /workspace/target at job start: mounted=yes, 9 file(s), 1000 KiB\nmicroforge: warm: /workspace/node at job start: mounted=yes, 3 file(s), 24 KiB\nmicroforge: warm: /workspace/off at job start: mounted=no, 3 file(s), 77 KiB\n";
    let w = crate::ci_spawn::WarmState::for_test_start(&["/workspace/target", "/workspace/node", "/workspace/off"], Some(rep), Some(12.5));
    assert_eq!(w.start_copy(), Some((12.5, 1024)));
    assert_eq!(crate::ci_spawn::WarmState::for_test_start(&["/workspace/target"], Some(rep), None).start_copy(), None, "an adopted box: no start time");
    assert_eq!(crate::ci_spawn::WarmState::for_test_start(&["/workspace/target"], None, Some(1.0)).start_copy(), None, "no report");
}

#[test]
fn a_base_whose_copy_nears_the_start_limit_warns_in_the_log_and_on_the_queue_page() {
    let f = crate::testfx::fx();
    let root = &f.forge.root.dir;
    record_copy(root, "n1", (10.0, 1 << 20)).unwrap(); // 107 MB/s
    record_base(root, &pubs("k"), &|_| false, &base_line(3 << 20, 3 << 20)).unwrap();
    assert_eq!(warning(root), "", "3 GiB copies in 30 s: within the 60 s budget");
    record_base(root, &pubs("k"), &|_| false, &base_line(12 << 20, 12 << 20)).unwrap();
    let said = warning(root);
    assert!(said.contains("warm base k is 12.0 GiB: ~121 s to copy") && said.contains("107 MB/s") && said.contains("120 s start limit"), "{said}");
    assert!(sizes_text(root).contains("k: 12288 MiB") && sizes_text(root).contains("~121 s to copy at 107 MB/s"), "{}", sizes_text(root));
    // The script's own log line says it too, from the speed mf passed it.
    let d = tempfile::tempdir().unwrap();
    fixture(d.path());
    let w = Warm { path: "/workspace/target".into(), key: "k".into(), publish: true };
    write(d.path(), &[w], |_| Some(1 << 30), 100_000_000).unwrap();
    let said = std::fs::read_to_string(d.path().join(FILE)).unwrap();
    assert!(said.contains(" 'k' 5859375 100000000"), "{said}");
}

#[test]
fn the_cap_is_bounded_by_what_copies_within_the_budget() {
    // mf-sa6t: twice a 12 GiB clean build is 24 GiB, which no node copies in a box start.
    let f = crate::testfx::fx();
    let root = &f.forge.root.dir;
    record_base(root, &pubs("k"), &|_| true, &base_line(12 << 20, 12 << 20)).unwrap();
    // Unmeasured: the default 60 MB/s over the 60 s budget.
    assert_eq!(cap_for(root, "k"), Some(60_000_000 * 60 / 1024));
    record_copy(root, "n1", (1.0, 1 << 20)).unwrap(); // ~1 GB/s
    assert_eq!(cap_for(root, "k"), Some(24 << 20), "at 1 GB/s 2x the clean build copies in time: it stays");
    record_copy(root, "n2", (100.0, 1 << 20)).unwrap(); // 10.7 MB/s
    assert_eq!(cap_for(root, "k"), Some(10_737_418 * 60 / 1024), "the slowest node (10.7 MB/s) bounds it");
    // A small key keeps twice its clean build, when that copies in time.
    record_base(root, &pubs("s"), &|_| true, &base_line(1 << 20, 1 << 20)).unwrap();
    assert_eq!(cap_for(root, "s"), cap_for(root, "k").map(|c| c.min(2 << 20)));
}

/// Runs deploy/ci-units.sh in a box dir with a fake `cargo` that prints `json`, writes `err` to
/// stderr and exits `code`. Like cargo, it refuses --locked or --offline given twice.
fn units_sh(d: &Path, json: &str, code: i32, args: &[&str], stdin: Option<&str>) -> (String, Option<String>) {
    units_sh_err(d, json, code, "", args, stdin)
}

fn units_sh_err(d: &Path, json: &str, code: i32, err: &str, args: &[&str], stdin: Option<&str>) -> (String, Option<String>) {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let bin = d.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join("cargo");
    let script = format!(
        "#!/bin/sh\nlocked=0; offline=0; sep=0\nfor a in \"$@\"; do\n  if [ \"$a\" = -- ]; then sep=1; continue; fi\n  if [ \"$sep\" = 1 ]; then\n    [ \"$a\" != --message-format=json ] || {{ echo \"error: --message-format=json was passed after --\" >&2; exit 101; }}\n    continue\n  fi\n  [ \"$a\" != --locked ] || locked=$((locked+1))\n  [ \"$a\" != --offline ] || offline=$((offline+1))\ndone\nif [ \"$locked\" -gt 1 ]; then echo \"error: the argument '--locked' cannot be used multiple times\" >&2; exit 101; fi\nif [ \"$offline\" -gt 1 ]; then echo \"error: the argument '--offline' cannot be used multiple times\" >&2; exit 101; fi\ncat <<'EOF'\n{json}\nEOF\nesc=\n[ \"${{CARGO_TERM_COLOR:-}}\" = never ] || esc=$(printf '\\033[1;31m')\n[ -z \"${{FAKE_CARGO_ERR:-}}\" ] || printf '%s%s\\n' \"$esc\" \"$FAKE_CARGO_ERR\" >&2\nexit {code}\n"
    );
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let boxd = d.join("box");
    std::fs::create_dir_all(&boxd).unwrap();
    let mut c = Command::new("sh");
    c.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/ci-units.sh")).args(args).env("MF_BOX", &boxd).env("FAKE_CARGO_ERR", err).env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
    let mut child = c.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin.unwrap_or("").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "the script never fails the job");
    let leftovers: Vec<_> = std::fs::read_dir(&boxd).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != ".mf-units").collect();
    assert!(leftovers.is_empty(), "no temporary file is left: {leftovers:?}");
    (String::from_utf8_lossy(&out.stdout).into_owned(), std::fs::read_to_string(boxd.join(".mf-units")).ok())
}

const OK_JSON: &str = r#"{"reason":"compiler-artifact","filenames":["/w/target/debug/deps/libfoo-0123456789abcdef.rlib"],"fresh":true}
{"reason":"build-script-executed","out_dir":"/w/target/debug/build/bar-fedcba9876543210/out"}
{"reason":"build-finished","success":true}"#;

#[test]
fn the_units_script_lists_a_successful_build_and_nothing_from_a_failed_or_partial_one() {
    // mf-sa6t review: a failed or partial cargo must leave no list (the prune would drop units the
    // build reused), and an earlier list goes too; the list is written whole or not at all.
    let d = tempfile::tempdir().unwrap();
    let (said, list) = units_sh(d.path(), OK_JSON, 0, &["build"], None);
    assert_eq!(list.as_deref(), Some("0123456789abcdef\nfedcba9876543210\n"), "{said}");
    // cargo fails (exit 101) with its JSON half written: no list, the earlier one removed.
    let (said, list) = units_sh(d.path(), OK_JSON, 101, &["build"], None);
    assert_eq!(list, None, "{said}");
    assert!(said.contains("no unit list: cargo build failed"), "{said}");
    // Exit 0 but no build-finished success (killed output, a partial stream).
    units_sh(d.path(), OK_JSON, 0, &["build"], None);
    let partial = r#"{"reason":"compiler-artifact","filenames":["/w/target/debug/deps/libfoo-0123456789abcdef.rlib"]}"#;
    let (said, list) = units_sh(d.path(), partial, 0, &["build"], None);
    assert_eq!(list, None, "{said}");
    let failed = format!("{partial}\n{{\"reason\":\"build-finished\",\"success\":false}}");
    assert_eq!(units_sh(d.path(), &failed, 0, &["build"], None).1, None);
    // A second command that fails after a first that worked leaves nothing.
    let (_, list) = units_sh(d.path(), partial, 0, &["build", "test --no-run"], None);
    assert_eq!(list, None);
}

#[test]
fn the_real_units_script_records_plain_bins_examples_and_release_too() {
    use std::collections::BTreeSet;
    let d = tempfile::tempdir().unwrap();
    let krate = d.path().join("p");
    std::fs::create_dir_all(krate.join("src/bin")).unwrap();
    std::fs::create_dir_all(krate.join("examples")).unwrap();
    std::fs::write(krate.join("Cargo.toml"), "[package]\nname = \"fp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    std::fs::write(krate.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(krate.join("src/bin/extra.rs"), "fn main() {}\n").unwrap();
    std::fs::write(krate.join("src/bin/my-bin.rs"), "fn main() {}\n").unwrap();
    std::fs::write(krate.join("examples/ex.rs"), "fn main() {}\n").unwrap();
    std::fs::write(krate.join("examples/my-ex.rs"), "fn main() {}\n").unwrap();
    let lock = Command::new("cargo").args(["generate-lockfile", "--offline"]).current_dir(&krate).output().unwrap();
    assert!(lock.status.success(), "{}", String::from_utf8_lossy(&lock.stderr));
    let target = d.path().join("target");
    let boxd = d.path().join("box");
    std::fs::create_dir_all(&boxd).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("deploy/ci-units.sh");
    let run = |args: &[&str]| -> String {
        let o = Command::new("sh").arg(&script).args(args).current_dir(&krate).env("MF_BOX", &boxd).env("CARGO_TARGET_DIR", &target).env("CARGO_INCREMENTAL", "0").output().unwrap();
        assert!(o.status.success(), "the units script never fails the job: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let unit_hashes = |dir: &Path, base: &str| -> BTreeSet<String> {
        std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let n = e.file_name().into_string().ok()?;
                let rest = n.strip_prefix(&format!("{base}-"))?;
                let h = rest.split('.').next()?;
                (h.len() == 16 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then(|| h.to_string())
            })
            .collect()
    };
    let listed = |said: &str| -> BTreeSet<String> {
        let text = std::fs::read_to_string(boxd.join(".mf-units")).unwrap_or_else(|e| panic!("no list ({e}): {said}"));
        let set: BTreeSet<String> = text.lines().map(str::to_string).collect();
        assert!(set.iter().all(|h| h.len() == 16 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))), "only 16-hex hashes in the list: {set:?}");
        set
    };
    let said = run(&["build", "test --no-run"]);
    let mut all = listed(&said);
    for base in ["fp", "extra", "my_bin"] {
        let units = unit_hashes(&target.join("debug/deps"), base);
        assert_eq!(units.len(), 2, "{base}: plain bin and its test bin are two units: {units:?}");
        for h in &units {
            assert!(all.contains(h), "{base} unit {h} missing from {all:?}: {said}");
        }
    }
    let said = run(&["build --examples"]);
    for base in ["ex", "my_ex"] {
        let examples = unit_hashes(&target.join("debug/examples"), base);
        assert_eq!(examples.len(), 1, "one example unit for {base}: {examples:?}");
        all = listed(&said);
        for h in &examples {
            assert!(all.contains(h), "example unit {h} missing from {all:?}: {said}");
        }
    }
    let said = run(&["build --release"]);
    for base in ["fp", "my_bin"] {
        let release = unit_hashes(&target.join("release/deps"), base);
        assert_eq!(release.len(), 1, "one release bin unit for {base}: {release:?}");
        all = listed(&said);
        for h in &release {
            assert!(all.contains(h), "release unit {h} missing from {all:?}: {said}");
        }
    }
}

#[test]
fn the_units_script_is_executable_in_a_packed_job_box_and_works_when_run_as_the_ci_runners_page_says() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let stage = d.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let w = Warm { path: "/workspace/target".into(), key: "k".into(), publish: true };
    write(&stage, &[w], |_| None, 100_000_000).unwrap();
    assert_eq!(std::fs::metadata(stage.join(UNITS_SH_FILE)).unwrap().permissions().mode() & 0o777, 0o755, "real units script is executable");
    let stub = d.path().join("stub");
    std::fs::create_dir_all(&stub).unwrap();
    write(&stub, &[], |_| None, 100_000_000).unwrap();
    assert_eq!(std::fs::metadata(stub.join(UNITS_SH_FILE)).unwrap().permissions().mode() & 0o777, 0o755, "stub units script is executable");
    // Pack and unpack as the job box's payload does: a job runs "$MF_UNITS_SH" from the unpacked dir.
    let got = d.path().join("unpacked");
    std::fs::create_dir_all(&got).unwrap();
    let mut tar = Command::new("tar").arg("-xf").arg("-").arg("-C").arg(&got).stdin(std::process::Stdio::piped()).spawn().unwrap();
    std::io::copy(&mut crate::ci_spawn::pack_stream(&stage).unwrap(), tar.stdin.as_mut().unwrap()).unwrap();
    drop(tar.stdin.take());
    assert!(tar.wait().unwrap().success());
    assert_eq!(std::fs::metadata(got.join(UNITS_SH_FILE)).unwrap().permissions().mode() & 0o777, 0o755, "tar keeps the execute bit");
    let bin = d.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join("cargo");
    std::fs::write(&cargo, format!("#!/bin/sh\ncat <<'EOF'\n{OK_JSON}\nEOF\nexit 0\n")).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(got.join(UNITS_SH_FILE)).arg("build").env("MF_BOX", &got).env("PATH", format!("{}:/usr/bin:/bin", bin.display())).output().unwrap();
    assert!(out.status.success(), "run directly as \"$MF_UNITS_SH\": {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(got.join(".mf-units")).ok().as_deref(), Some("0123456789abcdef\nfedcba9876543210\n"), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn the_units_script_accepts_the_callers_locked_and_reports_cargos_first_error_line() {
    let d = tempfile::tempdir().unwrap();
    let (said, list) = units_sh(d.path(), OK_JSON, 0, &["build --locked"], None);
    assert_eq!(list.as_deref(), Some("0123456789abcdef\nfedcba9876543210\n"), "caller's --locked is not added twice: {said}");
    let (said, list) = units_sh(d.path(), OK_JSON, 0, &["build --offline --locked"], None);
    assert_eq!(list.as_deref(), Some("0123456789abcdef\nfedcba9876543210\n"), "caller's flags are not added twice: {said}");
    let first = "error: could not find `Cargo.toml` in `/x` or any parent directory";
    let noisy = format!("   Compiling x v0.1.0 (/w/x)\nwarning: unused variable: `y`\n{first}\nsecond line");
    let (said, list) = units_sh_err(d.path(), OK_JSON, 101, &noisy, &["build"], None);
    assert_eq!(list, None, "{said}");
    assert!(said.contains(&format!("no unit list: cargo build failed: {first}")), "{said}");
    assert!(!said.contains("Compiling") && !said.contains("second line"), "the first error line, not progress: {said}");
    // The flags go before --, and a --locked after -- belongs to the test binary, not cargo.
    let (said, list) = units_sh(d.path(), OK_JSON, 0, &["clippy --all-targets -- -D warnings"], None);
    assert_eq!(list.as_deref(), Some("0123456789abcdef\nfedcba9876543210\n"), "clippy args after -- stay after the script's flags: {said}");
    let (said, list) = units_sh(d.path(), OK_JSON, 0, &["test --no-run -- --locked"], None);
    assert_eq!(list.as_deref(), Some("0123456789abcdef\nfedcba9876543210\n"), "--locked after -- does not count as cargo's: {said}");
}

#[test]
fn the_prune_fallback_line_says_no_units_list_was_written_and_how_to_write_one() {
    let d = tempfile::tempdir().unwrap();
    fixture(d.path());
    let said = run_with(d.path(), "no", &[]);
    assert!(said.contains("no units list was written") && said.contains("\"$MF_UNITS_SH\" after the job's cargo builds"), "{said}");
}

#[test]
fn the_units_script_takes_json_from_stdin_only_when_that_build_finished() {
    let d = tempfile::tempdir().unwrap();
    let (said, list) = units_sh(d.path(), "", 0, &["-"], Some(OK_JSON));
    assert_eq!(list.as_deref(), Some("0123456789abcdef\nfedcba9876543210\n"), "{said}");
    let (said, list) = units_sh(d.path(), "", 0, &["-"], Some("{\"reason\":\"compiler-artifact\",\"filenames\":[\"/w/target/debug/deps/libx-0123456789abcdef.rlib\"]}"));
    assert_eq!(list, None, "a stream with no build-finished adds nothing and removes the old list: {said}");
    let (_, list) = units_sh(d.path(), "", 0, &["-"], Some(""));
    assert_eq!(list, None);
}
