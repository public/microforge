//! Every zone in the wicket manifests under deploy/wicket validates against wicket's vendored
//! zonespec/v1 schema (mf-p2p): a field wicket's parser refuses must fail the branch's CI, not
//! main's deploy. On 2026-12-13 `mf-a0a` put `memory_reserve` in `mf.yaml`'s `zone.own.limits`,
//! which wicket refused (zone.own takes memory, cpus and pids only), and main's deploy rolled
//! back; unit tests, CI and the reviewer had all let it through.

use serde_json::Value;
use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every YAML file under `dir`, recursively, in name order.
fn yaml_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("listing {}: {e}", dir.display())).map(|e| e.unwrap().path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            yaml_files(&p, out);
        } else if matches!(p.extension().and_then(|x| x.to_str()), Some("yaml" | "yml")) {
            out.push(p);
        }
    }
}

/// Every manifest (YAML with a `zone` section) under deploy/wicket, with its zone as JSON, which
/// is how wicket reads the same YAML data.
fn zones() -> Vec<(PathBuf, Value)> {
    let base = manifest_dir().join("deploy/wicket");
    let mut files = vec![];
    yaml_files(&base, &mut files);
    let mut out = vec![];
    for p in files {
        let text = std::fs::read_to_string(&p).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        let Some(zone) = doc.get("zone") else { continue };
        let zone = serde_json::to_value(zone).unwrap_or_else(|e| panic!("{}: zone as JSON: {e}", p.display()));
        out.push((p, zone));
    }
    assert!(out.len() >= 2, "expected the manifests with a zone under deploy/wicket, found {:?}", out.iter().map(|(p, _)| p).collect::<Vec<_>>());
    out
}

fn schema() -> Value {
    let path = manifest_dir().join("deploy/wicket/schema/zonespec-v1.schema.json");
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
}

/// Every error's reason, descending into anyOf/oneOf branches, so a refusal names the field
/// itself (e.g. `cpus_reserve`/`memory_reserve` under `zone.own.limits`), not just "not valid
/// under any of the schemas".
fn reasons(e: &jsonschema::ValidationError<'_>, out: &mut Vec<String>) {
    use jsonschema::error::ValidationErrorKind as K;
    match e.kind() {
        K::AnyOf { context } | K::OneOfNotValid { context } | K::OneOfMultipleValid { context } => {
            for branch in context {
                for c in branch {
                    reasons(c, out);
                }
            }
        }
        _ => {
            let s = format!("{}: {e}", e.instance_path());
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
}

#[test]
fn every_wicket_manifest_zone_validates_against_zonespec_v1() {
    let schema = schema();
    assert_eq!(schema["$id"], "https://github.com/public/wicket/zonespec/v1", "the vendored schema is zonespec/v1");
    let validator = jsonschema::validator_for(&schema).expect("the vendored zonespec schema compiles");
    let mut bad = vec![];
    for (path, zone) in zones() {
        let mut errors = vec![];
        for e in validator.iter_errors(&zone) {
            reasons(&e, &mut errors);
        }
        if !errors.is_empty() {
            bad.push(format!("{}:\n    {}", path.strip_prefix(manifest_dir()).unwrap_or(&path).display(), errors.join("\n    ")));
        }
    }
    assert!(bad.is_empty(), "zones that wicket would refuse:\n  {}", bad.join("\n  "));
}

#[test]
fn the_boxes_own_limits_take_only_memory_cpus_cpus_reserve_and_pids() {
    // The 2026-12-13 rollback (mf-a0a): zone.own's limits are LimitsOverride, memory, cpus and pids
    // only (wicket wk-avss5); memory_reserve there refuses the whole manifest. cpus_reserve is taken
    // since wicket's wk-mzi4f (mf-8wem; Oval's reserve of 1 for mf's own box).
    let allowed = ["memory", "cpus", "cpus_reserve", "pids"];
    for (path, zone) in zones() {
        let Some(limits) = zone.get("own").and_then(|o| o.get("limits")) else { continue };
        let Some(limits) = limits.as_object() else { panic!("{}: zone.own.limits is not a mapping: {limits}", path.display()) };
        for key in limits.keys() {
            assert!(
                allowed.contains(&key.as_str()),
                "{}: zone.own.limits has {key:?}; wicket's zone.own takes only memory, cpus, cpus_reserve and pids",
                path.strip_prefix(manifest_dir()).unwrap_or(&path).display()
            );
        }
    }
}

#[test]
fn the_zonespec_schema_refuses_an_own_limit_wicket_does_not_take() {
    // The validator catches the regression class: a field wicket's ZoneSpec refuses under
    // zone.own.limits (such as memory_reserve, the 2026-12-13 rollback) fails validation.
    let schema = schema();
    let validator = jsonschema::validator_for(&schema).expect("the vendored zonespec schema compiles");
    let good = serde_json::json!({ "name": "mf", "own": { "limits": { "memory": "2g", "cpus": 2, "cpus_reserve": 1, "pids": 512 } } });
    assert!(validator.is_valid(&good), "a valid own is accepted: {:?}", validator.iter_errors(&good).map(|e| e.to_string()).collect::<Vec<_>>());
    for bad in ["memory_reserve", "timeout"] {
        let mut z = good.clone();
        z["own"]["limits"][bad] = serde_json::json!("1g");
        let errors: Vec<String> = validator.iter_errors(&z).map(|e| e.to_string()).collect();
        assert!(!validator.is_valid(&z), "zone.own.limits.{bad} must be refused by the schema");
        assert!(errors.iter().any(|e| e.contains(bad)), "the refusal names {bad}: {errors:?}");
    }
    // The same key is a real field at zone.limits (Limits, for CI boxes' reserves), so it validates
    // there; only zone.own.limits refuses it, which is why the mistake was easy to make.
    let zone_level = serde_json::json!({ "name": "mf", "limits": { "memory": "1g", "memory_reserve": "1g" } });
    assert!(validator.is_valid(&zone_level), "zone.limits takes memory_reserve, unlike zone.own.limits");
    // And an unknown field anywhere in the zone is refused (additionalProperties: false).
    let mut z = good.clone();
    z["no_such_field"] = serde_json::json!(true);
    let errors: Vec<String> = validator.iter_errors(&z).map(|e| e.to_string()).collect();
    assert!(!validator.is_valid(&z) && errors.iter().any(|e| e.contains("no_such_field")), "an unknown zone field is refused: {errors:?}");
}
