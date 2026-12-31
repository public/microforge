# Working on microforge

Ready a clone in this order:

1. Clone the repository:
   ```sh
   git -c credential.helper='!mf git-credential' clone "$MF_URL/git/microforge.git"
   cd microforge
   ```
2. Run `mf setup`: it enables this repository's credential helper and installs its own hooks.
3. Run `fp install-hooks`: it writes marked sections into whatever `core.hooksPath` points at, beside existing hooks.

Then read [skills/microforge/SKILL.md](skills/microforge/SKILL.md) for the rest.

UI here is built on ma, in `assets/ma/`: before you build or change a screen read its `docs/how-to/build-a-screen.md`, and before you show it review it with its design review skill, `skills/ma-design-review/SKILL.md`. Run `scripts/ma-behind.sh` first: it says how far that copy is behind ma. (`DESIGN.md` at this repository's root is mf's own design, how the forge works; `assets/ma/DESIGN.md` is ma's tokens.)

## Project direction: microforge

What this project is for, and its limits. The operator's text: the coordinator decides by it what is worth doing. Lines ending in "(assumed)" are the coordinator's guess; nobody has said them yet.

### Purpose and outcomes

1. A small git forge for people who work with coding agents: it tests, reviews and merges what agents push; people decide what matters and can sign it.
2. Others can use it: steady progress on docs, onboarding, usability and polish.
3. mf shows everything about a change itself: runs wherever they ran, logs, commits, review comments, code.
4. Agents get from a push to a merge without a person or coordinator in between, except where a person must sign. (assumed)
5. A new version never puts users' work at risk.

When they compete, our own daily work with mf (3 and 4) comes first, with one place kept for 2. (assumed)

### Policy and limits

- main moves only by a merge whose tests passed; no token can push to it.
- What a person must approve takes their passkey; being signed in is never enough.
- mf serves several people.
- Branches are archived, never deleted. CI logs and test reports are kept.
- Automated tests never call a real model.
- Small visible changes to a known page go in on the design review alone. A person is asked about a new page or part, a page that clearly looks or works differently, a changed way of doing something, anything taken away, and what becomes public for the first time. In doubt, ship it and show it in the summary: it can be changed back.
- Take the simple version first; add no rule nobody asked for.
- Security faults stay out of public branches, commits and issues until the fix is live.

### Not wanted

- A forge for teams where people write most of the code.
- Names, hosts or settings of one particular installation in this repository, beyond a clean example.

### Not now

- Taking in pull requests from GitHub; issues of its own. (assumed)
