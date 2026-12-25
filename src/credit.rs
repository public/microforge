//! Who a squashed merge-queue commit credits (mf-d9bo), when the repo's `.mf/config.toml` sets
//! `commit_author = "Name <address>"`: that identity is the commit's author and committer, and
//! the message ends with one trailer block naming everyone else once (`Co-authored-by`), with
//! the trailers found in the squashed messages moved into it. Pure text work: no git, no store.

use std::collections::HashSet;

/// Domains that are not real: an address of an agent's own name on one is an agent's.
const AGENT_DOMAINS: [&str; 4] = ["mf", "agents.local", "microforge.invalid", "agents.invalid"];
/// Models and tools never are credited, by address and by (whole, lowercased) name.
const TOOL_ADDRESSES: [&str; 5] = ["noreply@anthropic.com", "noreply@openai.com", "noreply@cursor.com", "noreply@aider.chat", "copilot@github.com"];
const TOOL_NAMES: [&str; 9] = ["claude", "chatgpt", "codex", "github copilot", "copilot", "gemini", "cursor", "aider", "devin"];
/// Trailer keys besides those ending in `-by` and `Change-Id`: prose such as `Note: x` is not one.
const WORD_TRAILERS: [&str; 7] = ["fixes", "closes", "resolves", "refs", "ref", "cc", "bug"];

pub type Identity = (String, String);

/// `Name <address>` as `commit_author` is written.
pub fn parse_identity(s: &str) -> Option<Identity> {
    let s = s.trim_matches(' ');
    let (name, rest) = s.split_once('<')?;
    let addr = rest.strip_suffix('>')?;
    let (name, addr) = (name.trim_matches(' '), addr.trim_matches(' '));
    usable(&(name.to_string(), addr.to_string())).then(|| (name.to_string(), addr.to_string()))
}

/// A name and address that make a well-formed `Name <address>`: no empty part, no `<`, `>`,
/// space or control character.
pub fn usable(id: &Identity) -> bool {
    let (name, addr) = (id.0.trim_matches(' '), id.1.trim_matches(' '));
    let bad = |c: char| c.is_control() || c == '<' || c == '>';
    !name.is_empty() && !name.contains(bad) && !addr.contains(bad) && !addr.contains(' ') && addr.split_once('@').is_some_and(|(l, d)| !l.is_empty() && !d.is_empty())
}

fn domain_of(email: &str) -> &str {
    email.rsplit_once('@').map_or("", |(_, d)| d)
}

fn is_agent_address(name: &str, email: &str) -> bool {
    let (local, domain) = email.rsplit_once('@').unwrap_or((email, ""));
    AGENT_DOMAINS.contains(&domain.to_ascii_lowercase().as_str()) && !local.is_empty() && local.eq_ignore_ascii_case(name.trim())
}

/// An agent written as `<name> <<name>@agents.invalid>`, whatever made-up address it used.
pub fn canon(id: &Identity) -> Identity {
    if is_agent_address(&id.0, &id.1) {
        let n = id.0.trim().to_string();
        let e = format!("{n}@agents.invalid");
        (n, e)
    } else {
        (id.0.trim().to_string(), id.1.trim().to_string())
    }
}

/// A bot's address: `[bot]@`, `-bot@` or `bot@` right before the `@`. Not an agent's made-up one.
pub fn is_bot(id: &Identity) -> bool {
    if AGENT_DOMAINS.contains(&domain_of(&id.1).to_ascii_lowercase().as_str()) {
        return false;
    }
    let local = id.1.rsplit_once('@').map_or("", |(l, _)| l).to_ascii_lowercase();
    local == "bot" || local.ends_with("[bot]") || local.ends_with("-bot")
}

pub fn is_tool(id: &Identity) -> bool {
    TOOL_ADDRESSES.contains(&id.1.trim().to_ascii_lowercase().as_str()) || TOOL_NAMES.contains(&id.0.trim().to_ascii_lowercase().as_str())
}

/// The agent's name from a recorded wicket caller (`spiffe://.../a/<name>`).
pub fn agent_of_principal(p: &str) -> Option<Identity> {
    let name = p.rsplit_once("/a/")?.1;
    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    ok.then(|| canon(&(name.to_string(), format!("{name}@agents.invalid"))))
}

/// `key: value` of a trailer line, if it is one.
fn trailer(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once(": ")?;
    let key_ok = !k.is_empty() && k.starts_with(|c: char| c.is_ascii_alphabetic()) && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let lower = k.to_ascii_lowercase();
    let known = lower.ends_with("-by") || lower == "change-id" || WORD_TRAILERS.contains(&lower.as_str());
    (key_ok && known && !v.trim().is_empty()).then(|| (k, v.trim()))
}

/// A "Generated with" line that names a model or tool (whole words), or a link right after it.
fn generated_with(line: &str) -> bool {
    let t = line.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).to_ascii_lowercase();
    let Some(rest) = t.strip_prefix("generated with") else { return false };
    let rest = rest.trim_start();
    if rest.starts_with('[') && rest.contains("](http") {
        return true;
    }
    let words: Vec<&str> = rest.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    TOOL_NAMES.iter().any(|n| {
        let n: Vec<&str> = n.split(' ').collect();
        words.windows(n.len()).any(|w| w == n.as_slice())
    })
}

/// What a squash's messages and writers come to.
#[derive(Default)]
pub struct Credit {
    /// The bodies, in order, with trailers and "Generated with" lines taken out.
    pub bodies: Vec<String>,
    /// Trailers other than Co-authored-by, once each, in order found.
    pub trailers: Vec<String>,
    /// Co-authored-by identities found in the bodies.
    pub co_authors: Vec<Identity>,
}

/// Takes the trailers out of `bodies`, dropping model and tool credits.
pub fn sift(bodies: &[String]) -> Credit {
    let mut c = Credit::default();
    for b in bodies {
        // Only the gap a removed line leaves is closed; other text is as it was.
        let mut out: Vec<&str> = vec![];
        let mut gap = false;
        for line in b.lines() {
            let removed = if generated_with(line) {
                true
            } else {
                match trailer(line.trim_end()) {
                    Some((k, v)) if k.eq_ignore_ascii_case("co-authored-by") => match parse_identity(v) {
                        Some(id) => {
                            c.co_authors.push(id);
                            true
                        }
                        None => false,
                    },
                    Some(_) => {
                        let l = line.trim().to_string();
                        if !c.trailers.contains(&l) {
                            c.trailers.push(l);
                        }
                        true
                    }
                    None => false,
                }
            };
            if removed {
                gap = true;
                continue;
            }
            if gap && line.trim().is_empty() && out.last().is_none_or(|p| p.trim().is_empty()) {
                continue;
            }
            gap = false;
            out.push(line);
        }
        if gap {
            while out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
        }
        c.bodies.push(out.join("\n"));
    }
    c
}

/// The identities to credit with `Co-authored-by`: once each (by canonical address), never `skip`
/// (the author) or a model or tool.
pub fn co_author_lines(found: &[Identity], skip: &[&Identity]) -> Vec<String> {
    let mut seen: HashSet<String> = skip.iter().map(|s| canon(s).1.to_ascii_lowercase()).collect();
    let mut out = vec![];
    for id in found {
        if !usable(id) {
            continue;
        }
        let id = canon(id);
        if is_tool(&id) || !seen.insert(id.1.to_ascii_lowercase()) {
            continue;
        }
        out.push(format!("Co-authored-by: {} <{}>", id.0, id.1));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: &str, e: &str) -> Identity {
        (n.into(), e.into())
    }

    #[test]
    fn identities_parse_and_agents_are_told_from_bots_and_people() {
        assert_eq!(parse_identity(" Alex S <a@b.c> "), Some(id("Alex S", "a@b.c")));
        for bad in ["", "Alex", "<a@b.c>", "Alex <a b@c>", "Alex <ab>", "Alex <a@b.c> x"] {
            assert_eq!(parse_identity(bad), None, "{bad:?}");
        }
        assert_eq!(canon(&id("dev-x", "dev-x@mf")), id("dev-x", "dev-x@agents.invalid"));
        assert_eq!(canon(&id("dev-x", "dev-x@agents.local")), id("dev-x", "dev-x@agents.invalid"));
        assert_eq!(canon(&id("alex", "alex@example.com")), id("alex", "alex@example.com"), "a real domain is a person's");
        assert_eq!(canon(&id("Dev X", "dev-x@mf")), id("Dev X", "dev-x@mf"), "name and address must agree");
        assert!(is_bot(&id("d", "49+dependabot[bot]@users.noreply.github.com")) && is_bot(&id("r", "release-bot@x.org")) && is_bot(&id("b", "bot@x.org")));
        assert!(!is_bot(&id("abbot", "abbot@x.org")) && !is_bot(&id("robot", "robot@x.org")) && !is_bot(&id("dev-bot", "dev-bot@agents.invalid")));
        assert!(is_tool(&id("Claude", "noreply@anthropic.com")) && is_tool(&id("Claude Opus", "NoReply@Anthropic.com")) && is_tool(&id("Claude", "c@x.org")));
        assert!(!is_tool(&id("Claudia", "claudia@x.org")));
        assert_eq!(agent_of_principal("spiffe://t/z/wicket-dev/a/dev1"), Some(id("dev1", "dev1@agents.invalid")));
        assert_eq!(agent_of_principal("spiffe://t/z/x/u/alex"), None);
    }

    #[test]
    fn trailers_move_out_and_the_prose_stays_word_for_word() {
        let body = "First.\n\nSigned-off-by: A <a@x.org>\nCo-authored-by: Claude <noreply@anthropic.com>\n🤖 Generated with [X](https://x.invalid)\nNote: prose stays.\nFixes: #7\nLast.";
        let c = sift(&[body.to_string(), "Again.\nFixes: #7\n".to_string()]);
        assert_eq!(c.bodies[0], "First.\n\nNote: prose stays.\nLast.");
        assert_eq!(c.bodies[1], "Again.");
        assert_eq!(c.trailers, ["Signed-off-by: A <a@x.org>", "Fixes: #7"]);
        assert_eq!(c.co_authors, [id("Claude", "noreply@anthropic.com")]);
        // Not trailers: hyphenated prose keys stay, as do code-block blanks and unparsable credits.
        let keep = "Intro.\nmf-hqyz: quiet notices\nContent-Type: json\n\n\n    code\nCo-authored-by: someone\nGenerated with cargo bindgen, don't edit\nmf-hqyz: last";
        let c = sift(&[keep.to_string()]);
        assert_eq!(c.bodies[0], keep, "{:?}", c.bodies);
        assert_eq!(sift(&["x\n- Generated with Claude Code".to_string()]).bodies[0], "x");
        assert!(c.trailers.is_empty() && c.co_authors.is_empty());
        assert_eq!(sift(&["a\n\nGenerated with [X](https://x.invalid)\n\nb".to_string()]).bodies[0], "a\n\nb");
        assert_eq!(sift(&["Change-Id: I1\nReviewed-by: R <r@x.org>".to_string()]).trailers, ["Change-Id: I1", "Reviewed-by: R <r@x.org>"]);
        assert_eq!(parse_identity("A <a@b.c\n>"), None);
        assert_eq!(parse_identity("A\u{7} <a@b.c>"), None);
        assert_eq!(co_author_lines(&[id("", "a@b.c"), id("A", ""), id("B>", "b@x.org"), id("C", "c\n@x.org"), id("D", "d@x.org")], &[]), ["Co-authored-by: D <d@x.org>"]);
        let lines = co_author_lines(&[id("Claude", "noreply@anthropic.com"), id("b", "b@mf"), id("b", "b@agents.local"), id("Al", "al@x.org"), id("Me", "me@x.org")], &[&id("Me", "me@x.org")]);
        assert_eq!(lines, ["Co-authored-by: b <b@agents.invalid>", "Co-authored-by: Al <al@x.org>"]);
    }
}
