# Use ma in an app

Put ma in an app, lead the app's agents to it, and run ma's page checks in the app's tests. ma
offers these; the app decides which it takes.

## Install it, or copy it

**Install** it with npm, from [ma's repository](https://github.com/public/ma) or from a packed `ma-<version>.tgz` (`npm pack` in ma):

```sh
npm install "git+https://github.com/public/ma.git"    # or: npm install ./ma-<version>.tgz
```

**Or copy** the stylesheet, fonts, page checks and docs into a folder of the app. The elements and
components (`<ma-row>` and the rest) need the install. In a clone of ma at the commit you want, run
`npm install` (it builds `dist/`), then copy:

- `src/ma.css`, `src/styles/` and `src/fonts/` to `ma.css`, `styles/` and `fonts/` at the top of
  your folder;
- `dist/core/checks.js` (and `checks.d.ts`, for TypeScript) to `core/`;
- `docs/reference/`, `docs/how-to/`, `docs/tutorials/`, `docs/explanation/*.md`, `skills/`,
  `LICENSE` and `DESIGN.md` to the same places as in ma.

An app that copies ma's built files and uses light ink (`ma/ink/lite`) must also copy Wet Ink's `src/` folder
and `LICENSE`, from `node_modules/wet-ink/` to a folder of their own, and map `wet-ink/svg` (in its import map or
bundler) to that folder's `src/renderer/svg/lite.js`.

Write down the commit you copied (`git rev-parse HEAD`). To see how far the copy is behind, in an
up-to-date clone of ma:

```sh
git rev-list --count <commit>..origin/main
```

## Lead the app's agents to it

Put this line in the app's `AGENTS.md`. For a copy, write your folder in place of
`node_modules/ma/`.

```markdown
UI here is built on ma, in `node_modules/ma/`: before you build or change a screen read its `docs/how-to/build-a-screen.md`, and before you show it review it with its design review skill, `skills/ma-design-review/SKILL.md`.
```

## Show the skill in an agent's skill list

Link ma's skill into the app's skills folder; don't copy it, so that its links keep working and it
stays as new as your ma. Claude Code looks for a repository's skills in `.claude/skills`, pi in
`.agents/skills` (and `.pi/skills`), once you trust the project. From the app's root, for whichever
you use, with your folder in place of `node_modules/ma` for a copy:

```sh
mkdir -p .claude/skills .agents/skills
ln -s ../../node_modules/ma/skills/ma-design-review .claude/skills/
ln -s ../../node_modules/ma/skills/ma-design-review .agents/skills/
```

## Run the page checks in your tests

In a browser test, render the screen with `ma.css` loaded, at 390 px and at a wide width:

```js
import { checkPage } from 'ma/core/checks.js';   // a copy: the path to its core/checks.js
expect(checkPage().map(f => f.detail)).to.deep.equal([]);
```

What it checks and how to mark a deliberate break: [core reference](../reference/core.md).
