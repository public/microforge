#!/usr/bin/env python3
"""Generate the crates section of THIRD-PARTY-NOTICES.md.

Reads `cargo metadata` and `cargo tree -e normal` for the release target
(x86_64-unknown-linux-gnu, the binary published as mf-main; normal dependencies
only, so crates used solely for builds or tests are left out), then reads the
licence files shipped in the matching crates in Cargo's registry and the few
compiled source headers that carry notices of their own.  Where a crate offers
a choice of licences, the one microforge takes is chosen (MIT first, then
Apache-2.0, then the other permissive licences) and only its texts are
included.  A crate with no licence field or no licence file stops the script,
unless it is named in EXCEPTIONS below with the reason.  Identical licence
texts are printed once with every crate and file they belong to.

Usage: scripts/third-party-notices.py [--check] [--target TRIPLE]
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTICES = ROOT / "THIRD-PARTY-NOTICES.md"
BEGIN = "<!-- BEGIN GENERATED CRATES: scripts/third-party-notices.py -->"
END = "<!-- END GENERATED CRATES -->"
DEFAULT_TARGET = "x86_64-unknown-linux-gnu"

# Compiled source files whose licence/copyright is not in the crate's licence
# files (or which carry an extra author's copyright line).  The text is read
# from the file itself so --check notices a changed header or a missing entry.
# If a crate version changes, check its compiled C/assembly headers again.
EXTRA_SOURCE_NOTICES = {
    "zstd-sys": [
        {
            "files": ["zstd/lib/dictBuilder/divsufsort.c", "zstd/lib/dictBuilder/divsufsort.h"],
            "first_line": "libdivsufsort-lite (divsufsort.c and divsufsort.h)",
            "required": [
                "Copyright (c) 2003-2008 Yuta Mori All Rights Reserved.",
                "Permission is hereby granted, free of charge",
                'THE SOFTWARE IS PROVIDED "AS IS"',
            ],
        },
    ],
}

# Crates allowed to lack a licence field or a licence file, with why.  There
# are none today; add `(name, version): "reason"` only after checking that the
# crate's licence really asks for no notice or can be covered another way.
EXCEPTIONS = {}

LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense)", re.IGNORECASE)

# Preferred licences when a crate's expression offers a choice.
PREFERENCE = {
    "MIT": 0,
    "Apache-2.0": 1,
    "BSD-2-Clause": 2,
    "BSD-3-Clause": 2,
    "ISC": 3,
    "Zlib": 4,
    "Unicode-3.0": 5,
    "Apache-2.0 WITH LLVM-exception": 6,
    "0BSD": 7,
    "BSL-1.0": 8,
    "Unlicense": 9,
    "CDLA-Permissive-2.0": 10,
}


def cargo_metadata(target):
    cmd = [
        "cargo", "metadata", "--locked", "--offline",
        "--format-version", "1", "--filter-platform", target,
    ]
    proc = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True)
    if proc.returncode != 0:
        raise SystemExit(
            "third-party-notices: cargo metadata failed:\n"
            + proc.stderr.rstrip()
        )
    return json.loads(proc.stdout)


def normal_dependencies(meta, target):
    """Normal dependencies cargo actually links for target (features and cfg)."""
    cmd = [
        "cargo", "tree", "--locked", "--offline", "-e", "normal",
        "--target", target, "--prefix", "none", "--format", "{p}",
    ]
    proc = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True)
    if proc.returncode != 0:
        raise SystemExit(
            "third-party-notices: cargo tree failed:\n"
            + proc.stderr.rstrip()
        )
    by_key = {(p["name"], p["version"]): p for p in meta["packages"]}
    packages = {p["id"]: p for p in meta["packages"]}
    root = packages[meta["resolve"]["root"]]
    root_key = (root["name"], root["version"])
    chosen = {}
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        m = re.match(r"^(\S+)\s+v(\S+)", line)
        if not m:
            raise SystemExit(f"third-party-notices: cannot read cargo tree line {line!r}")
        key = (m.group(1), m.group(2))
        if key == root_key:
            continue
        if key not in by_key:
            raise SystemExit(f"third-party-notices: cargo tree named unknown package {key}")
        chosen[key] = by_key[key]
    return sorted(
        chosen.values(),
        key=lambda p: (p["name"].lower(), p["name"], p["version"]),
    )

# Parse the small SPDX expressions Cargo permits into alternative sets of
# licence names: OR gives alternatives, AND combines them.
def parse_license(expr):
    tokens = []
    for tok in re.findall(r"\(|\)|[^\s()/]+", expr.replace("/", " OR ")):
        tokens.append(tok)
    pos = 0

    def parse_or():
        nonlocal pos
        left = parse_and()
        while pos < len(tokens) and tokens[pos] == "OR":
            pos += 1
            left = left + parse_and()
        return left

    def parse_and():
        nonlocal pos
        left = parse_atom()
        while pos < len(tokens) and tokens[pos] == "AND":
            pos += 1
            right = parse_atom()
            left = [tuple(a + b) for a in left for b in right]
        return left

    def parse_atom():
        nonlocal pos
        if tokens[pos] == "(":
            pos += 1
            inner = parse_or()
            if pos >= len(tokens) or tokens[pos] != ")":
                raise ValueError(f"unclosed parenthesis in {expr!r}")
            pos += 1
            return inner
        name = tokens[pos]
        pos += 1
        if pos < len(tokens) and tokens[pos] == "WITH":
            pos += 1
            if pos >= len(tokens):
                raise ValueError(f"incomplete WITH in {expr!r}")
            name = name + " WITH " + tokens[pos]
            pos += 1
        return [(name,)]

    result = parse_or()
    if pos != len(tokens):
        raise ValueError(f"cannot parse licence expression {expr!r}")
    return result


def choose_license(expr):
    choices = parse_license(expr)
    def score(choice):
        ranks = sorted((PREFERENCE.get(lic, 100) for lic in choice), reverse=True)
        return tuple(ranks)
    chosen = min(choices, key=score)
    return " AND ".join(chosen), set(chosen)


def classify_license_file(rel, text):
    name = Path(rel).name.lower()
    if name.startswith("notice") or name.startswith("copyright") or "third-party" in name:
        return None
    if "llvm" in name:
        return "Apache-2.0 WITH LLVM-exception"
    if "apache" in name or "boring" in name:
        return "Apache-2.0"
    if "mit" in name and re.search(r"(^|[-_.])mit([-_.]|$)", name):
        return "MIT"
    if "bsd-2" in name:
        return "BSD-2-Clause"
    if "bsd-3" in name or name == "license-bsd":
        return "BSD-3-Clause"
    if "isc" in name or "other-bits" in name:
        return "ISC"
    if "zlib" in name:
        return "Zlib"
    if "unicode" in name:
        return "Unicode-3.0"
    if "0bsd" in name:
        return "0BSD"
    if "boost" in name:
        return "BSL-1.0"
    if "unlicense" in name:
        return "Unlicense"
    if "cdla" in name:
        return "CDLA-Permissive-2.0"
    # Generic LICENSE/COPYING: keep it (it is the crate's notice or the
    # selected licence text), unless its text is a copyleft licence the crate
    # does not choose (zstd-sys ships zstd/COPYING GPLv2 beside BSD).
    if re.search(r"GNU (GENERAL|LESSER|AFFERO) PUBLIC LICENSE|Mozilla Public License|Eclipse Public License", text, re.I):
        return "copyleft-not-chosen"
    return None


def selected_license_files(package, chosen_set):
    crate_dir = Path(package["manifest_path"]).parent
    candidates = set()
    for base, dirs, files in os.walk(crate_dir):
        dirs.sort()
        for name in sorted(files):
            if LICENSE_FILE.match(name):
                path = Path(base) / name
                if path.is_file():
                    candidates.add(path.relative_to(crate_dir).as_posix())
    license_file = package.get("license_file")
    if license_file and (crate_dir / license_file).is_file():
        candidates.add(license_file)

    selected = []
    for rel in sorted(candidates):
        text = (crate_dir / rel).read_text(encoding="utf-8")
        kind = classify_license_file(rel, text)
        if kind == "copyleft-not-chosen":
            continue
        if kind is not None and kind not in chosen_set:
            continue
        selected.append(rel)
    return crate_dir, sorted(candidates), selected


def read_license(crate_dir, rel):
    text = (crate_dir / rel).read_text(encoding="utf-8")
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    return text.rstrip() + "\n"


def leading_block_comment(path, first_line=None, required=(), label=None):
    name = label or str(path)
    try:
        text = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        raise SystemExit(f"third-party-notices: missing compiled source file: {name}")
    except OSError as e:
        raise SystemExit(f"third-party-notices: cannot read {name}: {e}")
    m = re.match(r"\s*/\*(.*?)\*/\s*", text, re.S)
    if not m:
        raise SystemExit(f"third-party-notices: no leading block comment in {name}")
    lines = [re.sub(r"^\s*\*\s?", "", raw).rstrip() for raw in m.group(1).splitlines()]
    while lines and not lines[0].strip():
        lines.pop(0)
    while lines and not lines[-1].strip():
        lines.pop()
    if first_line and lines:
        lines[0] = first_line
    body = "\n".join(lines).rstrip()
    if not body.strip():
        raise SystemExit(f"third-party-notices: empty header in {name}")
    for need in required:
        if need not in body:
            raise SystemExit(f"third-party-notices: header in {name} lacks {need!r}")
    return body + "\n"


def extra_source_entries(package, crate_dir):
    out = []
    key = package["name"]
    for spec in EXTRA_SOURCE_NOTICES.get(key, []):
        for rel in spec["files"]:
            path = crate_dir / rel
            text = leading_block_comment(
                path,
                spec.get("first_line"),
                spec.get("required", ()),
                f"{key} {rel}",
            )
            out.append((package["name"], package["version"], rel, text))
    return out

def collect(meta, target):
    crates = []
    entries = []
    errors = []
    for package in normal_dependencies(meta, target):
        name = package["name"]
        version = package["version"]
        license_field = package.get("license")
        problems = []
        if not license_field:
            problems.append("no licence field")
            chosen_text, chosen_set = license_field or "", set()
        else:
            chosen_text, chosen_set = choose_license(license_field)
        crate_dir, all_files, files = selected_license_files(package, chosen_set)
        if not all_files:
            problems.append("no licence file")
        elif not files:
            problems.append("no licence file for the chosen licence")
        if problems:
            key = (name, version)
            if key in EXCEPTIONS and EXCEPTIONS[key].strip():
                chosen_text = chosen_text or "(exception: " + EXCEPTIONS[key] + ")"
            else:
                errors.append(
                    f"{name} {version}: " + ", ".join(problems)
                    + " (add it to EXCEPTIONS with a reason only if that is right)"
                )
                continue
        crates.append({
            "name": name,
            "version": version,
            "license": chosen_text,
            "files": files,
        })
        for rel in files:
            entries.append((name, version, rel, read_license(crate_dir, rel)))
        entries.extend(extra_source_entries(package, crate_dir))
    if errors:
        raise SystemExit(
            "third-party-notices: incomplete crate licence information:\n  "
            + "\n  ".join(errors)
        )
    for key, reason in EXCEPTIONS.items():
        if not reason.strip():
            raise SystemExit(f"third-party-notices: exception {key} has no reason")
    return crates, entries


RING_CONSTANTS = {
    "SHA256_X86_64": "crypto/fipsmodule/sha/asm/sha256-x86_64.pl",
    "SHA512_X86_64": "crypto/fipsmodule/sha/asm/sha512-x86_64.pl",
    "SHA256_ARMV8": "crypto/fipsmodule/sha/asm/sha256-armv8.pl",
    "SHA512_ARMV8": "crypto/fipsmodule/sha/asm/sha512-armv8.pl",
}


def ring_copyright_lines(meta, crates):
    """Per-file copyright lines in ring's C/perlasm sources and their headers."""
    ring = next((c for c in crates if c["name"] == "ring"), None)
    if ring is None:
        return []
    pkg = next(p for p in meta["packages"] if p["name"] == "ring" and p["version"] == ring["version"])
    crate_dir = Path(pkg["manifest_path"]).parent
    build_path = crate_dir / "build.rs"
    if not build_path.is_file():
        raise SystemExit(f"third-party-notices: missing ring build.rs: {build_path}")
    build = build_path.read_text(encoding="utf-8")
    m = re.search(r"const RING_SRCS: &\[\(&\[&str\], &str\)\] = &\[(.*?)\n\];", build, re.S)
    if not m:
        raise SystemExit("third-party-notices: cannot find ring's RING_SRCS in build.rs")

    entry_re = re.compile(r"\s*\(&\[([^\]]*)\],\s*([^)]+)\)\s*,", re.S)
    body = m.group(1)
    entries = []
    pos = 0
    while pos < len(body):
        mm = entry_re.match(body, pos)
        if mm:
            entries.append((mm.group(1), mm.group(2)))
            pos = mm.end()
            continue
        ws = re.match(r"\s+", body[pos:])
        if ws:
            pos += ws.end()
            continue
        if body.startswith("//", pos):
            nl = body.find("\n", pos)
            pos = len(body) if nl < 0 else nl + 1
            continue
        frag = body[pos:pos + 80].strip().splitlines()[0]
        raise SystemExit(f"third-party-notices: cannot parse ring RING_SRCS entry near {frag!r}")
    if not entries:
        raise SystemExit("third-party-notices: ring's RING_SRCS is empty")

    for archs_text, path_text in entries:
        path = path_text.strip()
        if path.startswith('"') and path.endswith('"') and len(path) >= 2:
            path = path[1:-1]
        elif path in RING_CONSTANTS:
            path = RING_CONSTANTS[path]
        else:
            raise SystemExit(f"third-party-notices: cannot parse ring RING_SRCS path {path_text.strip()!r}")
        if not (crate_dir / path).is_file():
            raise SystemExit(f"third-party-notices: ring RING_SRCS source is missing: {path}")

    suffixes = {".c", ".h", ".S", ".s", ".pl", ".inl"}
    scanned = 0
    lines = {}
    for sub in ("crypto", "include", "third_party"):
        base = crate_dir / sub
        if not base.is_dir():
            raise SystemExit(f"third-party-notices: ring directory is missing: {sub}")
        for path in sorted(base.rglob("*")):
            if not path.is_file() or path.suffix not in suffixes:
                continue
            scanned += 1
            try:
                text = path.read_text(encoding="utf-8")[:8000]
            except OSError as e:
                raise SystemExit(f"third-party-notices: cannot read ring source {path}: {e}")
            for line in text.splitlines():
                if not re.search(r"copyright", line, re.I):
                    continue
                if re.search(r"copyright (notice|holder|law)|copyrighted", line, re.I):
                    continue
                line = line.strip().lstrip("/*# ").rstrip("*/ ").strip()
                if line and re.search(r"copyright|\(c\)", line, re.I):
                    lines.setdefault(line, set()).add(path.relative_to(crate_dir).as_posix())
    if scanned == 0 or not lines:
        raise SystemExit("third-party-notices: ring sources produced no copyright lines")
    return sorted((line, sorted(files)) for line, files in lines.items())

def fence_for(text):
    longest = 0
    for m in re.finditer(r"`+", text):
        longest = max(longest, len(m.group(0)))
    return "`" * max(3, longest + 1)


def generated_section(meta, target):
    crates, entries = collect(meta, target)
    groups = {}
    for name, version, rel, text in entries:
        digest = hashlib.sha256(text.encode("utf-8")).hexdigest()
        group = groups.setdefault(digest, {"text": text, "uses": []})
        group["uses"].append((name, version, rel))

    def use_key(use):
        return (use[0].lower(), use[0], use[1], use[2])

    ordered = sorted(groups.values(), key=lambda g: min(use_key(u) for u in g["uses"]))

    out = []
    out.append("Generated by `scripts/third-party-notices.py` from `cargo metadata`")
    out.append(f"and `cargo tree -e normal --target {target}`, the licence files in")
    out.append("Cargo's registry, and the compiled source headers named here.")
    out.append("Normal dependencies only: crates")
    out.append("reached only through build or dev dependencies are not linked into the")
    out.append("released binary. Where a crate offers a choice of licences, the Licence")
    out.append("column names the one microforge takes.")
    out.append("")
    out.append("### Crates")
    out.append("")
    out.append("| Crate | Version | Licence |")
    out.append("| --- | --- | --- |")
    for c in crates:
        lic = c["license"].replace("|", r"\|")
        out.append(f"| `{c['name']}` | {c['version']} | `{lic}` |")
    out.append("")
    out.append("### Licence texts")
    out.append("")
    out.append("Each distinct text appears once, with every crate and file it comes from.")
    out.append("")
    for i, group in enumerate(ordered, 1):
        text = group["text"]
        uses = sorted(group["uses"], key=use_key)
        names = sorted({Path(rel).name for _, _, rel in uses})
        out.append(f"#### Licence text {i}: {', '.join(names)}")
        out.append("")
        for name, version, rel in uses:
            out.append(f"- `{name}` {version} (`{rel}`)")
        out.append("")
        fence = fence_for(text)
        out.append(f"{fence}text")
        out.append(text.rstrip("\n"))
        out.append(fence)
        out.append("")
    ring_lines = ring_copyright_lines(meta, crates)
    if ring_lines:
        out.append("### ring source copyright lines")
        out.append("")
        out.append("The .c, .h, .S, .s, .pl and .inl files under ring 0.17.14's crypto/,")
        out.append("include/ and third_party/ (the compiled files and the headers they")
        out.append("include) carry these per-file copyright lines (their licence texts")
        out.append("are above):")
        out.append("")
        for line, files in ring_lines:
            out.append("- " + line + " — " + ", ".join(f"`{f}`" for f in files))
        out.append("")
    return "\n".join(out).rstrip("\n") + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail if THIRD-PARTY-NOTICES.md is out of date")
    parser.add_argument("--target", help=f"target triple (default: release target {DEFAULT_TARGET})")
    args = parser.parse_args()

    target = args.target or DEFAULT_TARGET
    section = generated_section(cargo_metadata(target), target)
    doc = NOTICES.read_text(encoding="utf-8")
    if doc.count(BEGIN) != 1 or doc.count(END) != 1:
        raise SystemExit(f"third-party-notices: {NOTICES.name} must contain one BEGIN and one END marker")
    start = doc.index(BEGIN) + len(BEGIN)
    end = doc.index(END)
    if end < start:
        raise SystemExit(f"third-party-notices: END marker is before BEGIN in {NOTICES.name}")
    updated = doc[:start] + "\n" + section + doc[end:]
    if args.check:
        if updated != doc:
            raise SystemExit(f"third-party-notices: {NOTICES.name} is out of date; run scripts/third-party-notices.py")
        print(f"{NOTICES.name}: up to date")
        return
    NOTICES.write_text(updated, encoding="utf-8")
    print(f"wrote {NOTICES.name}")


if __name__ == "__main__":
    main()
