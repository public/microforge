#!/usr/bin/env python3
"""Rewrite microforge's history without its build output and dolt binary (mf-eh3u.1).

    rewrite.py SRC.git OUT [--strip PATH]...

SRC.git is a fresh mirror clone (git clone --mirror) of mf's repo; it is only read. OUT must not
exist; the script writes:

    OUT/new.git           the rewritten bare repo (code refs only, see below)
    OUT/commit-map.txt    "old new" for every code commit, sorted by old id (old = new for a
                          commit nothing changes: main's first commits keep their ids)
    OUT/frontier.txt      the old commits whose id changed while all their parents kept theirs:
                          every changed commit descends from one, and no new commit reaches one,
                          so a push reaching any of them is old history (the push guard's list)
    OUT/ref-map.txt       "old-ref old-id new-ref new-id" for every ref carried
    OUT/report.txt        counts, sizes, the checks and the refs not carried (no addresses)

Code refs, rewritten through one map: refs/heads/* (but __dolt_*), refs/tags/*, refs/mf/base/*,
refs/mf/merged/*, refs/mf/queue/*, plus the code commits only review refs keep alive (each review
event's 2nd parent), kept as refs/mf/rewrite-keep/<new id> until the review refs are rebuilt on
them. refs/mf/base/<id> and refs/mf/merged/<branch>/<id12> are renamed to the new id.
refs/heads/__dolt_remote_info__ is copied unchanged (its own root, no code). Notes, reviews and
the audit log are mf's data, not code: they are not carried here (the plan's steps 2 and 5).

Nothing is changed but the stripped paths (default: target-b5a/ and
deploy/wicket/beads/program/dolt). Commits that become empty are kept, so the count is the same.
No name or address is changed (Alex, 24 Dec): authors and committers stay as they are.

The script then checks itself and exits 1 if any check fails: every old code commit maps to one
new commit and no two share one; the commit count is the same; every commit's headers (author,
committer and their dates, encoding) and message are byte-identical, its parents are the mapped
parents, and its tree differs from the old one only by deleting stripped paths; main's final tree
is identical (mf-j9wr took dolt out of main's tree, so nothing may change it); every ref is its mapped commit; the new repo holds no blob over 50 MB, no stripped path
and no old code commit, and passes git fsck. Running it twice gives the same ids (commits are
content addressed; nothing here depends on time or order).

Uses only git (fast-export | filter | fast-import) and Python's standard library.
"""
import argparse
import hashlib
import os
import subprocess
import sys
import time

DEFAULT_STRIP = ["target-b5a/", "deploy/wicket/beads/program/dolt"]
MAX_BLOB = 50 * 1000 * 1000
CODE_PREFIXES = ("refs/heads/", "refs/tags/", "refs/mf/base/", "refs/mf/merged/", "refs/mf/queue/")
KEEP = "refs/mf/rewrite-keep/"


def git(repo, *args, input=None, check=True):
    p = subprocess.run(["git", "--git-dir", repo, *args], input=input, stdout=subprocess.PIPE,
                       stderr=subprocess.PIPE)
    if check and p.returncode != 0:
        sys.exit(f"rewrite: git {' '.join(args[:3])}: {p.stderr.decode(errors='replace').strip()}")
    return p.stdout


def lines(b):
    return [l for l in b.decode().split("\n") if l]


def unquote(path):
    """fast-export's C-style quoted paths, back to bytes."""
    if not path.startswith(b'"'):
        return path
    s, out, i = path[1:-1], bytearray(), 0
    esc = {ord("n"): 10, ord("t"): 9, ord('"'): 34, ord("\\"): 92, ord("a"): 7, ord("b"): 8,
           ord("f"): 12, ord("r"): 13, ord("v"): 11}
    while i < len(s):
        c = s[i]
        if c == 92:
            n = s[i + 1]
            if 48 <= n <= 55:
                out.append(int(s[i + 1:i + 4], 8))
                i += 4
                continue
            out.append(esc[n])
            i += 2
            continue
        out.append(c)
        i += 1
    return bytes(out)


def stripped(path, strip):
    return any(path == s.rstrip(b"/") or (s.endswith(b"/") and path.startswith(s)) for s in strip)


def filter_stream(src, dst, strip):
    """Copies a fast-export stream, dropping file changes of stripped paths. Returns
    {mark: original id}."""
    marks, mark = {}, None
    while True:
        line = src.readline()
        if not line:
            break
        if line.startswith(b"data "):
            n = int(line[5:])
            dst.write(line)
            dst.write(src.read(n))
            continue
        if line.startswith(b"mark :"):
            mark = line[6:].strip()
        elif line.startswith(b"original-oid ") and mark is not None:
            marks[mark] = line[13:].strip().decode()
            mark = None
        elif line.startswith(b"M "):
            path = unquote(line.rstrip(b"\n").split(b" ", 3)[3])
            if stripped(path, strip):
                continue
        elif line.startswith(b"D "):
            if stripped(unquote(line.rstrip(b"\n")[2:]), strip):
                continue
        elif line[:2] in (b"R ", b"C ") or line.startswith(b"deleteall"):
            sys.exit("rewrite: the export has a rename, copy or deleteall; not expected")
        dst.write(line)
    return marks


def read_objects(repo, ids):
    """Raw commit objects, by id, in one cat-file process."""
    out = git(repo, "cat-file", "--batch", input="".join(i + "\n" for i in ids).encode())
    res, pos = {}, 0
    for i in ids:
        nl = out.index(b"\n", pos)
        head = out[pos:nl].split()
        size = int(head[2])
        res[i] = out[nl + 1:nl + 1 + size]
        pos = nl + 1 + size + 1
    return res


def split_commit(raw):
    head, _, msg = raw.partition(b"\n\n")
    tree, parents, rest = None, [], []
    for h in head.split(b"\n"):
        if h.startswith(b"tree "):
            tree = h[5:].decode()
        elif h.startswith(b"parent "):
            parents.append(h[7:].decode())
        else:
            rest.append(h)
    return tree, parents, b"\n".join(rest), msg


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("src")
    ap.add_argument("out")
    ap.add_argument("--strip", action="append", help="a path (or dir/ prefix) to drop; repeatable")
    a = ap.parse_args()
    t0 = time.time()
    src = os.path.abspath(a.src)
    out = os.path.abspath(a.out)
    if git(src, "rev-parse", "--is-bare-repository").strip() != b"true":
        sys.exit("rewrite: SRC must be a bare mirror clone")
    if os.path.exists(out):
        sys.exit("rewrite: OUT exists; give a new directory")
    strip = [s.encode() for s in (a.strip or DEFAULT_STRIP)]
    os.makedirs(out)
    report = []
    fails = []

    def note(s):
        report.append(s)
        print(s, flush=True)

    def check(ok, what):
        note(("ok    " if ok else "FAIL  ") + what)
        if not ok:
            fails.append(what)

    # The refs: code, the one copied as it is, and what isn't carried.
    refs = {}
    for l in lines(git(src, "for-each-ref", "--format=%(refname) %(objectname) %(objecttype)")):
        r, o, t = l.split()
        refs[r] = (o, t)
    code = {r: o for r, (o, t) in refs.items()
            if r.startswith(CODE_PREFIXES) and not r.startswith("refs/heads/__dolt_")}
    copied = {r: o for r, (o, _) in refs.items() if r.startswith("refs/heads/__dolt_")}
    other = sorted(r for r in refs if r not in code and r not in copied)
    if any(refs[r][1] != "commit" for r in code if not r.startswith("refs/tags/")):
        sys.exit("rewrite: a code ref names something other than a commit")
    review_refs = [r for r in other if r.startswith("refs/mf/reviews")]
    # Code commits only review events keep alive: their 2nd parents.
    keep = set()
    if review_refs:
        for l in lines(git(src, "log", "--format=%P", *review_refs)):
            keep.update(l.split()[1:])
    old_set = set(lines(git(src, "rev-list", *sorted(set(code.values())), *sorted(keep))))
    roots = lines(git(src, "rev-list", "--max-parents=0", *sorted(set(code.values())), *sorted(keep)))
    note(f"source: {len(refs)} refs; {len(code)} code refs, {len(keep)} review parents, "
         f"{len(old_set)} code commits, roots {' '.join(r[:12] for r in roots)}")
    note(f"not carried (mf data, not code): {len(other)} refs: "
         + ", ".join(sorted({'/'.join(r.split('/')[:3]) for r in other})))

    # A scratch repo naming everything to export, borrowing SRC's objects (SRC stays untouched).
    scratch = os.path.join(out, "scratch.git")
    new = os.path.join(out, "new.git")
    for d in (scratch, new):
        subprocess.run(["git", "init", "-q", "--bare", d], check=True)
        with open(os.path.join(d, "objects/info/alternates"), "w") as f:
            f.write(os.path.join(src, "objects") + "\n")
    tx = "".join(f"create {r} {refs[r][0]}\n" for r in code)
    tx += "".join(f"create {KEEP}{k} {k}\n" for k in sorted(keep))
    git(scratch, "update-ref", "--stdin", input=tx.encode())
    exported = sorted(code) + [KEEP + k for k in sorted(keep)]

    # Export (no blob data: the new repo borrows SRC's blobs), filter, import.
    t1 = time.time()
    exp = subprocess.Popen(["git", "--git-dir", scratch, "fast-export", "--no-data", "--show-original-ids",
                            "--reencode=no", "--signed-tags=abort", "--tag-of-filtered-object=abort",
                            "--stdin"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    imp = subprocess.Popen(["git", "--git-dir", new, "fast-import", "--quiet", "--force",
                            "--export-marks=" + os.path.join(out, "marks")], stdin=subprocess.PIPE)
    exp.stdin.write("".join(r + "\n" for r in exported).encode())
    exp.stdin.close()
    mark_orig = filter_stream(exp.stdout, imp.stdin, strip)
    imp.stdin.close()
    if exp.wait() != 0 or imp.wait() != 0:
        sys.exit("rewrite: fast-export or fast-import failed")
    with open(os.path.join(out, "marks")) as f:
        mark_new = dict(l.split() for l in f if l.strip())
    os.remove(os.path.join(out, "marks"))
    note(f"export+import: {time.time() - t1:.1f}s")

    # The map, from fast-export's original ids and fast-import's marks.
    cmap, dup = {}, 0
    for m, o in mark_orig.items():
        n = mark_new.get(":" + m.decode())
        if n is None:
            continue
        if o in cmap and cmap[o] != n:
            dup += 1
        cmap[o] = n
    blobs = {o for o in cmap if o not in old_set}  # none expected with --no-data
    check(not blobs and dup == 0 and set(cmap) == old_set,
          f"every old code commit maps to exactly one new commit ({len(cmap)} of {len(old_set)})")
    check(len(set(cmap.values())) == len(cmap), "no two old commits share a new commit")
    # Commits nothing changes keep their ids (main's first 106, the root among them), so the old
    # root stays in the new history. What marks old history is the FRONTIER: an old commit whose
    # id changed while all its parents kept theirs (a changed root counts). Every changed commit
    # descends from one; the push guard refuses any tip that reaches one.
    changed = {o for o in cmap if cmap[o] != o}
    parents = {}
    for l in lines(git(src, "rev-list", "--parents", *sorted(set(code.values())), *sorted(keep))):
        c, *ps = l.split()
        parents[c] = ps
    frontier = sorted(c for c in changed if not any(p in changed for p in parents[c]))
    children = {}
    for c, ps in parents.items():
        for p in ps:
            children.setdefault(p, []).append(c)
    reach, todo = set(frontier), list(frontier)
    while todo:
        for ch in children.get(todo.pop(), []):
            if ch not in reach:
                reach.add(ch)
                todo.append(ch)
    check(reach == changed, f"the changed old commits are exactly the frontier's descendants "
          f"({len(changed)} changed, {len(cmap) - len(changed)} kept their id, {len(frontier)} frontier)")
    main_old = lines(git(src, "rev-list", "--reverse", "--topo-order", code["refs/heads/main"]))
    touch = set(lines(git(src, "rev-list", code["refs/heads/main"], "--", *[s.decode().rstrip("/") for s in strip])))
    first = next((i for i, c in enumerate(main_old) if c in touch), len(main_old))
    kept_main = sum(1 for c in main_old if cmap[c] == c)
    check(kept_main == first and all(cmap[c] == c for c in main_old[:first]),
          f"main's first {first} commits, before any stripped path, keep their ids ({kept_main} kept)")
    with open(os.path.join(out, "frontier.txt"), "w") as f:
        f.writelines(c + "\n" for c in frontier)

    # Refs: renames, the mapped tips, the keep refs, the copied dolt ref.
    ref_map, tx = [], ""
    for l in lines(git(new, "for-each-ref", "--format=%(refname)")):
        tx += f"delete {l}\n"
    git(new, "update-ref", "--stdin", input=tx.encode())
    tx = ""
    for r in sorted(code):
        o = code[r]
        if r.startswith("refs/tags/"):
            sys.exit("rewrite: tags are not handled yet (there were none); stop and decide")
        n = cmap[o]
        nr = r
        if r.startswith("refs/mf/base/"):
            named = r[len("refs/mf/base/"):]
            if named not in cmap:
                sys.exit(f"rewrite: {r} names a commit outside the map")
            nr = "refs/mf/base/" + cmap[named]
        elif r.startswith("refs/mf/merged/"):
            head, _, id12 = r.rpartition("/")
            if o[:12] != id12:
                sys.exit(f"rewrite: {r} doesn't point at the commit it names")
            nr = f"{head}/{n[:12]}"
        ref_map.append((r, o, nr, n))
        tx += f"create {nr} {n}\n"
    for k in sorted(keep):
        tx += f"create {KEEP}{cmap[k]} {cmap[k]}\n"
    for r, o in copied.items():
        ref_map.append((r, o, r, o))
        tx += f"create {r} {o}\n"
    git(new, "update-ref", "--stdin", input=tx.encode())
    git(new, "symbolic-ref", "HEAD", "refs/heads/main")
    with open(os.path.join(out, "ref-map.txt"), "w") as f:
        f.writelines(" ".join(x) + "\n" for x in ref_map)
    with open(os.path.join(out, "commit-map.txt"), "w") as f:
        f.writelines(f"{o} {cmap[o]}\n" for o in sorted(cmap))
    got = {}
    for l in lines(git(new, "for-each-ref", "--format=%(refname) %(objectname)")):
        r, o = l.split()
        got[r] = o
    want = {nr: n for _, _, nr, n in ref_map}
    want.update({KEEP + cmap[k]: cmap[k] for k in keep})
    check(got == want, f"every ref is its mapped commit ({len(want)} refs, renames included)")

    # Commit by commit: headers, message, parents, tree.
    t2 = time.time()
    olds = sorted(cmap)
    oraw = read_objects(src, olds)
    nraw = read_objects(new, [cmap[o] for o in olds])
    bad_meta = bad_par = 0
    for o in olds:
        ot, op, oh, om = split_commit(oraw[o])
        nt, np_, nh, nm = split_commit(nraw[cmap[o]])
        if oh != nh or om != nm:
            bad_meta += 1
        if np_ != [cmap[p] for p in op]:
            bad_par += 1
    check(bad_meta == 0, f"authors, committers, dates, encoding and messages byte-identical ({bad_meta} differ)")
    check(bad_par == 0, f"every commit's parents are its old parents, mapped ({bad_par} differ)")
    # diff-tree --stdin: "<new> <old>" diffs old -> new; only deletions of stripped paths may appear.
    diff = git(new, "diff-tree", "--stdin", "-r", "-z", "--no-commit-id", "--name-status",
               input="".join(f"{cmap[o]} {o}\n" for o in olds).encode())
    parts = [p for p in diff.split(b"\0") if p]
    bad_tree, dels, i = 0, 0, 0
    while i < len(parts):
        if len(parts[i]) == 40 and all(c in b"0123456789abcdef" for c in parts[i]):
            i += 1  # a commit header line, when diff-tree prints one
            continue
        status, path = parts[i], parts[i + 1]
        i += 2
        if status != b"D" or not stripped(path, strip):
            bad_tree += 1
        else:
            dels += 1
    check(bad_tree == 0 and (dels > 0) == bool(changed),
          f"every tree differs from its old tree only by deleting stripped paths ({dels} deletions, {bad_tree} other changes)")
    om_ = code["refs/heads/main"]
    otree = git(src, "rev-parse", om_ + "^{tree}").strip()
    ntree = git(new, "rev-parse", cmap[om_] + "^{tree}").strip()
    if otree == ntree:
        check(True, f"main's final tree is identical ({ntree.decode()[:12]})")
    else:
        lost = lines(git(new, "diff-tree", "-r", "--name-only", om_, cmap[om_]))
        check(False, f"main's final tree is identical: NO, it loses {len(lost)} stripped path(s): {', '.join(lost)}")
    note(f"commit checks: {time.time() - t2:.1f}s")

    # Own the objects, drop the borrowed ones, then look at everything left.
    t3 = time.time()
    git(new, "repack", "-a", "-d", "-f", "-q")
    os.remove(os.path.join(new, "objects/info/alternates"))
    subprocess.run(["rm", "-rf", scratch], check=True)
    fsck = subprocess.run(["git", "--git-dir", new, "fsck", "--full", "--no-dangling", "--no-progress"],
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    check(fsck.returncode == 0, "git fsck --full on the new repo, standalone")
    new_count = len(lines(git(new, "rev-list", "--all")))
    check(new_count == len(old_set) + len(set(lines(git(src, "rev-list", *copied.values())))),
          f"commit count: {new_count} new, {len(old_set)} code + the copied dolt ref's")
    objs = git(new, "rev-list", "--all", "--objects")
    batch = git(new, "cat-file", "--batch-check=%(objectname) %(objecttype) %(objectsize)",
                input=b"\n".join(l.split(b" ", 1)[0] for l in objs.split(b"\n") if l) + b"\n")
    big = [l for l in lines(batch) if l.split()[1] == "blob" and int(l.split()[2]) > MAX_BLOB]
    check(not big, f"no blob over {MAX_BLOB // 1000000} MB ({len(big)})")
    paths = [l.split(b" ", 1)[1] for l in objs.split(b"\n") if b" " in l]
    # a stripped path, or anything below it (a whole-name match: target-b5a-foo is not target-b5a/)
    bad_paths = sum(1 for p in paths if stripped(p, strip)
                    or any(p == s.rstrip(b"/") or p.startswith(s.rstrip(b"/") + b"/") for s in strip))
    check(bad_paths == 0, f"no stripped path anywhere in the new repo ({bad_paths})")
    new_all = set(lines(git(new, "rev-list", "--all")))
    check(not (new_all & changed), "no changed old commit, so no frontier commit, is in the new repo or reached by it")
    size = subprocess.run(["du", "-sk", new], stdout=subprocess.PIPE).stdout.split()[0].decode()
    ssize = subprocess.run(["du", "-sk", src], stdout=subprocess.PIPE).stdout.split()[0].decode()
    note(f"repack+fsck+scan: {time.time() - t3:.1f}s; size {int(ssize) // 1024} MB -> {int(size) // 1024} MB")

    with open(os.path.join(out, "commit-map.txt"), "rb") as f:
        msha = hashlib.sha256(f.read()).hexdigest()
    note(f"main {om_} -> {cmap[om_]}")
    note(f"commit-map.txt sha256 {msha}")
    note(f"total {time.time() - t0:.1f}s; {'FAILED: ' + '; '.join(fails) if fails else 'all checks passed'}")
    with open(os.path.join(out, "report.txt"), "w") as f:
        f.write("\n".join(report) + "\n")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
