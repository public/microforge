// Loaded by NODE_OPTIONS into every node process of a fetch box's `npm ci` (mf-zumk; written
// beside the checkout, never in it). npm runs another npm inside itself to prepare a git
// dependency, and only a flag on the command line holds there whatever any .npmrc says, so each
// npm gets these flags. No other node script runs under it.
"use strict";
const fs = require("fs");
const path = require("path");

const script = process.argv[1];
// `node -e` has no script file.
if (script !== undefined) {
  let real = "";
  try {
    real = fs.realpathSync(script);
  } catch {}
  if (real !== process.env.MF_NPM_CLI) {
    fs.writeSync(2, `microforge: the fetch box runs no node script but npm's own, and this one is ${script}\n`);
    process.exit(97);
  }
  const flags = [
    "--ignore-scripts=true",
    "--git=git",
    `--node-options=--require=${JSON.stringify(__filename)} --no-deprecation`,
    // An .npmrc's `global=true` or `location=global` would install globally: either of the next
    // two alone stops it, the other is a second lock.
    "--global=false",
    "--location=user",
  ];
  // .npm-outside, which mf writes beside this file, is empty: nothing mf read names a git
  // dependency. npm still clones one a lockfile lacks before it says the two don't match, so it is
  // told to fetch none. An npm without the option ignores it.
  if (fs.readFileSync(path.join(__dirname, ".npm-outside"), "utf8") === "") flags.push("--allow-git=none");
  // No npm here is given a `--`.
  process.argv.push(...flags);
}
