//! What a job waiting for a box needs and why wicket refused it, in words (mf-8h24): the queue
//! page, `/api/ci/drain` and a queued run's note showed wicket's refusal as it came, a run_finished
//! message's JSON cut at 60-80 characters, so its cause never showed.

use serde_json::Value;

/// What a box of `size` ("7g/4": memory, then CPUs, as the line records it) needs:
/// "needs 4 CPUs, 7 GB". A size in another form is said as it is.
pub fn needs(size: &str) -> String {
    let Some((mem, cpus)) = size.split_once('/') else { return format!("needs {size}") };
    let Ok(cpus) = cpus.parse::<u32>() else { return format!("needs {size}") };
    let cpus = if cpus == 1 { "1 CPU".to_string() } else { format!("{cpus} CPUs") };
    let (n, unit) = mem.split_at(mem.len().saturating_sub(1));
    let mem = match (n.parse::<u64>(), unit) {
        (Ok(n), "g") => format!("{n} GB"),
        (Ok(n), "m") => format!("{n} MB"),
        (Ok(n), "k") => format!("{n} KB"),
        _ => mem.to_string(),
    };
    format!("needs {cpus}, {mem}")
}

/// Why wicket refused a box, in words. `raw` is what the line kept: a child's run_finished message
/// (JSON, for a box a node ended for want of room), or the gateway's answer to a spawn. `local`
/// names wicket's built-in node "local" (`[ci.spawn] local_node`, e.g. "home1").
pub fn refusal(raw: &str, local: Option<&str>) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return ended(&v, local);
    }
    if let Some(i) = raw.find(NO_NODE) {
        return no_node(&raw[i + NO_NODE.len()..], local);
    }
    let mut s = raw;
    for p in ["starting the job's box: ", "gateway spawn: ", "not started: "] {
        s = s.strip_prefix(p).unwrap_or(s);
    }
    named(s.trim(), local).chars().take(300).collect()
}

/// What a refusal for room says it lacked, as fields (mf-pg06.17): from "no room ... for the box:
/// CPU: it asks for 4.0 vCPU, and 1.8 of the node's 16.0 are free" the resource ("CPU"), what was
/// asked ("4.0 vCPU"), what was free ("1.8") and of how much ("16.0"). None when it says no such
/// thing (a gateway's list of nodes is said by `refusal`).
pub fn room_detail(said: &str) -> Option<Value> {
    let i = said.find("for the box: ")? + "for the box: ".len();
    let rest = &said[i..];
    let (resource, rest) = rest.split_once(": it asks for ")?;
    let (asked, rest) = rest.split_once(", and ")?;
    let (free, rest) = rest.split_once(" of the node's ")?;
    let of = rest.split_once(" are free").map(|(t, _)| t)?;
    Some(serde_json::json!({ "resource": resource.trim(), "asked": asked.trim(), "free": free.trim(), "of": of.trim() }))
}

/// Whether no node may take the box for a reason that lasts (mf-200p): the scheduler's list of
/// nodes (wicket-placement's `Refusal`), each refusing it for at least one reason of those that
/// last: a label, a taint, its CA, its protocol, `only`, its isolation. A node short only of room
/// ("1.8 vCPU, 8125 MiB free", "its disk is below the floor") or for a reason not known here is one
/// to wait for. One node's reasons are joined with "; ". False for anything but such a list.
pub fn lasting_everywhere(raw: &str) -> bool {
    let Some(i) = raw.find(NO_NODE) else { return false };
    let nodes = top_level(&raw[i + NO_NODE.len()..], ';').into_iter().next().unwrap_or_default();
    let details: Vec<String> = top_level(&nodes, ',').into_iter().filter_map(|e| e.trim().split_once(" (").map(|(_, d)| d.strip_suffix(')').unwrap_or(d).to_string())).collect();
    !details.is_empty() && details.iter().all(|d| top_level(d, ';').iter().any(|r| lasting_reason(r.trim())))
}

/// One of a node's reasons that lasts, as wicket words it.
fn lasting_reason(r: &str) -> bool {
    (r.starts_with("no label ") || r.starts_with("label ") && r.contains(", not "))
        || (r.starts_with("tainted ") && r.ends_with("not tolerated"))
        || (r.starts_with("its CA doesn't cover ") && r.ends_with("its policy keeps them out"))
        || r.starts_with("talks protocol ")
        || r.starts_with("not in only")
        || r.starts_with("runs isolation ")
        || r.starts_with("runs no isolation tier")
}

/// The gateway's words when no node may take a box, before each node's room.
const NO_NODE: &str = "no node of this tenant may take this box now: ";

/// A box a node ended (its run_finished): its cause, without wicket's wrapping.
fn ended(v: &Value, local: Option<&str>) -> String {
    let field = |k: &str| [v.get("body"), Some(v)].into_iter().flatten().find_map(|o| o.get(k).and_then(Value::as_str)).filter(|s| !s.is_empty()).map(str::to_string);
    let Some(cause) = field("cause") else {
        return match field("status") {
            Some(s) => format!("its box ended: {s}"),
            None => "its box ended".to_string(),
        };
    };
    let mut c = cause.as_str();
    c = c.strip_prefix("its box didn't start: ").unwrap_or(c);
    // "node local could not start the box: node local: no room on this node for the box: CPU: ..."
    if let Some(i) = c.find(" could not start the box: ") {
        c = &c[i + " could not start the box: ".len()..];
    }
    if let Some(rest) = c.strip_prefix("node ")
        && let Some((node, why)) = rest.split_once(": ")
        && !node.contains(' ')
    {
        let node = node_name(node, local);
        let why = why.strip_prefix("no room on this node for the box: ").map(|w| format!("no room for the box: {w}")).unwrap_or_else(|| why.to_string());
        return format!("{node}: {why}");
    }
    named(c, local)
}

/// "local (1.8 vCPU, 8125 MiB free), ovh (no label ci (wanted ci=true)); node build10 is revoked; ..."
/// -> "no node has room: home1 1.8 CPUs 7.9 GB free, ovh: no label ci (wanted ci=true)". Revoked
/// nodes are left out: they take no box until an operator brings them back.
fn no_node(list: &str, local: Option<&str>) -> String {
    let nodes = top_level(list, ';').into_iter().next().unwrap_or_default();
    let said: Vec<String> = top_level(&nodes, ',')
        .into_iter()
        .filter_map(|e| {
            let e = e.trim();
            let (name, rest) = e.split_once(" (")?;
            let detail = rest.strip_suffix(')').unwrap_or(rest);
            let name = node_name(name, local);
            Some(match free(detail) {
                Some((cpus, gb)) => format!("{name} {cpus} CPUs {gb:.1} GB free"),
                None => format!("{name}: {detail}"),
            })
        })
        .collect();
    if said.is_empty() { "no node has room".to_string() } else { format!("no node has room: {}", said.join(", ")) }
}

/// "1.8 vCPU, 8125 MiB free" -> ("1.8", 7.9 GB).
fn free(detail: &str) -> Option<(String, f64)> {
    let (cpu, mem) = detail.split_once(", ")?;
    let cpu = cpu.strip_suffix(" vCPU")?;
    cpu.parse::<f64>().ok()?;
    let mib: f64 = mem.strip_suffix(" MiB free")?.parse().ok()?;
    Some((cpu.to_string(), mib / 1024.0))
}

/// `s` split at each `sep` outside parentheses.
fn top_level(s: &str, sep: char) -> Vec<String> {
    let (mut out, mut cur, mut depth) = (vec![], String::new(), 0i32);
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if c == sep && depth == 0 {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// A node as people know it: wicket's built-in "local" by `local`, if given.
fn node_name<'a>(node: &'a str, local: Option<&'a str>) -> &'a str {
    match local {
        Some(l) if node == "local" => l,
        _ => node,
    }
}

/// `s` with "node local" said as `local`'s name.
fn named(s: &str, local: Option<&str>) -> String {
    let Some(l) = local else { return s.to_string() };
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("node local") {
        let after = &rest[i + "node local".len()..];
        out.push_str(&rest[..i]);
        if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            out.push_str("node local");
        } else {
            out.push_str("node ");
            out.push_str(l);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As /api/ci/drain showed it on 2026-12-21 (run 8231's tests/clippy).
    const ENDED: &str = r#"{
  "message_id": "m-01macnt39ef96e19ywaw9jfe8a",
  "kind": "run_finished",
  "from": { "agent": "mf-ci-tests-clippy", "run": "run_01macnt103y3q9nnmmtxfrry9d", "relation": "your child", "kind": "program", "verified_by": "wicket" },
  "body": {
    "status": "failed",
    "cause": "its box didn't start: node local could not start the box: node local: no room on this node for the box: CPU: it asks for 4.0 vCPU, and 1.8 of the node's 16.0 are free (14.2 given to running and starting boxes, and held for standing programs)",
    "output_tail": "",
    "node": "local",
    "result": null,
    "refused_for_room": true
  },
  "note": "wicket verified who sent this."
}"#;

    /// As /api/ci/drain showed it on 2026-12-21 (run 8231's tests/tests).
    const NO_ROOM: &str = "gateway spawn: not started: no node of this tenant may take this box now: local (1.8 vCPU, 8125 MiB free), ovh (0.0 vCPU, 8289 MiB free), wicket-n2 (3.2 vCPU, 1410 MiB free); node build10 is revoked; node build2 is revoked; node live1 is revoked";

    #[test]
    fn a_boxs_end_for_want_of_room_is_said_by_its_cause_on_its_node() {
        assert_eq!(
            refusal(ENDED, Some("home1")),
            "home1: no room for the box: CPU: it asks for 4.0 vCPU, and 1.8 of the node's 16.0 are free (14.2 given to running and starting boxes, and held for standing programs)"
        );
        assert!(refusal(ENDED, None).starts_with("local: no room for the box: CPU"), "{}", refusal(ENDED, None));
        assert!(!refusal(ENDED, Some("home1")).contains('{'));
        assert_eq!(refusal(r#"{"kind":"run_finished","status":"failed"}"#, None), "its box ended: failed");
    }

    #[test]
    fn a_refusal_for_room_gives_its_resource_what_was_asked_and_what_was_free() {
        // mf-pg06.17: which resource, how much was asked, how much was free.
        assert_eq!(room_detail(ENDED), Some(serde_json::json!({ "resource": "CPU", "asked": "4.0 vCPU", "free": "1.8", "of": "16.0" })));
        let spawn = "home1: no room for the box: CPU: it asks for 3.0 vCPU, and 0.2 of the node's 16.0 are free (15.8 given to running and starting boxes)";
        assert_eq!(room_detail(spawn).unwrap()["asked"], "3.0 vCPU");
        assert_eq!(room_detail(NO_ROOM), None, "a list of nodes is no one node's room");
        assert_eq!(room_detail("did not start the box within 120 s"), None);
    }

    #[test]
    fn a_gateway_refusal_says_each_nodes_free_room_and_leaves_revoked_ones_out() {
        assert_eq!(refusal(NO_ROOM, Some("home1")), "no node has room: home1 1.8 CPUs 7.9 GB free, ovh 0.0 CPUs 8.1 GB free, wicket-n2 3.2 CPUs 1.4 GB free");
        let label = "starting the job's box: gateway spawn: not started: no node of this tenant may take this box now: local (5.0 vCPU, 6477 MiB free), ovh (no label ci (wanted ci=true))";
        assert_eq!(refusal(label, Some("home1")), "no node has room: home1 5.0 CPUs 6.3 GB free, ovh: no label ci (wanted ci=true)");
    }

    #[test]
    fn other_refusals_are_said_as_they_are_with_local_named() {
        assert_eq!(refusal("gateway spawn: not started: may start at most 12 boxes", None), "may start at most 12 boxes");
        assert_eq!(refusal("no room on node local for 7g", Some("home1")), "no room on node home1 for 7g");
        assert_eq!(refusal("node localhost is busy", Some("home1")), "node localhost is busy");
    }

    #[test]
    fn a_boxs_size_is_said_as_what_it_needs() {
        assert_eq!(needs("7g/4"), "needs 4 CPUs, 7 GB");
        assert_eq!(needs("512m/1"), "needs 1 CPU, 512 MB");
        assert_eq!(needs("its box"), "needs its box");
    }
}
