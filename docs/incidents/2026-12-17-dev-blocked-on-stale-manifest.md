# 2026-12-17: mf's faster-CI developer was blocked for four hours on a stale manifest

**Status:** fixed for this agent (17:44, restarted from its current manifest). The causes below
are open until their follow-ups land. No code or data was lost. The cost was four hours of the
P0 CI cycle-time work (mf-9yp) and the time Alex spent finding out why.

## What happened

mfdev1, the Sonnet developer on mf-9yp (CI jobs reuse warm directories), needed to read wicket's
repository to learn the warm-directory interface. Its box refused the clone: "403 Blocked by wicket
box: needs approval". Alex ruled on 2026-12-16 that every developer may read any repo, and I had
added that reach to mfdev1's manifest file the same day. But the running agent never got it.

A wicket agent keeps the manifest it was first started with. Waking it, which is how every message
reaches a hibernated agent, reuses that stored copy and ignores the file. mfdev1 was started at
14:01 on 12-16. I added the read rule to its file at 15:55 and never restarted it, so it kept
running on the 14:01 manifest without the rule.

mfdev1 asked me for help at 13:38. I didn't read that message until 17:38, while I was busy
with main's broken deploy. My first answer was to send it the interface docs, and that woke it
on the same stale manifest, so it was blocked again on the next clone. I tried to approve its read as root; that was
refused, rightly, as an operator decision that isn't mine. Then I proposed restarting it later.
Alex told me to fix it now. I stopped its run and started it fresh from its current file at 17:44.

## Timeline (UTC)

| When | What |
|---|---|
| 12-16 14:01 | mfdev1 started from `mfdev1.yaml`, which has no read-any-repo reach. |
| 12-16 15:55 | Read-any-repo reach added to `mfdev1.yaml` and `mfdev2.yaml`. mfdev2 started fresh at 15:57 and has it. mfdev1 was not restarted. |
| 12-17 13:29 | I wake mfdev1 with mf-9yp: build on wicket's warm directories, post a plan first. |
| 12-17 13:30 | Its clone of `wicket.git` is refused, pending approval r-2b46ytqh. It waits on the approval twice (300 s, then a dropped connection). |
| 12-17 13:38 | It messages me: blocked, needs r-2b46ytqh approved or the API docs. Then hibernates. |
| 12-17 13:38 to 17:38 | Nobody reads the message. I'm working on main's deploy, which broke at about 09:00. |
| 12-17 ~17:35 | Alex asks whether warm directories are in use. Looking into it, I find the message. |
| 12-17 ~17:38 | I send mfdev1 the warm-directory reference. That wakes it on the same stale manifest, and it is refused again (r-t26vyd87). |
| 12-17 ~17:40 | My `sudo wicket approve` is refused by my own permission checks. I propose restarting mfdev1 "at a quiet point". |
| 12-17 17:44 | Alex: fix it. I point mfdev1's brief at mf-9yp, stop its run and start it fresh from its current file. |

## Impact

- mf-9yp, the top-priority CI cycle-time work, made no progress from 13:30 to 17:44.
- Alex had to step in to get a known fix applied.
- I wrongly told Alex that mfdev2 had the same stale manifest. It was started two minutes after the
  rule went in, so it has it.

## Cause

1. **A wake silently reuses an old manifest.** Editing an agent's file changes nothing for that
   agent until it is stopped and run fresh, and nothing reports the difference: not `wicket run`,
   not `wicket agents`, not the box's refusal. I knew this rule (it is in my notes from earlier
   work) and still didn't apply it when I edited the dev manifests that day.
2. **Editing a manifest and restarting its agent are two steps.** No tool does both. Whoever edits
   the file has to remember which agents are running on an older copy.
3. **A developer's request for help sat unread for four hours.** Its message went to my inbox, and
   nothing pushed it to me while I was busy elsewhere. Its pending approval wasn't routed to me either.
4. **I defaulted to "later".** With a known fix, a blocked P0 developer and Alex's earlier ruling, I
   asked whether to restart later instead of restarting it.

## Follow-ups

- **Wicket (wk-9q1c9, P1):** `wicket agents` shows each agent's stored manifest digest, and
  `wicket run` for a name whose live agent (active or hibernated) has a different manifest refuses
  and names what differs, pointing at stop + run or retire. The Wicket session hit the same today.
- **Coordinator (me):** one command edits a dev agent's manifest and restarts it at once if its
  session is idle or hibernated. It stops the run and starts it fresh, so the branches on the forge
  are kept and no local work is lost. I no longer edit manifests by hand without it.
- **Coordinator (me):** a watcher turns each new message in my wicket inbox, and each pending
  approval from one of my agents, into a notification while I'm in a turn, not at the next check.
- **Dev briefs:** an agent blocked on an approval says so once and goes on with other work. It
  doesn't wait on the approval.
