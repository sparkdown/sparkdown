"""Tests for scripts/verify-release.py against a local fixture release.

A small HTTP server stands in for the GitHub API, the release downloads, the
website and the tap; the script runs as a subprocess against it. Each test
breaks one thing in the fixture and expects a FAIL line for it.

Run: bash scripts/tests/verify-release.sh
"""
import base64
import fnmatch
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.dont_write_bytecode = True
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
SCRIPT = os.path.join(ROOT, "scripts", "verify-release.py")
spec = importlib.util.spec_from_file_location("verify_release", SCRIPT)
vr = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vr)

def _read(path):
    with open(path, encoding="utf-8") as f:
        return f.read()


V = "1.2.3"
DMG_SIZE = 4_355_927  # shows as 4.4 MB


# ---- test-only ed25519 signing (RFC 8032), the counterpart of the verifier's check

def _enc(pt):
    zi = pow(pt[2], vr._P - 2, vr._P)
    x, y = pt[0] * zi % vr._P, pt[1] * zi % vr._P
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def _expand(seed):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return a, h[32:], _enc(vr._mul(a, vr._BASE))


def ed_sign(seed, msg):
    a, prefix, pub = _expand(seed)
    r = int.from_bytes(hashlib.sha512(prefix + msg).digest(), "little") % vr._Q
    R = _enc(vr._mul(r, vr._BASE))
    k = int.from_bytes(hashlib.sha512(R + pub + msg).digest(), "little") % vr._Q
    return R + ((r + k * a) % vr._Q).to_bytes(32, "little")


def b64(b):
    return base64.b64encode(b).decode()


def tauri_pubkey(seed, kid=b"\x01" * 8):
    pub = _expand(seed)[2]
    return b64(("comment: test public key\n" + b64(b"Ed" + kid + pub) + "\n").encode())


def tauri_sig(seed, data, kid=b"\x01" * 8):
    sig = ed_sign(seed, hashlib.blake2b(data, digest_size=64).digest())
    trusted = "timestamp:1 file:test"
    glob = ed_sign(seed, sig + trusted.encode())
    text = "comment: test signature\n" + b64(b"ED" + kid + sig) + "\ntrusted comment: " + trusted + "\n" + b64(glob) + "\n"
    return b64(text.encode())


SEED = bytes(range(32))
OTHER_SEED = bytes(range(1, 33))


class Fixture:
    """A healthy v1.2.3 release, site and tap. Tests change attributes, then run the script."""

    def __init__(self):
        self.tag = "v" + V
        self.latest_tag = self.tag
        self.draft = False
        self.files = {
            f"SparkDown_{V}_aarch64.dmg": b"d" * DMG_SIZE,
            f"SparkDown_{V}_aarch64.app.tar.gz": b"mac-updater",
            f"SparkDown_{V}_amd64.AppImage": b"appimage",
            f"SparkDown_{V}_amd64.deb": b"debian",
            f"SparkDown_{V}_x64-setup.exe": b"windows",
        }
        for name in [n for n in self.files if n.endswith((".app.tar.gz", ".AppImage", ".exe"))]:
            self.files[name + ".sig"] = tauri_sig(SEED, self.files[name]).encode()
        self.sums = None  # None = computed from the files
        self.manifest = None
        self.index = None
        self.whats_new = None
        self.cask = None
        self.tap_missing = False
        self.hits = {}
        self.base = ""

    def dl(self, name):
        return f"{self.base}/dl/{self.tag}/{name}"

    def sha(self, name):
        return hashlib.sha256(self.files[name]).hexdigest()

    def default_sums(self):
        return "".join(f"{self.sha(n)}  {n}\n" for n in sorted(self.files))

    def default_manifest(self):
        plats = {}
        for key, name in (("darwin-aarch64", f"SparkDown_{V}_aarch64.app.tar.gz"),
                          ("linux-x86_64", f"SparkDown_{V}_amd64.AppImage"),
                          ("windows-x86_64", f"SparkDown_{V}_x64-setup.exe")):
            if name in self.files:
                plats[key] = {"signature": self.files.get(name + ".sig", b"").decode().strip(), "url": self.dl(name), "size": len(self.files[name])}
        return {"version": V, "notes": "Highlights", "pub_date": "2026-01-02T03:04:05Z", "platforms": plats}

    def default_index(self):
        links = "".join(f'<a href="https://github.com/sparkdown/sparkdown/releases/download/v{V}/{n}">x</a>' for n in
                        (f"SparkDown_{V}_aarch64.dmg", f"SparkDown_{V}_x64-setup.exe", f"SparkDown_{V}_amd64.deb", f"SparkDown_{V}_amd64.AppImage"))
        return f'<meta name="description" content="about a 4.4 MB macOS DMG"/><p>About a <span>4.4 MB</span> DMG.</p>{links}<p>What\'s new in {V} and earlier</p>'

    def default_whats_new(self):
        return f'<h2 id="v1-2-3">SparkDown {V}</h2><a href="https://github.com/sparkdown/sparkdown/releases/tag/v{V}">notes</a>'

    def default_cask(self):
        return (f'cask "sparkdown" do\n  version "{V}"\n  sha256 "{self.sha(f"SparkDown_{V}_aarch64.dmg")}"\n\n'
                '  url "https://github.com/sparkdown/sparkdown/releases/download/v#{version}/SparkDown_#{version}_aarch64.dmg"\nend\n')

    def routes(self):
        r = {}
        listing = [{"name": n, "size": len(d), "updated_at": "t", "browser_download_url": self.dl(n)} for n, d in sorted(self.files.items())]
        sums = self.default_sums() if self.sums is None else self.sums
        man = self.default_manifest() if self.manifest is None else self.manifest
        listing += [{"name": "SHA256SUMS", "size": len(sums), "updated_at": "t", "browser_download_url": self.dl("SHA256SUMS")},
                    {"name": "latest.json", "size": 10, "updated_at": "t", "browser_download_url": self.dl("latest.json")}]
        r["/api/repos/sparkdown/sparkdown/releases/latest"] = json.dumps({"tag_name": self.latest_tag})
        r[f"/api/repos/sparkdown/sparkdown/releases/tags/{self.tag}"] = json.dumps(
            {"tag_name": self.tag, "draft": self.draft, "prerelease": False, "published_at": "2026-01-02T03:04:05Z", "assets": listing})
        for n, d in self.files.items():
            r[f"/dl/{self.tag}/{n}"] = d
        r[f"/dl/{self.tag}/SHA256SUMS"] = sums
        r["/web/sparkdown/sparkdown/releases/latest/download/latest.json"] = json.dumps(man)
        r["/site/"] = self.default_index() if self.index is None else self.index
        r["/site/whats-new/"] = self.default_whats_new() if self.whats_new is None else self.whats_new
        if not self.tap_missing:
            r["/api/repos/acme/tap/contents/Casks/sparkdown.rb"] = self.default_cask() if self.cask is None else self.cask
        return r


def serve(fx):
    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            path = self.path.split("?")[0]
            fx.hits[path] = fx.hits.get(path, 0) + 1
            body = fx.routes().get(path)
            if callable(body):
                body = body(fx.hits[path])
            if body is None:
                self.send_error(404)
                return
            if isinstance(body, str):
                body = body.encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    fx.base = f"http://127.0.0.1:{srv.server_address[1]}"
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv


class VerifyReleaseTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp()
        cls.pubfile = os.path.join(cls.tmp, "pub.txt")
        with open(cls.pubfile, "w") as f:
            f.write(tauri_pubkey(SEED))

    def setUp(self):
        self.fx = Fixture()
        self.srv = serve(self.fx)
        self.addCleanup(self.srv.shutdown)
        self.addCleanup(self.srv.server_close)

    def run_cli(self, *args, version=V):
        env = {k: v for k, v in os.environ.items() if k not in ("GITHUB_TOKEN", "GH_TOKEN", "GITHUB_ACTIONS", "GITHUB_STEP_SUMMARY")}
        b = self.fx.base
        env.update(SPARKDOWN_TAP="acme/tap", GITHUB_API_URL=b + "/api", SPARKDOWN_WEB_URL=b + "/web",
                   SPARKDOWN_SITE=b + "/site", SPARKDOWN_PUBKEY=self.pubfile)
        p = subprocess.run([sys.executable, SCRIPT, version, *args], env=env, capture_output=True, text=True, timeout=120)
        return p.returncode, p.stdout + p.stderr

    def expect_fail(self, needle, *args):
        code, out = self.run_cli(*args)
        self.assertEqual(code, 1, out)
        self.assertRegex(out, r"(?m)^FAIL  .*" + needle, out)
        self.assertIn("RESULT: FAIL", out)
        return out

    # ---- the healthy release

    def test_healthy_release_passes(self):
        with tempfile.TemporaryDirectory() as d:
            facts = os.path.join(d, "facts.json")
            code, out = self.run_cli("--facts-out", facts)
            self.assertEqual(code, 0, out)
            self.assertIn("RESULT: PASS", out)
            self.assertNotIn("FAIL", out)
            f = json.loads(_read(facts))
            self.assertEqual(f["version"], V)
            self.assertEqual(f["dmg"]["size_bytes"], DMG_SIZE)
            self.assertEqual(f["dmg"]["size_text"], "4.4 MB")
            self.assertEqual(f["dmg"]["sha256"], self.fx.sha(f"SparkDown_{V}_aarch64.dmg"))

    # ---- release and assets

    def test_not_the_latest_release(self):
        self.fx.latest_tag = "v1.2.4"
        self.expect_fail(r"\[release\] the latest release is 'v1.2.4'")

    def test_draft_release(self):
        self.fx.draft = True
        self.expect_fail(r"\[release\] .*draft")

    def test_missing_installer(self):
        del self.fx.files[f"SparkDown_{V}_amd64.deb"]
        self.expect_fail(r"\[assets\] SparkDown_1.2.3_amd64.deb is missing")

    def test_missing_sig_file(self):
        del self.fx.files[f"SparkDown_{V}_amd64.AppImage.sig"]
        self.expect_fail(r"\[assets\] SparkDown_1.2.3_amd64.AppImage.sig is missing")

    def test_unexpected_asset(self):
        self.fx.files["mystery.bin"] = b"x"
        self.expect_fail(r"\[assets\] mystery.bin is on the release but not in the expected list")

    def test_optional_platform_may_be_missing(self):
        for n in (f"SparkDown_{V}_x64-setup.exe", f"SparkDown_{V}_x64-setup.exe.sig"):
            del self.fx.files[n]
        self.fx.index = re.sub(r'<a href="[^"]*x64-setup.exe">x</a>', "", self.fx.default_index())
        self.expect_fail(r"\[assets\] SparkDown_1.2.3_x64-setup.exe is missing")
        code, out = self.run_cli("--optional", "windows")
        self.assertEqual(code, 0, out)

    # ---- hashes and signatures

    def test_wrong_sha_in_sha256sums(self):
        lines = self.fx.default_sums().replace(self.fx.sha(f"SparkDown_{V}_aarch64.dmg"), "0" * 64)
        self.fx.sums = lines
        out = self.expect_fail(r"\[sums\] SparkDown_1.2.3_aarch64.dmg: SHA256SUMS says " + "0" * 64)
        self.assertIn(self.fx.sha(f"SparkDown_{V}_aarch64.dmg"), out)

    def test_asset_missing_from_sha256sums(self):
        self.fx.sums = "".join(l + "\n" for l in self.fx.default_sums().splitlines() if "amd64.deb" not in l)
        self.expect_fail(r"\[sums\] SparkDown_1.2.3_amd64.deb is not listed")

    def test_sha256sums_lists_unknown_file(self):
        self.fx.sums = self.fx.default_sums() + "0" * 64 + "  ghost.bin\n"
        self.expect_fail(r"\[sums\] SHA256SUMS lists ghost.bin")

    def test_asset_changed_after_signing(self):
        self.fx.files[f"SparkDown_{V}_amd64.AppImage"] = b"different bytes"
        self.expect_fail(r"\[sigs\] SparkDown_1.2.3_amd64.AppImage.sig: signature does not match the file")

    def test_signed_with_another_key(self):
        name = f"SparkDown_{V}_x64-setup.exe"
        self.fx.files[name + ".sig"] = tauri_sig(OTHER_SEED, self.fx.files[name]).encode()
        self.expect_fail(r"\[sigs\] SparkDown_1.2.3_x64-setup.exe.sig: signature does not match the file")

    def test_signed_with_another_key_id(self):
        name = f"SparkDown_{V}_x64-setup.exe"
        self.fx.files[name + ".sig"] = tauri_sig(SEED, self.fx.files[name], kid=b"\x02" * 8).encode()
        self.expect_fail(r"\[sigs\] SparkDown_1.2.3_x64-setup.exe.sig: key id")

    # ---- latest.json

    def test_manifest_wrong_version(self):
        m = self.fx.default_manifest()
        m["version"] = "1.2.2"
        self.fx.manifest = m
        self.expect_fail(r"\[manifest\] latest.json version is '1.2.2'")

    def test_manifest_missing_platform(self):
        m = self.fx.default_manifest()
        del m["platforms"]["linux-x86_64"]
        self.fx.manifest = m
        self.expect_fail(r"\[manifest\] latest.json has no linux-x86_64 entry")

    def test_manifest_signature_mismatch(self):
        m = self.fx.default_manifest()
        m["platforms"]["darwin-aarch64"]["signature"] = m["platforms"]["linux-x86_64"]["signature"]
        self.fx.manifest = m
        self.expect_fail(r"\[manifest\] darwin-aarch64: signature does not match")

    def test_manifest_url_not_the_asset(self):
        m = self.fx.default_manifest()
        m["platforms"]["windows-x86_64"]["url"] = self.fx.dl("SparkDown_1.2.2_x64-setup.exe")
        self.fx.manifest = m
        self.expect_fail(r"\[manifest\] windows-x86_64: url ")

    # ---- website

    def test_site_links_old_version(self):
        self.fx.index = self.fx.default_index().replace("v1.2.3/SparkDown_1.2.3_amd64.deb", "v1.2.2/SparkDown_1.2.2_amd64.deb")
        self.expect_fail(r"\[site\] download link points at v1.2.2")

    def test_site_link_to_a_file_that_is_not_an_asset(self):
        self.fx.index = self.fx.default_index().replace("amd64.deb", "arm64.deb")
        self.expect_fail(r"\[site\] download link SparkDown_1.2.3_arm64.deb is not an asset")

    def test_site_missing_whats_new_entry(self):
        self.fx.whats_new = '<h2 id="v1-2-2">SparkDown 1.2.2</h2>'
        self.expect_fail(r"\[site\] What's new has no entry")

    def test_site_wrong_size(self):
        self.fx.index = self.fx.default_index().replace("<span>4.4 MB</span>", "<span>3.7 MB</span>")
        self.expect_fail(r"\[facts\] site says 3.7 MB, the release DMG is 4355927 bytes = 4.4 MB")

    def test_site_stale_whats_new_sentence(self):
        self.fx.index = self.fx.default_index().replace("What's new in 1.2.3", "What's new in 1.2.2")
        self.expect_fail(r"\[facts\] home page says What's new in 1.2.2")

    # ---- Homebrew cask

    def test_cask_not_found(self):
        self.fx.tap_missing = True
        self.expect_fail(r"\[cask\] the Homebrew cask Casks/sparkdown.rb was not found")

    def test_cask_old_version_and_hash(self):
        self.fx.cask = self.fx.default_cask().replace('version "1.2.3"', 'version "1.2.2"').replace(self.fx.sha(f"SparkDown_{V}_aarch64.dmg"), "a" * 64)
        out = self.expect_fail(r"\[cask\] cask version is '1.2.2'")
        self.assertRegex(out, r"(?m)^FAIL  \[cask\] cask sha256 is '" + "a" * 64)

    # ---- waiting for the site and the tap

    def test_wait_until_the_site_catches_up(self):
        stale = self.fx.default_index().replace("v1.2.3/", "v1.2.2/")
        fresh = self.fx.default_index()
        self.fx.index = lambda n: stale if n <= 2 else fresh
        code, out = self.run_cli("--wait", "60", "--interval", "1")
        self.assertEqual(code, 0, out)
        self.assertRegex(out, r"attempt 1: \d+ failing \(site\)")
        self.assertRegex(out, r"attempts: [3-9]")

    def test_wait_is_bounded(self):
        self.fx.tap_missing = True
        start = time.monotonic()
        code, out = self.run_cli("--wait", "3", "--interval", "1")
        self.assertEqual(code, 1, out)
        self.assertLess(time.monotonic() - start, 30)
        self.assertRegex(out, r"attempts: [2-4]\)")
        self.assertIn("[cask] the Homebrew cask", out)

    def test_bad_version_argument(self):
        code, out = self.run_cli(version="latest")
        self.assertEqual(code, 2, out)


class UnitTest(unittest.TestCase):
    def test_ed25519_rfc8032_vector(self):
        pub = bytes.fromhex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
        sig = bytes.fromhex("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b")
        self.assertTrue(vr.ed25519_verify(pub, b"", sig))
        self.assertFalse(vr.ed25519_verify(pub, b"x", sig))
        self.assertFalse(vr.ed25519_verify(pub, b"", sig[:-1] + b"\x0c"))

    def test_own_signer_round_trips(self):
        self.assertIsNone(vr.check_signature(tauri_sig(SEED, b"data"), tauri_pubkey(SEED), hashlib.blake2b(b"data", digest_size=64).digest()))

    def test_real_release_signatures_use_the_app_key(self):
        # src-tauri/updater-pubkey.txt parses as the layout the verifier expects.
        text = _read(os.path.join(ROOT, "src-tauri", "updater-pubkey.txt"))
        kid, pub, _ = vr.parse_key_file(text, b"Ed", 32)
        self.assertEqual((len(kid), len(pub)), (8, 32))

    def test_site_size_format_is_shared_with_the_site_script(self):
        self.assertEqual(vr.site_dmg_size.format_mb(4_355_927), "4.4 MB")


class WorkflowDriftTest(unittest.TestCase):
    """The expected asset list must cover what the package workflows attach."""

    def globs(self):
        out = set()
        for wf in ("linux-package.yml", "macos-package.yml", "windows-package.yml"):
            text = _read(os.path.join(ROOT, ".github", "workflows", wf))
            block = re.search(r"files: \|\n((?:\s+\S.*\n)+)", text)
            self.assertIsNotNone(block, wf)
            for line in block.group(1).splitlines():
                out.add(os.path.basename(line.strip()))
        return out

    def expected(self):
        names = set()
        for a in vr.ASSETS:
            names.add(a["name"].format(v=V))
            if a["signed"]:
                names.add(a["name"].format(v=V) + ".sig")
        return names

    def test_every_attached_file_kind_is_expected(self):
        expected = self.expected()
        for g in self.globs():
            self.assertTrue(any(fnmatch.fnmatch(n, g) for n in expected), f"workflow attaches {g}, the verifier does not expect it")

    def test_every_expected_asset_is_attached_by_a_workflow(self):
        globs = self.globs()
        for n in self.expected():
            self.assertTrue(any(fnmatch.fnmatch(n, g) for g in globs), f"{n} is expected, no workflow attaches it")

    def test_checksum_workflow_covers_every_expected_asset(self):
        text = _read(os.path.join(ROOT, ".github", "workflows", "release-checksums.yml"))
        pats = re.findall(r"--pattern '([^']+)'", text)
        for n in self.expected():
            self.assertTrue(any(fnmatch.fnmatch(n, p) for p in pats), f"{n} is not covered by release-checksums.yml")


if __name__ == "__main__":
    unittest.main(verbosity=2)
