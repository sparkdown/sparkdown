#!/usr/bin/env python3
"""Release notes for one SparkDown version, from CHANGELOG.md.

Every version entry in CHANGELOG.md opens with a Highlights section:

    ## [0.4.9] — 2026-12-07

    ### Highlights

    - three to five plain-language bullets
    - ...

    **Before you update:** an optional line, only when users must do
    something first.

    ### Fixed
    ...

The GitHub release body, the `notes` of latest.json (shown in the app's
update prompt) and the What's new entry on sparkdown.dev all come from that
section, through this script:

    release-notes.py 0.4.9 highlights   # the section itself (markdown)
    release-notes.py 0.4.9 body         # release body: Highlights, then all changes
    release-notes.py 0.4.9 latest       # latest.json "notes"
    release-notes.py 0.4.9 html         # the What's new <article>
    release-notes.py 0.4.9 date         # the entry's date (America/Chicago)
    release-notes.py 0.4.9 whats-new website/whats-new/index.html
                                        # add or replace that version's entry
    release-notes.py --check            # every entry has a valid Highlights section

The date of an entry is the release date in America/Chicago (Central Time),
as written in CHANGELOG.md. An entry dated "Unreleased" gets today's date in
that zone. Options: --changelog PATH (default: CHANGELOG.md next to scripts/).
"""
import argparse
import datetime
import html
import re
import sys
from pathlib import Path

REPO = "sparkdown/sparkdown"
ZONE = "America/Chicago"
MIN_BULLETS, MAX_BULLETS = 3, 5
BEFORE = "**Before you update:**"
ENTRY = re.compile(r"^## \[(?P<version>[^\]]+)\](?:\s*[—–-]\s*(?P<date>\S.*?))?\s*$")
MONTHS = ["January", "February", "March", "April", "May", "June", "July",
          "August", "September", "October", "November", "December"]


class NotesError(Exception):
    pass


def today_central() -> datetime.date:
    try:
        from zoneinfo import ZoneInfo
        return datetime.datetime.now(ZoneInfo(ZONE)).date()
    except Exception as e:  # no tz database: say so instead of guessing
        raise NotesError(f"cannot read the {ZONE} time zone ({e}); pass a dated entry")


def parse_entries(text: str) -> list[dict]:
    """[{version, date, lines}] in file order; lines exclude the ## line."""
    entries: list[dict] = []
    for line in text.splitlines():
        m = ENTRY.match(line)
        if m:
            entries.append({"version": m["version"], "date": (m["date"] or "").strip(), "lines": []})
        elif line.startswith("## "):
            entries.append({"version": None, "date": "", "lines": []})
        elif entries:
            entries[-1]["lines"].append(line)
    return [e for e in entries if e["version"]]


def sections(lines: list[str]) -> list[tuple[str, list[str]]]:
    """[(### title or '', lines)] of one entry."""
    out: list[tuple[str, list[str]]] = [("", [])]
    for line in lines:
        if line.startswith("### "):
            out.append((line[4:].strip(), []))
        else:
            out[-1][1].append(line)
    return out


def trim(lines: list[str]) -> list[str]:
    while lines and not lines[0].strip():
        lines = lines[1:]
    while lines and not lines[-1].strip():
        lines = lines[:-1]
    return lines


def highlights(entry: dict) -> dict:
    """{bullets: [...], before: str|None, rest: [lines after Highlights]}"""
    secs = sections(entry["lines"])
    lead, real = secs[0], secs[1:]
    v = entry["version"]
    if trim(lead[1]):
        raise NotesError(f"{v}: text before ### Highlights")
    if not real or real[0][0] != "Highlights":
        raise NotesError(f"{v}: the entry does not open with ### Highlights")
    bullets: list[str] = []
    before = None
    for line in trim(real[0][1]):
        if not line.strip():
            continue
        if line.startswith("- "):
            if before is not None:
                raise NotesError(f"{v}: a bullet after the Before you update line")
            bullets.append(line[2:].strip())
        elif line.startswith("  ") and bullets and before is None:
            bullets[-1] += " " + line.strip()
        elif line.startswith(BEFORE):
            if before is not None:
                raise NotesError(f"{v}: more than one Before you update line")
            before = line[len(BEFORE):].strip()
            if not before:
                raise NotesError(f"{v}: an empty Before you update line")
        elif before is not None and line.startswith("  "):
            before += " " + line.strip()
        else:
            raise NotesError(f"{v}: unexpected line in Highlights: {line!r}")
    if not MIN_BULLETS <= len(bullets) <= MAX_BULLETS:
        raise NotesError(f"{v}: Highlights has {len(bullets)} bullets, needs {MIN_BULLETS} to {MAX_BULLETS}")
    rest: list[str] = []
    for title, body in real[1:]:
        rest += [f"### {title}", *body]
    return {"bullets": bullets, "before": before, "rest": trim(rest)}


def entry_date(entry: dict) -> datetime.date:
    d = entry["date"]
    if not d or d.lower() == "unreleased":
        return today_central()
    try:
        return datetime.date.fromisoformat(d)
    except ValueError:
        raise NotesError(f"{entry['version']}: date {d!r} is not YYYY-MM-DD")


def find(entries: list[dict], version: str) -> dict:
    version = version.removeprefix("v")
    hits = [e for e in entries if e["version"] == version]
    if not hits:
        raise NotesError(f"no CHANGELOG entry for {version}")
    if len(hits) > 1:
        raise NotesError(f"{len(hits)} CHANGELOG entries for {version}")
    return hits[0]


def release_url(version: str) -> str:
    return f"https://github.com/{REPO}/releases/tag/v{version}"


def md_highlights(h: dict) -> str:
    out = [f"- {b}" for b in h["bullets"]]
    if h["before"]:
        out += ["", f"{BEFORE} {h['before']}"]
    return "\n".join(out)


def md_body(h: dict) -> str:
    out = "## Highlights\n" + md_highlights(h) + "\n"
    if h["rest"]:
        out += "\n## All changes\n\n" + "\n".join(h["rest"]) + "\n"
    return out


def md_latest(h: dict) -> str:
    # The app shows this in its update prompt, with a "Full release notes"
    # link of its own.
    return "## Highlights\n" + md_highlights(h)


def inline_html(text: str) -> str:
    """Markdown inline (**bold**, `code`, [label](url)) to HTML, escaped."""
    out = []
    pos = 0
    pattern = re.compile(r"\*\*(.+?)\*\*|`([^`]+)`|\[([^\]]+)\]\((https://[^)\s]+)\)")
    for m in pattern.finditer(text):
        out.append(html.escape(text[pos:m.start()], quote=False))
        if m.group(1) is not None:
            out.append(f"<b>{inline_html(m.group(1))}</b>")
        elif m.group(2) is not None:
            out.append(f"<code>{html.escape(m.group(2), quote=False)}</code>")
        else:
            out.append(f'<a href="{html.escape(m.group(4))}">{html.escape(m.group(3), quote=False)}</a>')
        pos = m.end()
    out.append(html.escape(text[pos:], quote=False))
    return "".join(out)


def anchor(version: str) -> str:
    return "v" + re.sub(r"[^0-9A-Za-z]+", "-", version)


def article_html(version: str, h: dict, date: datetime.date) -> str:
    a = anchor(version)
    human = f"{MONTHS[date.month - 1]} {date.day}, {date.year}"
    lines = [
        f'    <article class="release" aria-labelledby="{a}">',
        f'      <h2 class="line" data-md="##" id="{a}">SparkDown {html.escape(version)}</h2>',
        f'      <p class="date"><time datetime="{date.isoformat()}">{human}</time></p>',
        '      <ul class="md">',
        *[f"        <li>{inline_html(b)}</li>" for b in h["bullets"]],
        "      </ul>",
    ]
    if h["before"]:
        lines.append(f'      <p class="note"><b>Before you update:</b> {inline_html(h["before"])}</p>')
    lines += [
        f'      <p class="full-notes"><a href="{release_url(version)}" target="_blank" '
        f'rel="noopener noreferrer">Full release notes for {html.escape(version)} on GitHub</a></p>',
        "    </article>",
    ]
    return "\n".join(lines)


ARTICLE = re.compile(r'    <article class="release" aria-labelledby="(?P<id>[^"]+)">\n.*?\n    </article>\n', re.S)


def write_whats_new(page: Path, version: str, article: str) -> str:
    text = page.read_text()
    a = anchor(version)
    for m in ARTICLE.finditer(text):
        if m["id"] == a:
            new = text[:m.start()] + article + "\n" + text[m.end():]
            if new != text:
                page.write_text(new)
                return "replaced"
            return "unchanged"
    first = ARTICLE.search(text)
    if not first:
        raise NotesError(f"{page}: no <article class=\"release\"> to insert before")
    page.write_text(text[:first.start()] + article + "\n\n" + text[first.start():])
    return "added"


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("version", nargs="?")
    ap.add_argument("format", nargs="?", default="highlights",
                    choices=["highlights", "body", "latest", "html", "date", "whats-new"])
    ap.add_argument("page", nargs="?", help="whats-new: the What's new page to update")
    ap.add_argument("--changelog", default=str(Path(__file__).resolve().parent.parent / "CHANGELOG.md"))
    ap.add_argument("--check", action="store_true", help="check every entry")
    args = ap.parse_args(argv)
    try:
        entries = parse_entries(Path(args.changelog).read_text())
        if args.check:
            seen: set[str] = set()
            problems = []
            for e in entries:
                if e["version"] in seen:
                    problems.append(f"{e['version']}: listed twice")
                seen.add(e["version"])
                try:
                    highlights(e)
                    entry_date(e)
                except NotesError as err:
                    problems.append(str(err))
            for p in problems:
                print(f"release-notes: {p}", file=sys.stderr)
            if not entries:
                print("release-notes: no version entries found", file=sys.stderr)
                return 1
            if not problems:
                print(f"release-notes: {len(entries)} entries OK")
            return 1 if problems else 0
        if not args.version:
            ap.error("a version is needed (or --check)")
        e = find(entries, args.version)
        h = highlights(e)
        v = e["version"]
        if args.format == "highlights":
            print(md_highlights(h))
        elif args.format == "body":
            sys.stdout.write(md_body(h))
        elif args.format == "latest":
            print(md_latest(h))
        elif args.format == "html":
            print(article_html(v, h, entry_date(e)))
        elif args.format == "date":
            print(entry_date(e).isoformat())
        elif args.format == "whats-new":
            if not args.page:
                ap.error("whats-new needs the page path")
            print(write_whats_new(Path(args.page), v, article_html(v, h, entry_date(e))))
        return 0
    except NotesError as err:
        print(f"release-notes: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
