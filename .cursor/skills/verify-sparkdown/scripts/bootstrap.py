#!/usr/bin/env python3
"""verify-sparkdown bootstrap: one command that makes a box able to run the bed.

  python3 bootstrap.py            install what is missing, write env.json / env.sh, check
  python3 bootstrap.py --check    only check (exit 1 when something is missing)

Tools land in $VERIFY_TOOLS (default ~/.cache/verify-sparkdown); nothing is
installed system-wide and no root is needed:

  root/    unpacked Debian packages (openssh-server, fish, at-spi2-core,
           gir1.2-atspi-2.0, gir1.2-freedesktop, and the libraries sshd and fish
           link against that Debian 13 does not install by default), fetched with
           "apt-get download" against a private apt state dir
  node22/  node 22.22.2 + npm 10 for the worker-lockfile journey (j12)
  env.json the settings harness.py and verify.py pick up on their own, for every
           VERIFY_* variable that is not already set in the environment
  env.sh   the same as shell exports, for use by hand

Already present tools are reused: an sshd, fish, WebKitWebDriver and tauri-driver
found through the environment or PATH are recorded as they are.
"""
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tarfile
import urllib.request

TOOLS = pathlib.Path(os.environ.get("VERIFY_TOOLS") or pathlib.Path.home() / ".cache" / "verify-sparkdown")
ROOT = TOOLS / "root"
NODE_VERSION = "22.22.2"
DEBS = ["openssh-server", "openssh-sftp-server", "fish", "fish-common", "at-spi2-core",
        "gir1.2-atspi-2.0", "gir1.2-freedesktop", "libpcre2-32-0", "libwtmpdb0"]
LIB = ROOT / "usr/lib/x86_64-linux-gnu"


def sh(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def first_file(*cands):
    for c in cands:
        if c and pathlib.Path(c).is_file() and os.access(c, os.X_OK):
            return str(c)
    return None


def which_all(name, env_name):
    return first_file(os.environ.get(env_name), shutil.which(name))


def have_system_pkg_tools():
    return bool(shutil.which("apt-get") and shutil.which("dpkg-deb"))


def fetch_debs():
    need = not ((ROOT / "usr/sbin/sshd").exists() and (ROOT / "usr/bin/fish").exists()
                and (ROOT / "usr/libexec/at-spi2-registryd").exists()
                and (LIB / "girepository-1.0/Atspi-2.0.typelib").exists()
                and (LIB / "girepository-1.0/DBus-1.0.typelib").exists()
                and list(LIB.glob("libpcre2-32.so.0*")) and list(LIB.glob("libwtmpdb.so.0*")))
    if not need:
        return True
    if not have_system_pkg_tools():
        print("bootstrap: apt-get and dpkg-deb are needed to fetch the packages; install them or set VERIFY_SSHD / VERIFY_FISH / VERIFY_ATSPI_ROOT")
        return False
    apt = TOOLS / "apt"
    debs = TOOLS / "debs"
    for d in (apt / "lists" / "partial", apt / "cache" / "archives" / "partial", debs):
        d.mkdir(parents=True, exist_ok=True)
    opts = ["-o", f"Dir::State::Lists={apt / 'lists'}", "-o", f"Dir::Cache={apt / 'cache'}",
            "-o", "Debug::NoLocking=1", "-o", "APT::Sandbox::User="]
    print("bootstrap: apt-get update (private state under", apt, ")")
    r = sh(["apt-get", *opts, "update"])
    if not any((apt / "lists").glob("*Packages*")):
        print("bootstrap: apt-get update fetched no package lists:", (r.stderr or r.stdout)[-400:])
        return False
    print("bootstrap: downloading", " ".join(DEBS))
    r = sh(["apt-get", *opts, "download", *DEBS], cwd=debs)
    if r.returncode != 0:
        print("bootstrap: apt-get download failed:", (r.stderr or r.stdout)[-600:])
        return False
    ROOT.mkdir(parents=True, exist_ok=True)
    for deb in sorted(debs.glob("*.deb")):
        x = sh(["dpkg-deb", "-x", str(deb), str(ROOT)])
        if x.returncode != 0:
            print("bootstrap: could not unpack", deb.name, x.stderr[-200:])
            return False
    return True


def fetch_node(download=True):
    d = TOOLS / "node22"
    if (d / "bin/node").exists():
        return str(d)
    # An existing node 22.22.2 (VERIFY_NODE22, or beside the box tools) is reused.
    for c in (os.environ.get("VERIFY_NODE22"), "/workspace/tools/node-v%s-linux-x64" % NODE_VERSION):
        if c and (pathlib.Path(c) / "bin/node").exists():
            return c
    if not download:
        return None
    url = f"https://nodejs.org/dist/v{NODE_VERSION}/node-v{NODE_VERSION}-linux-x64.tar.xz"
    print("bootstrap: downloading", url)
    TOOLS.mkdir(parents=True, exist_ok=True)
    tmp = TOOLS / "node.tar.xz"
    try:
        urllib.request.urlretrieve(url, tmp)
        with tarfile.open(tmp) as t:
            t.extractall(TOOLS / "node-tmp")
        src = next((TOOLS / "node-tmp").iterdir())
        shutil.move(str(src), str(d))
        shutil.rmtree(TOOLS / "node-tmp", ignore_errors=True)
        tmp.unlink(missing_ok=True)
    except Exception as e:  # noqa: BLE001
        print("bootstrap: node download failed:", e)
        return None
    return str(d) if (d / "bin/node").exists() else None


def bwrap_has_overlay(bw):
    """True when this bwrap lists --tmp-overlay and --overlay-src in its help. Read-only."""
    r = sh([bw, "--help"])
    text = (r.stdout or "") + (r.stderr or "")
    return "--tmp-overlay" in text and "--overlay-src" in text


def fish_wrapper(real):
    """Debian's fish looks for its asset files in /usr/share/fish, which is
    not there (or is partial) when fish is only unpacked. A small wrapper runs
    it with the unpacked share dir mounted there (bubblewrap, no root) and its
    libraries on LD_LIBRARY_PATH. Without bwrap the fish still runs, but each
    start prints an asset-files error and reads no user config."""
    share = ROOT / "usr/share/fish"
    w = TOOLS / "bin" / "fish"
    w.parent.mkdir(parents=True, exist_ok=True)
    bw = shutil.which("bwrap")
    lines = ["#!/bin/sh", f'export LD_LIBRARY_PATH="{LIB}:${{LD_LIBRARY_PATH:-}}"']
    if bw and share.is_dir():
        lines.extend([
            'if [ -d /usr/share/fish ]; then',
            f'  exec "{bw}" --dev-bind / / --bind "{share}" /usr/share/fish "{real}" "$@"',
            'else',
            f'  exec "{bw}" --dev-bind / / --overlay-src /usr/share --tmp-overlay /usr/share --bind "{share}" /usr/share/fish "{real}" "$@"',
            'fi',
        ])
    else:
        lines.append(f'exec "{real}" "$@"')
    w.write_text("\n".join(lines) + "\n")
    w.chmod(0o755)
    return str(w)


def settings(create=True):
    env = {}
    sshd = which_all("sshd", "VERIFY_SSHD") or first_file(ROOT / "usr/sbin/sshd", "/usr/sbin/sshd")
    if sshd:
        env["VERIFY_SSHD"] = sshd
        if str(ROOT) in sshd:
            env["VERIFY_SSHD_LIBS"] = str(LIB)
    fish = which_all("fish", "VERIFY_FISH") or first_file(ROOT / "usr/bin/fish")
    unpacked_fish = bool(fish and str(ROOT) in fish)
    if unpacked_fish:
        wrapper = TOOLS / "bin" / "fish"
        if create:
            fish = fish_wrapper(fish)
        elif wrapper.exists():
            fish = str(wrapper)
    if fish:
        env["VERIFY_FISH"] = fish
    if (ROOT / "usr/libexec/at-spi2-registryd").exists():
        env["VERIFY_ATSPI_ROOT"] = str(ROOT)
    node = fetch_node(download=create)
    if node:
        env["VERIFY_NODE22"] = node
    sysroot = os.environ.get("SD_SYSROOT")  # set by the box's build env (an unpacked Debian root)
    wd = which_all("WebKitWebDriver", "VERIFY_WEBKIT_DRIVER") or first_file(
        "/usr/bin/WebKitWebDriver", "/usr/lib/webkit2gtk-4.1/WebKitWebDriver",
        sysroot and f"{sysroot}/usr/bin/WebKitWebDriver")
    if wd:
        env["VERIFY_WEBKIT_DRIVER"] = wd
    td = which_all("tauri-driver", "VERIFY_TAURI_DRIVER") or first_file(pathlib.Path.home() / ".cargo/bin/tauri-driver")
    if td:
        env["VERIFY_TAURI_DRIVER"] = td
    return env


def libpath(env):
    p = [env.get("VERIFY_SSHD_LIBS", "")]
    return ":".join(x for x in p if x)


def check(env):
    """(label, ok, hint) rows."""
    rows = []
    for name in ("Xvfb", "xdotool", "wmctrl", "tmux", "dbus-daemon", "ssh", "ssh-keygen", "ssh-agent", "openssl", "curl"):
        rows.append((name, bool(shutil.which(name)), "install it with the system package manager"))
    rows.append(("window manager (xfwm4 or openbox)", bool(shutil.which("xfwm4") or shutil.which("openbox")), "install xfwm4 or openbox"))
    try:
        import PIL  # noqa: F401
        rows.append(("python3 Pillow", True, ""))
    except ImportError:
        rows.append(("python3 Pillow", False, "pip install pillow (or the python3-pil package)"))
    for key, hint in (("VERIFY_WEBKIT_DRIVER", "install webkit2gtk-driver (or set VERIFY_WEBKIT_DRIVER)"),
                      ("VERIFY_TAURI_DRIVER", "cargo install tauri-driver --locked (or set VERIFY_TAURI_DRIVER)")):
        rows.append((key, bool(env.get(key)), hint))
    sshd = env.get("VERIFY_SSHD")
    miss = ""
    if sshd:
        e = dict(os.environ, LD_LIBRARY_PATH=libpath(env))
        base = pathlib.Path(sshd).resolve().parents[1] / "lib" / "openssh"
        found = set()
        for exe in [sshd] + [str(base / n) for n in ("sshd-session", "sshd-auth", "sftp-server") if (base / n).exists()]:
            out = sh(["ldd", exe], env=e).stdout
            found |= {l.split()[0] for l in out.splitlines() if "not found" in l}
        miss = ", ".join(sorted(found))
    rows.append(("sshd" + (f" (missing libs: {miss})" if miss else ""), bool(sshd) and not miss, "needs openssh-server (bootstrap fetches it)"))
    fish = env.get("VERIFY_FISH")
    if fish:
        fish_bin = fish
        if pathlib.Path(fish).resolve() == (TOOLS / "bin" / "fish").resolve() and (ROOT / "usr/bin/fish").exists():
            fish_bin = str(ROOT / "usr/bin/fish")
        fish_libs = str(LIB) if fish_bin != fish or str(ROOT) in fish_bin else libpath(env)
        e = dict(os.environ, LD_LIBRARY_PATH=fish_libs)
        r = sh(["ldd", fish_bin], env=e)
        miss = ", ".join(sorted({l.split()[0] for l in r.stdout.splitlines() if "not found" in l}))
        ok = r.returncode == 0 and not miss
        note = f" (missing libs: {miss})" if miss else (f" (ldd exit {r.returncode})" if r.returncode != 0 else "")
        hint = "fish journeys need its libraries"
        unpacked = fish_bin != fish or str(ROOT) in str(fish_bin)
        bw = shutil.which("bwrap")
        if unpacked and not bw:
            # Without bwrap the wrapper runs the unpacked fish with no asset directory mounted,
            # so it reads no user config and the remote login PATH lacks the tools it adds.
            ok = False
            note += " (bwrap missing: the unpacked fish asset directory cannot be mounted)"
            hint = "install bubblewrap (bwrap) so the unpacked fish can read its user config"
        elif unpacked and bw and not pathlib.Path("/usr/share/fish").is_dir() and not bwrap_has_overlay(bw):
            # With no /usr/share/fish the wrapper mounts the assets with --overlay-src and
            # --tmp-overlay, which older bubblewrap does not have, so every fish start fails.
            ok = False
            note += " (bwrap lacks --tmp-overlay and --overlay-src: the unpacked fish asset directory cannot be mounted)"
            hint = "install bubblewrap 0.11 or newer (bwrap) so the unpacked fish can read its user config"
        rows.append(("fish" + note, ok, hint))
    rows.append(("accessibility bus tools (VERIFY_ATSPI_ROOT)", bool(env.get("VERIFY_ATSPI_ROOT")) or bool(first_file("/usr/libexec/at-spi2-registryd")),
                 "without them prompt text is not checked and journeys report PARTIAL"))
    rows.append(("node 22.22.2 (VERIFY_NODE22)", bool(env.get("VERIFY_NODE22")), "j12 needs it"))
    return rows


def write_env(env):
    TOOLS.mkdir(parents=True, exist_ok=True)
    (TOOLS / "env.json").write_text(json.dumps(env, indent=2) + "\n")
    lines = ["# written by verify-sparkdown/scripts/bootstrap.py"] + [f"export {k}='{v}'" for k, v in sorted(env.items())]
    (TOOLS / "env.sh").write_text("\n".join(lines) + "\n")


def main():
    only_check = "--check" in sys.argv
    if not only_check:
        fetch_debs()
    env = settings(create=not only_check)
    if not only_check:
        write_env(env)
        print(f"bootstrap: wrote {TOOLS / 'env.json'} and env.sh")
    bad = 0
    for label, ok, hint in check(env):
        print(("ok   " if ok else "MISSING ") + label + ("" if ok else f"  -> {hint}"))
        bad += 0 if ok else 1
    print("BOOTSTRAP: " + ("OK" if not bad else f"{bad} item(s) missing"))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
