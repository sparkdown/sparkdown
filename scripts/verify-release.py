#!/usr/bin/env python3
"""Post-release verifier: check what users get after a release is published.

    verify-release.py VERSION [--wait SECONDS] [--interval SECONDS]
                      [--optional PLATFORM[,PLATFORM]] [--facts-out FILE]
                      [--list-expected]

VERSION is X.Y.Z (a leading v is fine). Every check below must pass or the
script exits 1 and prints one FAIL line per mismatch:

  release   the tag is the GitHub "latest" release, published, not a draft
  assets    every installer the package workflows attach is on the release,
            and every updater asset has its .sig file
  hashes    every asset is downloaded and hashed; sizes match the API
  sums      SHA256SUMS lists every asset with the hash we computed
  sigs      every .sig carries the key id of src-tauri/updater-pubkey.txt and
            verifies (ed25519 over the BLAKE2b hash of the file)
  manifest  releases/latest/download/latest.json lists this version and, for
            every platform, the asset URL, the .sig text and the size
  site      the download links on the website point at this version's assets
            and the What's new page has an entry for it
  facts     facts.json is derived from the release assets; every "N MB" on
            the site matches it
  cask      the Homebrew cask in the tap shows this version and the DMG hash;
            a missing cask is a failure

The release is the source of truth. The site, the tap and the manifest are
often updated a few minutes after publishing, so --wait keeps re-running the
whole check (hashes are cached) until it passes or the time is up.

Platforms for --optional: macos, linux, windows. An optional platform may be
missing from the release and from latest.json; if present it is still checked.

Environment (all optional): SPARKDOWN_REPO, SPARKDOWN_TAP, SPARKDOWN_SITE,
GITHUB_API_URL, SPARKDOWN_WEB_URL, SPARKDOWN_PUBKEY, GITHUB_TOKEN or GH_TOKEN
(only sent to the API host), SPARKDOWN_ALLOW_HTTP=1 (local test servers).
Standard library only.
"""
import argparse
import base64
import hashlib
import importlib.util
import json
import os
import re
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

sys.dont_write_bytecode = True  # keep scripts/ free of cache files

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPO = os.environ.get("SPARKDOWN_REPO", "sparkdown/sparkdown")
TAP = os.environ.get("SPARKDOWN_TAP", "sparkdown/homebrew-tap")
API = os.environ.get("GITHUB_API_URL", "https://api.github.com").rstrip("/")
WEB = os.environ.get("SPARKDOWN_WEB_URL", "https://github.com").rstrip("/")
PUBKEY_PATH = os.environ.get("SPARKDOWN_PUBKEY", os.path.join(ROOT, "src-tauri", "updater-pubkey.txt"))
CASK_PATH = "Casks/sparkdown.rb"

# One row per installer the package workflows attach to a release
# (.github/workflows/{linux,macos,windows}-package.yml; scripts/tests/verify-release.sh
# fails when a workflow attaches a file kind that is not listed here).
#   name      file name for version {v}
#   platform  group for --optional
#   signed    the updater needs a .sig next to it
#   updater   key of that file in latest.json, if any
#   linked    the website's download buttons link it
ASSETS = [
    {"name": "SparkDown_{v}_aarch64.dmg", "platform": "macos", "signed": False, "updater": None, "linked": True},
    {"name": "SparkDown_{v}_aarch64.app.tar.gz", "platform": "macos", "signed": True, "updater": "darwin-aarch64", "linked": False},
    {"name": "SparkDown_{v}_amd64.AppImage", "platform": "linux", "signed": True, "updater": "linux-x86_64", "linked": True},
    {"name": "SparkDown_{v}_amd64.deb", "platform": "linux", "signed": False, "updater": None, "linked": True},
    {"name": "SparkDown_{v}_x64-setup.exe", "platform": "windows", "signed": True, "updater": "windows-x86_64", "linked": True},
]
# Written by scripts/release.sh and the checksums workflow; never listed in SHA256SUMS.
META_ASSETS = ("latest.json", "SHA256SUMS")
# Attached by no release workflow today (built as a workflow artifact only).
KNOWN_EXTRA_SUFFIXES = (".pkg.tar.zst",)
DMG = ASSETS[0]["name"]

_spec = importlib.util.spec_from_file_location("site_dmg_size", os.path.join(os.path.dirname(os.path.abspath(__file__)), "site-dmg-size.py"))
site_dmg_size = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(site_dmg_size)


# ---------------------------------------------------------------- http

class FetchError(Exception):
    pass


def _request(url, accept=None):
    headers = {"User-Agent": "sparkdown-verify-release", "Accept": accept or "*/*"}
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    if token and url.startswith(API + "/"):
        headers["Authorization"] = "Bearer " + token
    return urllib.request.Request(url, headers=headers)


def _open(url, accept=None, tries=3):
    """urlopen with a few retries on network errors and 5xx. 4xx is final."""
    last = None
    for i in range(tries):
        try:
            return urllib.request.urlopen(_request(url, accept), timeout=60)
        except urllib.error.HTTPError as e:
            if e.code < 500:
                raise FetchError(f"HTTP {e.code} for {url}") from None
            last = f"HTTP {e.code} for {url}"
        except (urllib.error.URLError, OSError) as e:
            last = f"{e} for {url}"
        time.sleep(1 + i)
    raise FetchError(last)


def get_bytes(url, accept=None):
    with _open(url, accept) as r:
        return r.read()


def get_json(url):
    return json.loads(get_bytes(url, "application/vnd.github+json"))


def get_hashes(url):
    """Stream a download; return (size, sha256 hex, blake2b-512 digest)."""
    sha, b2, size = hashlib.sha256(), hashlib.blake2b(digest_size=64), 0
    with _open(url) as r:
        while True:
            chunk = r.read(1 << 20)
            if not chunk:
                break
            sha.update(chunk)
            b2.update(chunk)
            size += len(chunk)
    return size, sha.hexdigest(), b2.digest()


# ------------------------------------------------------- ed25519 verify
# RFC 8032 section 6 reference verification, so the check needs no packages.

_P = 2**255 - 19
_Q = 2**252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P
_I = pow(2, (_P - 1) // 4, _P)


def _add(a, b):
    A = (a[1] - a[0]) * (b[1] - b[0]) % _P
    B = (a[1] + a[0]) * (b[1] + b[0]) % _P
    C = 2 * a[3] * b[3] * _D % _P
    D = 2 * a[2] * b[2] % _P
    E, F, G, H = B - A, D - C, D + C, B + A
    return (E * F % _P, G * H % _P, F * G % _P, E * H % _P)


def _mul(s, pt):
    r = (0, 1, 1, 0)
    while s > 0:
        if s & 1:
            r = _add(r, pt)
        pt = _add(pt, pt)
        s >>= 1
    return r


def _same(a, b):
    return (a[0] * b[2] - b[0] * a[2]) % _P == 0 and (a[1] * b[2] - b[1] * a[2]) % _P == 0


def _x_from_y(y, sign):
    if y >= _P:
        return None
    x2 = (y * y - 1) * pow(_D * y * y + 1, _P - 2, _P)
    if x2 == 0:
        return None if sign else 0
    x = pow(x2, (_P + 3) // 8, _P)
    if (x * x - x2) % _P:
        x = x * _I % _P
    if (x * x - x2) % _P:
        return None
    return _P - x if (x & 1) != sign else x


def _decode(s):
    y = int.from_bytes(s, "little")
    sign, y = y >> 255, y & ((1 << 255) - 1)
    x = _x_from_y(y, sign)
    return None if x is None else (x, y, 1, x * y % _P)


_GY = 4 * pow(5, _P - 2, _P) % _P
_GX = _x_from_y(_GY, 0)
_BASE = (_GX, _GY, 1, _GX * _GY % _P)


def ed25519_verify(public, msg, sig):
    if len(public) != 32 or len(sig) != 64:
        return False
    A, R = _decode(public), _decode(sig[:32])
    s = int.from_bytes(sig[32:], "little")
    if A is None or R is None or s >= _Q:
        return False
    h = int.from_bytes(hashlib.sha512(sig[:32] + public + msg).digest(), "little") % _Q
    return _same(_mul(s, _BASE), _add(R, _mul(h, A)))


def parse_key_file(b64_text, alg, size):
    """Tauri key/signature files are base64 of a minisign text file. Returns
    (key id, payload, lines): the second line carries alg + key id + payload."""
    lines = base64.b64decode(b64_text.strip()).decode().splitlines()
    raw = base64.b64decode(lines[1])
    if raw[:2] != alg or len(raw) != 10 + size:
        raise ValueError(f"unexpected key or signature layout (tag {raw[:2]!r}, {len(raw)} bytes)")
    return raw[2:10], raw[10:], lines


def check_signature(sig_text, pub_text, blake2b_digest):
    """Return None when the signature is good, else a short reason."""
    try:
        pub_id, pub, _ = parse_key_file(pub_text, b"Ed", 32)
        kid, sig, lines = parse_key_file(sig_text, b"ED", 64)
    except Exception as e:
        return f"unreadable ({e})"
    if kid != pub_id:
        return f"key id {kid.hex()} is not the app's key {pub_id.hex()}"
    if not ed25519_verify(pub, blake2b_digest, sig):
        return "signature does not match the file"
    # The second signature covers the signature plus the trailing comment text.
    if len(lines) >= 4 and lines[2].startswith("trusted comment: "):
        glob = base64.b64decode(lines[3])
        if not ed25519_verify(pub, sig + lines[2][len("trusted comment: "):].encode(), glob):
            return "comment signature does not match"
    return None


# --------------------------------------------------------------- report

class Report:
    def __init__(self):
        self.rows = []  # (ok, section, message)

    def ok(self, section, msg):
        self.rows.append((True, section, msg))

    def fail(self, section, msg):
        self.rows.append((False, section, msg))

    def check(self, cond, section, ok_msg, fail_msg):
        (self.ok if cond else self.fail)(section, ok_msg if cond else fail_msg)
        return cond

    @property
    def failures(self):
        return [r for r in self.rows if not r[0]]


class Ctx:
    def __init__(self, version, optional, pubkey_text):
        self.version = version
        self.optional = set(optional)
        self.pubkey_text = pubkey_text
        self.hash_cache = {}  # (url, updated_at, size) -> (size, sha256, blake2b)
        self.facts = None


def expected_assets(ctx):
    return [dict(a, name=a["name"].format(v=ctx.version)) for a in ASSETS]


def required(ctx, platform):
    return platform not in ctx.optional


# --------------------------------------------------------------- checks

def check_release(ctx, rep):
    tag = "v" + ctx.version
    latest = get_json(f"{API}/repos/{REPO}/releases/latest")
    rep.check(latest.get("tag_name") == tag, "release",
              f"{tag} is the latest release",
              f"the latest release is {latest.get('tag_name')!r}, not {tag}")
    rel = get_json(f"{API}/repos/{REPO}/releases/tags/{tag}")
    rep.check(not rel.get("draft") and not rel.get("prerelease") and rel.get("published_at"),
              "release", f"{tag} is published (not a draft or pre-release)",
              f"{tag} is a draft or pre-release or has no publish date")
    return rel


def check_assets(ctx, rep, rel):
    by_name = {a["name"]: a for a in rel.get("assets", [])}
    for a in expected_assets(ctx):
        sev = rep.fail if required(ctx, a["platform"]) else None
        names = [a["name"]] + ([a["name"] + ".sig"] if a["signed"] else [])
        present = [n for n in names if n in by_name]
        if not present and sev is None:
            rep.ok("assets", f"{a['name']} not on the release ({a['platform']} is optional)")
            continue
        for n in names:
            if n not in by_name:
                rep.fail("assets", f"{n} is missing from the release")
            elif not isinstance(by_name[n].get("size"), int) or by_name[n]["size"] <= 0:
                rep.fail("assets", f"{n} is empty")
            else:
                rep.ok("assets", f"{n} ({by_name[n]['size']} bytes)")
    for n in META_ASSETS:
        rep.check(n in by_name, "assets", f"{n} is on the release", f"{n} is missing from the release")
    known = {a["name"] for a in expected_assets(ctx)} | {a["name"] + ".sig" for a in expected_assets(ctx)} | set(META_ASSETS)
    for n in sorted(by_name):
        if n not in known and not n.endswith(KNOWN_EXTRA_SUFFIXES):
            rep.fail("assets", f"{n} is on the release but not in the expected list (scripts/verify-release.py ASSETS)")
    return by_name


def check_hashes(ctx, rep, by_name):
    """Download and hash every asset except the two metadata files. Returns {name: (sha256, blake2b)}."""
    out = {}
    for name in sorted(by_name):
        if name in META_ASSETS:
            continue
        a = by_name[name]
        key = (a["browser_download_url"], a.get("updated_at"), a.get("size"))
        try:
            if key not in ctx.hash_cache:
                ctx.hash_cache[key] = get_hashes(a["browser_download_url"])
            size, sha, b2 = ctx.hash_cache[key]
        except FetchError as e:
            rep.fail("hashes", f"{name}: download failed ({e})")
            continue
        if size != a.get("size"):
            rep.fail("hashes", f"{name}: downloaded {size} bytes, the release lists {a.get('size')}")
            continue
        out[name] = (sha, b2)
        rep.ok("hashes", f"{name} sha256 {sha}")
    return out


def check_sums(ctx, rep, by_name, hashes):
    if "SHA256SUMS" not in by_name:
        return
    try:
        text = get_bytes(by_name["SHA256SUMS"]["browser_download_url"]).decode()
    except (FetchError, UnicodeDecodeError) as e:
        rep.fail("sums", f"SHA256SUMS could not be read ({e})")
        return
    listed = {}
    for ln in text.splitlines():
        if not ln.strip():
            continue
        m = re.fullmatch(r"([0-9a-f]{64})  (\S+)", ln)
        if not m:
            rep.fail("sums", f"SHA256SUMS has a malformed line: {ln[:80]!r}")
            continue
        if m.group(2) in listed:
            rep.fail("sums", f"SHA256SUMS lists {m.group(2)} twice")
        listed[m.group(2)] = m.group(1)
    for name, (sha, _) in sorted(hashes.items()):
        if name not in listed:
            rep.fail("sums", f"{name} is not listed in SHA256SUMS")
        elif listed[name] != sha:
            rep.fail("sums", f"{name}: SHA256SUMS says {listed[name]}, the download hashes to {sha}")
        else:
            rep.ok("sums", f"{name} matches SHA256SUMS")
    for name in sorted(set(listed) - set(hashes)):
        rep.fail("sums", f"SHA256SUMS lists {name}, which is not an asset on the release")


def sig_text(by_name, name):
    return get_bytes(by_name[name]["browser_download_url"]).decode().strip()


def check_sigs(ctx, rep, by_name, hashes):
    for a in expected_assets(ctx):
        sig = a["name"] + ".sig"
        if not a["signed"] or sig not in by_name or a["name"] not in hashes:
            continue
        try:
            why = check_signature(sig_text(by_name, sig), ctx.pubkey_text, hashes[a["name"]][1])
        except (FetchError, UnicodeDecodeError) as e:
            why = f"could not be read ({e})"
        rep.check(why is None, "sigs", f"{sig} verifies against the app's public key", f"{sig}: {why}")


def check_manifest(ctx, rep, by_name):
    url = f"{WEB}/{REPO}/releases/latest/download/latest.json"
    try:
        man = json.loads(get_bytes(url))
    except (FetchError, ValueError) as e:
        rep.fail("manifest", f"latest.json could not be read from {url} ({e})")
        return
    rep.check(man.get("version") == ctx.version, "manifest",
              f"latest.json version is {ctx.version}", f"latest.json version is {man.get('version')!r}, not {ctx.version}")
    rep.check(isinstance(man.get("notes"), str) and man["notes"].strip(), "manifest",
              "latest.json has release notes", "latest.json has no release notes")
    pub = man.get("pub_date")
    rep.check(isinstance(pub, str) and re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d:\d\d)", pub),
              "manifest", f"latest.json pub_date is {pub}", f"latest.json pub_date is not a timestamp: {pub!r}")
    plats = man.get("platforms") if isinstance(man.get("platforms"), dict) else {}
    scheme = urllib.parse.urlparse(WEB).scheme
    wanted = {a["updater"]: a for a in expected_assets(ctx) if a["updater"]}
    for key, a in wanted.items():
        entry = plats.get(key)
        if entry is None:
            if required(ctx, a["platform"]):
                rep.fail("manifest", f"latest.json has no {key} entry")
            else:
                rep.ok("manifest", f"latest.json has no {key} entry ({a['platform']} is optional)")
            continue
        asset = by_name.get(a["name"])
        if asset is None:
            rep.fail("manifest", f"{key}: latest.json lists {a['name']}, which is not on the release")
            continue
        u = urllib.parse.urlparse(entry.get("url") or "")
        rep.check(u.scheme == scheme and u.netloc, "manifest", f"{key} url is well formed",
                  f"{key}: url is not a {scheme} URL: {entry.get('url')!r}")
        rep.check(entry.get("url") == asset["browser_download_url"], "manifest",
                  f"{key} url is the release asset {a['name']}",
                  f"{key}: url {entry.get('url')!r} is not the release asset {asset['browser_download_url']}")
        if a["name"] + ".sig" in by_name:
            try:
                want = sig_text(by_name, a["name"] + ".sig")
            except (FetchError, UnicodeDecodeError):
                want = None
            rep.check(want is not None and (entry.get("signature") or "").strip() == want, "manifest",
                      f"{key} signature is the text of {a['name']}.sig",
                      f"{key}: signature does not match {a['name']}.sig")
        else:
            rep.fail("manifest", f"{key}: no {a['name']}.sig on the release to compare")
        if "size" in entry:
            rep.check(entry["size"] == asset.get("size"), "manifest", f"{key} size matches",
                      f"{key}: latest.json size {entry['size']} is not the asset size {asset.get('size')}")
    for key in sorted(set(plats) - set(wanted)):
        rep.fail("manifest", f"latest.json lists a platform this verifier does not know: {key}")


def build_facts(ctx, rel, by_name, hashes):
    facts = {
        "version": ctx.version,
        "tag": "v" + ctx.version,
        "repo": REPO,
        "release_url": f"{WEB}/{REPO}/releases/tag/v{ctx.version}",
        "published_at": rel.get("published_at"),
        "assets": {n: {"size": by_name[n]["size"], "sha256": hashes[n][0]} for n in sorted(hashes)},
    }
    if DMG.format(v=ctx.version) in hashes:
        size = by_name[DMG.format(v=ctx.version)]["size"]
        facts["dmg"] = {"name": DMG.format(v=ctx.version), "size_bytes": size,
                        "sha256": hashes[DMG.format(v=ctx.version)][0], "size_text": site_dmg_size.format_mb(size)}
    return facts


def site_get(path):
    base = os.environ.get("SPARKDOWN_SITE") or site_host()
    return get_bytes(base.rstrip("/") + "/" + path.lstrip("/")).decode("utf-8", "replace")


def site_host():
    with open(os.path.join(ROOT, "website", "CNAME"), encoding="utf-8") as f:
        return "https://" + f.read().strip()


def check_site(ctx, rep, by_name, facts):
    try:
        index, whats_new = site_get("/"), site_get("/whats-new/")
    except FetchError as e:
        rep.fail("site", f"the website could not be read ({e})")
        return
    # Download links: right version, real assets, one per installer.
    links = re.findall(r"releases/download/v([^/\"'\s<>]+)/([^\"'\s<>?#]+)", index)
    rep.check(bool(links), "site", f"the home page has {len(links)} download links", "the home page has no release download links")
    for ver, name in sorted(set(links)):
        if ver != ctx.version:
            rep.fail("site", f"download link points at v{ver} ({name}), not v{ctx.version}")
        elif name not in by_name:
            rep.fail("site", f"download link {name} is not an asset on the release")
    linked = {n for v, n in links if v == ctx.version}
    for a in expected_assets(ctx):
        if a["linked"] and a["name"] in by_name:
            rep.check(a["name"] in linked, "site", f"the home page links {a['name']}",
                      f"the home page has no download link for {a['name']}")
    # What's new entry.
    anchor = "v" + ctx.version.replace(".", "-")
    rep.check(re.search(r'id="%s"' % re.escape(anchor), whats_new) is not None, "site",
              f"What's new has an entry for {ctx.version}", f"What's new has no entry (id={anchor}) for {ctx.version}")
    rep.check(f"releases/tag/v{ctx.version}" in whats_new, "site",
              "the What's new entry links the release notes", f"What's new has no link to releases/tag/v{ctx.version}")
    # Numbers.
    for m in re.finditer(r"What's new in (\d+\.\d+\.\d+)", index):
        rep.check(m.group(1) == ctx.version, "facts", f"home page says What's new in {m.group(1)}",
                  f"home page says What's new in {m.group(1)}, not {ctx.version}")
    dmg = facts.get("dmg")
    sizes = re.findall(r"\b(\d+(?:\.\d+)?) MB\b", index) + re.findall(r"\b(\d+(?:\.\d+)?) MB\b", whats_new)
    if not dmg:
        rep.fail("facts", "no DMG on the release, so the site sizes cannot be checked")
    elif not sizes:
        rep.fail("facts", "the site shows no DMG size")
    else:
        for s in sorted(set(sizes)):
            rep.check(f"{s} MB" == dmg["size_text"], "facts", f"site says {s} MB = facts.dmg.size_text",
                      f"site says {s} MB, the release DMG is {dmg['size_bytes']} bytes = {dmg['size_text']}")
        rep.ok("facts", f"{len(sizes)} size mentions checked")


def check_cask(ctx, rep, facts):
    url = f"{API}/repos/{TAP}/contents/{CASK_PATH}"
    try:
        text = get_bytes(url, "application/vnd.github.raw").decode()
    except FetchError as e:
        rep.fail("cask", f"the Homebrew cask {CASK_PATH} was not found in {TAP} ({e})")
        return
    ver = re.search(r'^\s*version "([^"]+)"', text, re.M)
    sha = re.search(r'^\s*sha256 "([0-9a-f]{64})"', text, re.M)
    rep.check(ver is not None and ver.group(1) == ctx.version, "cask", f"cask version is {ctx.version}",
              f"cask version is {ver.group(1) if ver else None!r}, not {ctx.version}")
    dmg = facts.get("dmg")
    if not dmg:
        rep.fail("cask", "no DMG on the release to compare the cask hash with")
    else:
        rep.check(sha is not None and sha.group(1) == dmg["sha256"], "cask", f"cask sha256 is the DMG hash {dmg['sha256']}",
                  f"cask sha256 is {sha.group(1) if sha else None!r}, the DMG hashes to {dmg['sha256']}")
        expect = "releases/download/v#{version}/" + DMG.format(v="#{version}")
        rep.check(expect in text, "cask", "cask url points at the release DMG", f"cask url does not contain {expect}")


def run_once(ctx):
    rep = Report()
    rel = by_name = hashes = None
    facts = {}
    try:
        rel = check_release(ctx, rep)
    except Exception as e:
        rep.fail("release", f"{type(e).__name__}: {e}")
    if rel is not None:
        try:
            by_name = check_assets(ctx, rep, rel)
        except Exception as e:
            rep.fail("assets", f"{type(e).__name__}: {e}")
    if by_name is not None:
        try:
            hashes = check_hashes(ctx, rep, by_name)
        except Exception as e:
            rep.fail("hashes", f"{type(e).__name__}: {e}")
    if hashes is not None:
        for sec, fn in (("sums", lambda: check_sums(ctx, rep, by_name, hashes)),
                        ("sigs", lambda: check_sigs(ctx, rep, by_name, hashes)),
                        ("manifest", lambda: check_manifest(ctx, rep, by_name))):
            try:
                fn()
            except Exception as e:
                rep.fail(sec, f"{type(e).__name__}: {e}")
        facts = build_facts(ctx, rel, by_name, hashes)
        for sec, fn in (("site", lambda: check_site(ctx, rep, by_name, facts)),
                        ("cask", lambda: check_cask(ctx, rep, facts))):
            try:
                fn()
            except Exception as e:
                rep.fail(sec, f"{type(e).__name__}: {e}")
    ctx.facts = facts
    return rep


# ----------------------------------------------------------------- main

def emit(rep, ctx, attempts):
    gha = os.environ.get("GITHUB_ACTIONS") == "true"
    for ok, sec, msg in rep.rows:
        print(f"{'PASS' if ok else 'FAIL'}  [{sec}] {msg}")
        if gha and not ok:
            print(f"::error title=Release v{ctx.version} [{sec}]::{msg}")
    total, bad = len(rep.rows), len(rep.failures)
    verdict = "PASS" if not bad else "FAIL"
    print(f"RESULT: {verdict} v{ctx.version}: {total - bad} of {total} checks passed (attempts: {attempts})")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as f:
            f.write(f"## Release v{ctx.version}: {verdict}\n\n{total - bad} of {total} checks passed after {attempts} attempt(s).\n\n")
            if bad:
                f.write("| Check | Problem |\n|---|---|\n")
                for _, sec, msg in rep.failures:
                    f.write(f"| {sec} | {msg.replace('|', '/')} |\n")


def main(argv):
    ap = argparse.ArgumentParser(description="Verify a published SparkDown release.")
    ap.add_argument("version", nargs="?")
    ap.add_argument("--wait", type=int, default=0, help="keep retrying for up to this many seconds")
    ap.add_argument("--interval", type=int, default=60, help="seconds between attempts")
    ap.add_argument("--optional", default="", help="platforms that may be missing: macos,linux,windows")
    ap.add_argument("--facts-out", help="write facts.json here")
    ap.add_argument("--list-expected", action="store_true", help="print the expected asset file kinds and exit")
    args = ap.parse_args(argv)
    if args.list_expected:
        for a in ASSETS:
            print(a["name"].replace("{v}", "*"))
            if a["signed"]:
                print(a["name"].replace("{v}", "*") + ".sig")
        return 0
    version = (args.version or "").removeprefix("v")
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        ap.error("VERSION must look like 0.4.9")
    optional = [p for p in args.optional.split(",") if p]
    bad_opt = set(optional) - {a["platform"] for a in ASSETS}
    if bad_opt:
        ap.error(f"unknown platform(s) {sorted(bad_opt)}")
    with open(PUBKEY_PATH, encoding="utf-8") as f:
        ctx = Ctx(version, optional, f.read())
    deadline = time.monotonic() + max(args.wait, 0)
    attempt = 0
    while True:
        attempt += 1
        rep = run_once(ctx)
        if not rep.failures or time.monotonic() + args.interval > deadline:
            break
        print(f"attempt {attempt}: {len(rep.failures)} failing ({', '.join(sorted({r[1] for r in rep.failures}))}); retrying in {args.interval}s", flush=True)
        time.sleep(args.interval)
    emit(rep, ctx, attempt)
    if args.facts_out and ctx.facts:
        with open(args.facts_out, "w", encoding="utf-8") as f:
            json.dump(ctx.facts, f, indent=2, sort_keys=True)
            f.write("\n")
        print(f"facts written to {args.facts_out}")
    return 1 if rep.failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
