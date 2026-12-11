#!/usr/bin/env python3
"""Wording check for commit messages and CHANGELOG additions.

The repo keeps a neutral tone in commit messages and in CHANGELOG.md. The list
of terms to avoid is not written out anywhere: scripts/wording-hashes.txt holds
SHA-256 hashes of the lowercase terms (and of a few inflected forms). A message
is split into words (also at camelCase, digits stay with the word) and the
hash of each word, and of each pair of neighbouring words joined with "-", is
looked up in that file. Only whole words match, so a longer, different word
(for example an adverb made from a listed adjective) is not a hit.

Identifier patterns are checked too: a listed prefix followed by digits
(for example "ab-123" with a hashed prefix) is a hit.

On a hit the output says only that a term from the list was used, and where
(commit, or file and line). It never prints the term.

--file also accepts one line as it is: the keychain lookup in scripts/release.sh
that reads the updater key password (ALLOWED_FILE_LINES). The entry names that
file and the line's exact text, so the same line in another file, or a changed
version of it in scripts/release.sh, is still reported.

Usage:
  check-wording.py --message-file FILE        commit-msg hook (comment lines ignored)
  check-wording.py --base A --head B          commits in A..B and CHANGELOG.md lines added since the merge base
  check-wording.py --staged-changelog         CHANGELOG.md lines added in the index (pre-commit hook)
  check-wording.py --file PATH [PATH ...]     every line of the given text files
  check-wording.py --stdin                    text on standard input
  printf %s TERM | check-wording.py --hash [--exact]
                                              print the hashes to add for a new term

Commits by bots (name or address with "[bot]") are skipped with --skip-bots:
their text comes from upstream release notes.
Exit status: 0 no hit, 1 hit, 2 usage or git error.
"""
import argparse
import hashlib
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
HASH_FILE = os.path.join(HERE, "wording-hashes.txt")
SECTIONS = ("terms", "pairs", "allowed-pairs", "id-prefixes")

MESSAGE_ERROR = "commit message uses a term from the wording list"
LINE_ERROR = "line uses a term from the wording list"

# (file relative to the repository root, the 1-based line number, the line's exact text). The text is built from
# two pieces so this file does not contain the listed word itself.
ALLOWED_FILE_LINES = (
    ("scripts/release.sh", 277,
     'elif SIGN_PASSWORD=$(sec'
     + 'urity find-generic-password -a "$USER" -s sparkdown-updater-key -w 2>/dev/null); then'),
)

CAMEL = re.compile(r"([a-z0-9])([A-Z])")
WORD = re.compile(r"[a-z0-9]+")
IDENT = re.compile(r"(?<![a-z0-9])([a-z]{2,5})[-_]?([0-9]+)(?![a-z0-9])")


def digest(text):
    return hashlib.sha256(text.lower().encode("utf-8")).hexdigest()


def variants(term, inflect=True):
    """The term and, unless inflect is false, its regular inflected forms."""
    w = term.lower()
    out = {w}
    if not inflect:
        return out
    out |= {w + s for s in ("s", "es", "ed", "d", "ing", "er", "ers", "ion", "ions", "or", "ors")}
    if w.endswith("e"):
        out |= {w[:-1] + "ing", w[:-1] + "ion"}
    if w.endswith("y"):
        out |= {w[:-1] + "ies", w[:-1] + "ied"}
    return out


def load_lists(path=HASH_FILE):
    lists = {name: set() for name in SECTIONS}
    current = None
    with open(path, encoding="utf-8") as f:
        for raw in f:
            line = raw.split("#", 1)[0].strip()
            if not line:
                continue
            if line.startswith("[") and line.endswith("]"):
                current = line[1:-1]
                if current not in lists:
                    raise ValueError(f"unknown section in {path}")
                continue
            if current is None:
                raise ValueError(f"hash outside a section in {path}")
            lists[current].add(line)
    return lists


def uses_listed_term(text, lists):
    spaced = CAMEL.sub(r"\1 \2", text)
    tokens = WORD.findall(spaced.lower())
    covered = set()
    for i in range(len(tokens) - 1):
        h = digest(tokens[i] + "-" + tokens[i + 1])
        if h in lists["pairs"]:
            return True
        if h in lists["allowed-pairs"]:
            covered.update((i, i + 1))
    for i, tok in enumerate(tokens):
        if i not in covered and digest(tok) in lists["terms"]:
            return True
    for m in IDENT.finditer(spaced.lower()):
        if digest(m.group(1)) in lists["id-prefixes"]:
            return True
    return False


def strip_comment_lines(text):
    return "\n".join(l for l in text.splitlines() if not l.startswith("#"))


def git(*args):
    p = subprocess.run(["git", *args], capture_output=True, text=True)
    if p.returncode != 0:
        raise RuntimeError("git " + args[0] + " failed")
    return p.stdout


def parse_added_lines(diff):
    """(line number in the new file, text) for every added line of a -U0 diff."""
    out, n, in_hunk = [], 0, False
    for line in diff.splitlines():
        m = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@", line)
        if m:
            n, in_hunk = int(m.group(1)), True
            continue
        if not in_hunk or line.startswith("\\"):
            continue
        if line.startswith("+"):
            out.append((n, line[1:]))
            n += 1
    return out


def annotate(message):
    print(message)
    if os.environ.get("GITHUB_ACTIONS") == "true":
        print("::error title=Wording::" + message)


def check_range(base, head, lists, skip_bots):
    hits = 0
    fmt = "%H%x1f%an%x1f%ae%x1f%B%x1e"
    for rec in git("log", "--no-merges", "--format=" + fmt, base + ".." + head).split("\x1e"):
        if not rec.strip():
            continue
        sha, name, email, body = rec.strip("\n").split("\x1f", 3)
        if skip_bots and ("[bot]" in name or "[bot]@" in email):
            continue
        if uses_listed_term(body, lists):
            annotate(f"commit {sha.strip()[:7]}: {MESSAGE_ERROR}")
            hits += 1
    try:
        point = git("merge-base", base, head).strip() or base
    except RuntimeError:
        point = base
    diff = git("diff", "-U0", point, head, "--", "CHANGELOG.md")
    for n, text in parse_added_lines(diff):
        if uses_listed_term(text, lists):
            annotate(f"CHANGELOG.md:{n}: {LINE_ERROR}")
            hits += 1
    return hits


def repo_relative(path):
    """The path relative to the repository root (the parent of scripts/), or None outside it."""
    root = os.path.dirname(HERE)
    rel = os.path.relpath(os.path.realpath(path), os.path.realpath(root))
    return None if rel.startswith("..") else rel.replace(os.sep, "/")


def allowed_file_line(path, number, line):
    """True only for an exact (file, line number, text) entry in ALLOWED_FILE_LINES."""
    rel = repo_relative(path)
    return rel is not None and (rel, number, line) in ALLOWED_FILE_LINES


def check_files(paths, lists):
    hits = 0
    for path in paths:
        with open(path, encoding="utf-8", errors="replace") as f:
            for n, raw in enumerate(f, 1):
                line = raw.rstrip("\r\n")  # the line without its ending
                if uses_listed_term(line, lists) and not allowed_file_line(path, n, line):
                    annotate(f"{path}:{n}: {LINE_ERROR}")
                    hits += 1
    return hits


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--message-file")
    ap.add_argument("--base")
    ap.add_argument("--head")
    ap.add_argument("--staged-changelog", action="store_true")
    ap.add_argument("--file", nargs="+")
    ap.add_argument("--stdin", action="store_true")
    ap.add_argument("--hash", action="store_true")
    ap.add_argument("--exact", action="store_true")
    ap.add_argument("--skip-bots", action="store_true")
    ap.add_argument("--hashes", default=HASH_FILE, help="hash list (default: wording-hashes.txt)")
    a = ap.parse_args(argv)

    if a.hash:
        for term in sys.stdin.read().split():
            for v in sorted(variants(term, not a.exact)):
                print(digest(v))
        return 0

    try:
        lists = load_lists(a.hashes)
        if a.message_file:
            with open(a.message_file, encoding="utf-8", errors="replace") as f:
                text = strip_comment_lines(f.read())
            if uses_listed_term(text, lists):
                print("error: " + MESSAGE_ERROR + ". Reword the message and commit again.", file=sys.stderr)
                return 1
            return 0
        if a.stdin:
            if uses_listed_term(sys.stdin.read(), lists):
                print("error: text uses a term from the wording list", file=sys.stderr)
                return 1
            return 0
        if a.file:
            return 1 if check_files(a.file, lists) else 0
        if a.staged_changelog:
            diff = git("diff", "--cached", "-U0", "--", "CHANGELOG.md")
            hits = 0
            for n, text in parse_added_lines(diff):
                if uses_listed_term(text, lists):
                    annotate(f"CHANGELOG.md:{n}: {LINE_ERROR}")
                    hits += 1
            return 1 if hits else 0
        if a.base and a.head:
            return 1 if check_range(a.base, a.head, lists, a.skip_bots) else 0
    except (RuntimeError, OSError, ValueError) as e:
        print(f"error: {e}", file=sys.stderr)
        return 2
    ap.error("give one of --message-file, --base/--head, --staged-changelog, --file, --stdin, --hash")


if __name__ == "__main__":
    sys.exit(main())
