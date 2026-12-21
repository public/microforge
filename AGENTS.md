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
