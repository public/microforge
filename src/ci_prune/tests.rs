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
    write(d.path(), &[w(false)]).unwrap();
    assert!(
        !d.path().join(FILE).exists(),
        "a branch's writes are discarded: nothing to prune"
    );
    write(d.path(), &[w(true)]).unwrap();
    let s = std::fs::read_to_string(d.path().join(FILE)).unwrap();
    assert!(
        s.contains("mf_prune \"$MF_BOX\"/'target' \"$MF_BOX/.mf-job-start\""),
        "{s}"
    );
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
            .env_remove("CARGO_INCREMENTAL")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    std::fs::write(krate.join("Cargo.toml"), manifest("0.1.0")).unwrap();
    build();
    let units = |sub: &str| {
        std::fs::read_dir(t.join("debug").join(sub))
            .unwrap()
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
    let out = Command::new("bash")
        .arg(&script)
        .env("MF_PRUNE_ATIME", "yes")
        .env("TMPDIR", d.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("1 stale unit(s)"), "{said}");
    assert_eq!(
        (units(".fingerprint"), units("deps")),
        (fp_one, deps_one),
        "one unit's files are left"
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
