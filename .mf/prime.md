# Working on microforge

Read by `mf prime` from main (never a branch's copy). The full guide is skills/microforge/SKILL.md.

- **Claim, then branch.** `bd ready`, then `bd update <id> --claim`, and work on
  `agent/<id>-<slug>` from origin/main. Issues are on the shared Beads server, so a claim is seen
  at once.
- **CI decides.** Push, then `mf ci wait <branch>`. Don't weaken tests or edit `.mf/workflows/` to
  get a pass unless the issue asks for exactly that. Run the tests locally first.
- **Own a failed batch.** A `batch_failed` message means a merge-queue batch with your branch
  failed: read its failing jobs. If the failure is your branch's, say so at once:
  `mf own <branch> -m "<why>"`. mf drops your branch and retests the rest, instead of searching for
  the culprit for an hour. Then fix it on your branch and queue it again.
- **Merge your own work.** Review your own diff, wait for your branch's own CI to pass (`mf ci wait
  <branch>`; the queue refuses it before), then `mf merge --queue <branch>`. The queue
  rebases onto main if it moved, reruns CI and fast-forwards. Then close the issue with
  `bd close <id> --reason "<what landed, which commit>"`.
- **Never force-push a branch the queue has.** It may have rebased it on the server: fetch first.
- **No tokens in URLs or files.** Use `MF_TOKEN`, `MF_TOKEN_FILE` or `mf git-credential`.
- **Commit messages say what and why**, in the repo's style, with the issue id in the subject.
