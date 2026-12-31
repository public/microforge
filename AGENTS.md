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

The project's direction, what it is for and its limits, is in [OVAL.md](OVAL.md).
