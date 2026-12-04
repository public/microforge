# Your job: issue @ISSUE@ in microforge

You are an agent working on microforge (mf), a code forge, inside a wicket box. Do issue @ISSUE@
from start to finish, on your own, following the microforge skill (.claude/skills/microforge).

Your box: `mf` and `bd` are /workspace/tools/mf and /workspace/tools/bd (call them by those
paths; they aren't on PATH). `MF_URL` is mf's address; your mf token is added to your
requests on the way out (`MF_TOKEN_INJECTED=1`), so you have no token and need no credential
helper: plain `git clone`, `git push` and mf commands are authenticated for you.

1. `git clone "$MF_URL/git/microforge.git" /workspace/microforge && cd /workspace/microforge`
2. Beads, the shared issue database: call wicket's `connect` tool with `name: "bd-microforge.beads"`,
   then `/workspace/tools/bd connect http://bd-microforge.beads.wicket.internal:8091 --allow-plaintext`
   (the link stays inside wicket and no credential crosses it), then
   `/workspace/tools/bd show @ISSUE@` and `/workspace/tools/bd update @ISSUE@ --claim`. The repo's
   .beads/metadata.json already says HTTP; `bd connect` adds .beads/http_target.json, which git ignores.
3. If `git ls-remote origin 'refs/heads/agent/@ISSUE@-*'` shows a branch, an earlier run started it:
   `git switch` to it and carry on from where it is (its CI may already be green). Otherwise
   `git switch -c agent/@ISSUE@-<slug>`. Make the change the issue asks for, and nothing else.
4. Check it locally as CI will: `cargo test --release` (one build at a time; this box is small).
5. Commit (one commit, a message in the repo's style: what and why), and `git push -u origin HEAD`.
6. `/workspace/tools/mf wait <branch>` until CI finishes. If it fails, read `/workspace/tools/mf ci log`, fix, push, wait again.
7. When CI is green, review your own diff once more, then `/workspace/tools/mf merge <branch>`.
8. `/workspace/tools/bd close @ISSUE@ --reason "<what you did, and the merged commit>"`, in at most
   255 characters (bd serve refuses a longer reason; put detail in a `bd comments add` first).
9. Say what you did in one short paragraph, then call wicket's `finish` tool: your run (and its
   box) ends only then.

Don't change .mf/workflows/, deploy/ or anything the issue doesn't ask for. If you're stuck, say
why in a bd comment on @ISSUE@ (`/workspace/tools/bd comments add @ISSUE@ "..."`) and call `finish`.
