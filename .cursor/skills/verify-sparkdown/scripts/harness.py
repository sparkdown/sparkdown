#!/usr/bin/env python3
"""verify-sparkdown harness: the shared test bed for one verification run.

  harness.py up       start the display, window manager, session bus, test sshd,
                      ssh-agent and the update stand-in under $VERIFY_RUN
  harness.py doctor   read-only: is this run's bed up and worth driving?
  harness.py down     stop exactly the processes "up" and the app launches
                      recorded (by pid), remove $VERIFY_RUN; evidence is kept
  harness.py env      print the run's state.json

Everything lives in $VERIFY_RUN (default /tmp/vsd-<display>; keep it short):
nothing reads or writes the user's HOME, tmux server, ssh config or agent.
bootstrap.py installs the missing tools (private apt state, no root) and records them in env.json,
which this file reads for any VERIFY_* variable that is not already set.
Settings (env): VERIFY_DISPLAY (:77), VERIFY_RUN, VERIFY_WM (auto|openbox|xfwm4|none),
VERIFY_SSHD (sshd binary; also VERIFY_SSHD_LIBS for its LD_LIBRARY_PATH),
VERIFY_FISH (a fish binary for the second host; optional).
"""
import getpass
import json
import os
import pathlib
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import time

def load_tool_defaults():
    """Settings bootstrap.py recorded (env.json), for every VERIFY_* name the
    caller has not set, or has set to a path that no longer exists. Nothing else
    is read from it."""
    p = pathlib.Path(os.environ.get("VERIFY_TOOLS") or pathlib.Path.home() / ".cache" / "verify-sparkdown") / "env.json"
    try:
        for k, v in json.loads(p.read_text()).items():
            cur = os.environ.get(k)
            # An unset variable, or one that points at a path that is gone
            # (a deleted tools dir), takes the recorded value.
            if k.startswith("VERIFY_") and (not cur or (cur.startswith("/") and not os.path.exists(cur))):
                os.environ[k] = v
    except (OSError, ValueError):
        pass


load_tool_defaults()

DISPLAY = os.environ.get("VERIFY_DISPLAY", ":77")
# Short on purpose: ssh puts its control sockets under each profile HOME, and a
# Unix socket path must stay under 108 bytes.
RUN = pathlib.Path(os.environ.get("VERIFY_RUN") or f"/tmp/vsd-{DISPLAY.lstrip(':')}")
STATE = RUN / "state.json"
LOGS = RUN / "logs"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def load_state():
    try:
        return json.loads(STATE.read_text())
    except (OSError, ValueError):
        return {}


def save_state(st):
    STATE.write_text(json.dumps(st, indent=2))


def start_time(pid):
    """The process's start time (clock ticks since boot), or None."""
    try:
        return int(pathlib.Path(f"/proc/{int(pid)}/stat").read_text().rsplit(") ", 1)[1].split()[19])
    except (OSError, ValueError, IndexError, TypeError):
        return None


def alive(entry):
    """entry: a pid, or [pid, start time] as recorded; a recorded pid only
    counts while the same process (same start time) holds it."""
    pid, start = (entry[0], entry[1]) if isinstance(entry, (list, tuple)) else (entry, None)
    try:
        os.kill(int(pid), 0)
    except (OSError, ValueError, TypeError):
        return False
    try:
        rest = pathlib.Path(f"/proc/{int(pid)}/stat").read_text().rsplit(") ", 1)[1]
    except OSError:
        return False
    if rest[0] == "Z":
        return False
    return start is None or int(rest.split()[19]) == int(start)


def record(st, name, pid):
    st.setdefault("pids", {})[name] = [pid, start_time(pid)]
    save_state(st)


def drop_pid(name):
    st = load_state()
    if st.get("pids", {}).pop(name, None) is not None:
        save_state(st)


def infra_env(**extra):
    """The environment for the bed's own helpers (Xvfb, the buses, the window
    manager, agent, stand-in): the caller's, without LD_LIBRARY_PATH. A build
    env puts an unpacked Debian root's libraries there, and those can be older
    than the system's own (dbus-daemon then refuses to start). Only the app, the
    drivers, sshd and fish get the library path."""
    e = {k: v for k, v in os.environ.items() if k != "LD_LIBRARY_PATH"}
    e.update(extra)
    return e


def spawn(st, name, args, env=None, cwd=None):
    """Start a long-lived helper in its own session; record its pid."""
    LOGS.mkdir(parents=True, exist_ok=True)
    if env is None:
        env = infra_env()
    log = open(LOGS / f"{name}.log", "ab")
    p = subprocess.Popen(args, stdout=log, stderr=subprocess.STDOUT, env=env, cwd=cwd,
                         start_new_session=True)
    record(st, name, p.pid)
    return p


def which(*names):
    for n in names:
        if n and os.path.isabs(n) and os.access(n, os.X_OK):
            return n
        w = shutil.which(n) if n else None
        if w:
            return w
    return None


def write(path, text, mode=None):
    path = pathlib.Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    if mode is not None:
        path.chmod(mode)
    return path


# ---------------------------------------------------------------- display
def display_free():
    n = DISPLAY.lstrip(":")
    return not (pathlib.Path(f"/tmp/.X11-unix/X{n}").exists() or pathlib.Path(f"/tmp/.X{n}-lock").exists())


def up_display(st):
    if not display_free():
        sys.exit(f"display {DISPLAY} is taken (/tmp/.X11-unix or lock file exists); pick another VERIFY_DISPLAY")
    spawn(st, "xvfb", ["Xvfb", DISPLAY, "-screen", "0", "1920x1080x24", "-nolisten", "tcp"])
    sock = pathlib.Path(f"/tmp/.X11-unix/X{DISPLAY.lstrip(':')}")
    for _ in range(50):
        if sock.exists():
            break
        time.sleep(0.2)
    else:
        sys.exit("Xvfb did not come up; see logs/xvfb.log")
    # A session bus of our own: the app and the window manager talk on it,
    # never on someone else's.
    p = subprocess.Popen(["dbus-daemon", "--session", "--nofork", "--print-address"], env=infra_env(),
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
    record(st, "dbus", p.pid)
    st["dbus"] = p.stdout.readline().decode().strip()
    save_state(st)
    wm = os.environ.get("VERIFY_WM", "auto")
    if wm == "auto":
        wm = "openbox" if which("openbox") else ("xfwm4" if which("xfwm4") else "none")
    st["wm"] = wm
    env = infra_env(DISPLAY=DISPLAY, DBUS_SESSION_BUS_ADDRESS=st["dbus"])
    if wm == "openbox":
        spawn(st, "wm", ["openbox"], env=env)
    elif wm == "xfwm4":
        spawn(st, "wm", ["xfwm4", "--compositor=off", "--sm-client-disable"], env=env)
    time.sleep(1.5)


# ---------------------------------------------------------------- stubs
XDG_OPEN = """#!/bin/sh
# verify-sparkdown stand-in for xdg-open: records the call, opens nothing.
printf '%s %s\\n' "$(date +%s.%N)" "$*" >> "{log}"
"""

# A stand-in for the grok CLI: "mcp add" / "mcp remove" edit ~/.grok/config.toml
# the way grok does; anything else runs an idle "agent" until the pane closes.
GROK = r'''#!/bin/sh
cfg="$HOME/.grok/config.toml"
if [ "$1" = mcp ] && [ "$2" = add ]; then
  shift 2; [ "$1" = -s ] && shift 2
  name=$1 cmd=$2; shift 2; [ "$1" = -- ] && shift
  args=""; for a in "$@"; do args="$args\"$a\", "; done
  mkdir -p "$HOME/.grok" || exit 1
  { cat "$cfg" 2>/dev/null; printf '\n[mcp_servers.%s]\ncommand = "%s"\nargs = [%s]\n' "$name" "$cmd" "${args%, }"; } > "$cfg.tmp" &&
    mv "$cfg.tmp" "$cfg" || { echo "Error: failed to write $cfg" >&2; exit 1; }
  echo "added $name"; exit 0
fi
if [ "$1" = mcp ] && [ "$2" = remove ]; then
  python3 - "$cfg" "$3" <<'PY'
import re, sys
p, n = sys.argv[1], sys.argv[2]
try:
    s = open(p).read()
except OSError:
    sys.exit(0)
open(p, "w").write(re.sub(r"\[mcp_servers\.%s\]\n(?:[^\[\n].*\n|\n)*" % re.escape(n), "", s))
PY
  exit 0
fi
[ "$1" = --version ] && { echo "grok 0.0.0-verify-stub"; exit 0; }
echo "grok (verify-sparkdown stub) $*"
while :; do sleep 3600; done
'''

SSH_WRAP = """#!/bin/sh
# ssh reads ~/.ssh/config from the passwd home, not $HOME: point it at the run's config.
exec {ssh} -F "{cfg}" "$@"
"""


def up_stubs(st):
    b = RUN / "bin"
    write(b / "xdg-open", XDG_OPEN.format(log=RUN / "xdg-open.log"), 0o755)
    write(b / "grok", GROK, 0o755)
    st["bin"] = str(b)


# ---------------------------------------------------------------- ssh host
def up_ssh(st):
    sshd = which(os.environ.get("VERIFY_SSHD", ""), "sshd", "/usr/sbin/sshd")
    d = RUN / "ssh"
    d.mkdir(parents=True, exist_ok=True)
    d.chmod(0o700)
    rh = RUN / "remote-home"  # the "host's" HOME: same machine, own HOME
    for sub in (".local/bin", ".config/fish/conf.d", ".cache", "tmux-direct", "tmux-fish"):
        (rh / sub).mkdir(parents=True, exist_ok=True)
    rh.chmod(0o700)
    shutil.copy(RUN / "bin" / "grok", rh / ".local/bin/grok")
    line = 'case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) PATH="$HOME/.local/bin:$PATH";; esac; export PATH\n'
    for f in (".profile", ".bashrc"):
        write(rh / f, line)
    write(rh / ".config/fish/conf.d/path.fish", "fish_add_path -g $HOME/.local/bin\n")
    st["remote_home"] = str(rh)
    if not sshd:
        st["ssh"] = None
        st["ssh_missing"] = "no sshd binary (set VERIFY_SSHD)"
        save_state(st)
        return
    sshd = os.path.abspath(sshd)
    pw = secrets.token_urlsafe(18)
    write(d / "passphrase", pw, 0o600)
    for k in ("host_ed25519", "client_ed25519"):
        for suf in ("", ".pub"):
            (d / (k + suf)).unlink(missing_ok=True)
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(d / "host_ed25519")], check=True)
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", pw, "-C", "verify-sparkdown", "-f", str(d / "client_ed25519")], check=True)
    shutil.copy(d / "client_ed25519.pub", d / "authorized_keys")
    p_bash, p_fish = free_port(), free_port()
    fish = which(os.environ.get("VERIFY_FISH", ""), "fish")
    user = getpass.getuser()
    libexec = pathlib.Path(sshd).resolve().parents[1] / "lib" / "openssh"
    extra = ""
    for key, f in (("SshdSessionPath", "sshd-session"), ("SshdAuthPath", "sshd-auth")):
        if (libexec / f).exists():
            extra += f"{key} {libexec / f}\n"
    sftp = libexec / "sftp-server" if (libexec / "sftp-server").exists() else which("/usr/lib/openssh/sftp-server")
    env_line = (f"SetEnv TMUX_TMPDIR={rh}/tmux-direct HOME={rh} XDG_CONFIG_HOME={rh}/.config "
                f"XDG_DATA_HOME={rh}/.local/share XDG_CACHE_HOME={rh}/.cache\n")
    cfg = (f"ListenAddress 127.0.0.1\nPort {p_bash}\n" + (f"Port {p_fish}\n" if fish else "") +
           f"HostKey {d}/host_ed25519\nPidFile {d}/sshd.pid\nAuthorizedKeysFile {d}/authorized_keys\n" + extra +
           "PubkeyAuthentication yes\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\n"
           f"StrictModes no\nAllowUsers {user}\nAllowTcpForwarding yes\nAllowStreamLocalForwarding yes\n"
           "StreamLocalBindUnlink yes\nPrintMotd no\n"
           # Short, so the late-passphrase journey (item 18) needs seconds, not minutes.
           "LoginGraceTime 20\n" +
           (f"Subsystem sftp {sftp}\n" if sftp else "") + env_line)
    if fish:
        libs = os.environ.get("VERIFY_SSHD_LIBS", "")
        ld = f'export LD_LIBRARY_PATH="{libs}:${{LD_LIBRARY_PATH:-}}"\n' if libs else ""  # sshd does not pass its own environment to sessions
        write(d / "fish-login", f"""#!/bin/sh
{ld}export SHELL="{fish}"
export TMUX_TMPDIR="$HOME/tmux-fish"
mkdir -p "$TMUX_TMPDIR" 2>/dev/null
if [ -n "${{SSH_ORIGINAL_COMMAND:-}}" ]; then exec "{fish}" -c "$SSH_ORIGINAL_COMMAND"; fi
exec "{fish}" -l
""", 0o755)
        cfg += f"Match LocalPort {p_fish}\n    ForceCommand {d}/fish-login\n"
    write(d / "sshd_config", cfg)
    env = dict(os.environ)
    if os.environ.get("VERIFY_SSHD_LIBS"):
        env["LD_LIBRARY_PATH"] = os.environ["VERIFY_SSHD_LIBS"]
    spawn(st, "sshd", [sshd, "-D", "-f", str(d / "sshd_config"), "-E", str(LOGS / "sshd-auth.log")], env=env)
    hostpub = (d / "host_ed25519.pub").read_text().split()[:2]
    kh = f"[127.0.0.1]:{p_bash} {' '.join(hostpub)}\n" + (f"[127.0.0.1]:{p_fish} {' '.join(hostpub)}\n" if fish else "")
    write(d / "known_hosts", kh)
    hosts = [("sd-direct", p_bash)] + ([("sd-fish", p_fish)] if fish else [])
    conf = "".join(f"Host {h}\n    HostName 127.0.0.1\n    Port {p}\n    User {user}\n    IdentityFile {d}/client_ed25519\n"
                   f"    IdentitiesOnly yes\n    UserKnownHostsFile {d}/known_hosts\n    StrictHostKeyChecking yes\n\n"
                   for h, p in hosts)
    write(d / "ssh_config", conf, 0o600)
    write(RUN / "bin" / "ssh", SSH_WRAP.format(ssh=which("ssh"), cfg=d / "ssh_config"), 0o755)
    write(d / "askpass", f"#!/bin/sh\ncat '{d}/passphrase'\n", 0o700)
    sock = d / "agent.sock"
    sock.unlink(missing_ok=True)
    spawn(st, "ssh-agent", ["ssh-agent", "-D", "-a", str(sock)])
    for _ in range(30):
        if sock.exists():
            break
        time.sleep(0.2)
    st["ssh"] = {"hosts": dict(hosts), "agent_sock": str(sock), "key": str(d / "client_ed25519"),
                 "passphrase_file": str(d / "passphrase"), "config": str(d / "ssh_config"),
                 "tmux_direct": f"{rh}/tmux-direct", "tmux_fish": f"{rh}/tmux-fish", "fish": fish}
    save_state(st)
    for _ in range(25):
        r = subprocess.run([str(RUN / "bin" / "ssh"), "-o", "BatchMode=yes", "-o", "ConnectTimeout=3", "sd-direct", "true"],
                           capture_output=True, text=True, env=dict(os.environ, SSH_AUTH_SOCK=str(sock)))
        if "Permission denied" in r.stderr or r.returncode == 0:
            break  # the server answers (no key loaded yet, so a denial is the ready sign)
        time.sleep(0.4)


# ---------------------------------------------------------------- update stand-in
SERVE = r'''import http.server, json, os, ssl, sys, time
D = os.path.dirname(os.path.abspath(__file__))
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with open(os.path.join(D, "requests.log"), "a") as f:
            f.write(f"{time.time():.3f} GET {self.path}\n")
        if not self.path.startswith("/update/"):
            self.send_response(404); self.end_headers(); return
        body = open(os.path.join(D, "latest.json"), "rb").read()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a):
        pass
srv = http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(os.path.join(D, "server.pem"), os.path.join(D, "server.key"))
srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
srv.serve_forever()
'''


def write_manifest(version, notes):
    m = {"version": version, "notes": notes, "pub_date": "2026-12-01T12:00:00Z",
         "platforms": {p: {"signature": "dmVyaWZ5LXNwYXJrZG93biBwbGFjZWhvbGRlcgo=",
                           "url": f"https://github.com/sparkdown/sparkdown/releases/download/v{version}/placeholder",
                           "size": 1} for p in ("linux-x86_64", "darwin-aarch64", "darwin-x86_64", "windows-x86_64")}}
    write(RUN / "upd" / "latest.json", json.dumps(m, indent=2))


DEFAULT_NOTES = ("## Highlights\n\n- **Verify notes one:** the first bullet.\n- **Verify notes two:** run `mkdir -p notes/2026/december`.\n"
                 "- **Verify notes three:** a third bullet.\n")


def up_update(st):
    u = RUN / "upd"
    u.mkdir(parents=True, exist_ok=True)

    def o(*a):
        subprocess.run(["openssl", *a], check=True, capture_output=True)
    o("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "3",
      "-subj", "/CN=verify-sparkdown local CA", "-addext", "basicConstraints=critical,CA:TRUE",
      "-addext", "keyUsage=critical,keyCertSign,cRLSign",
      "-keyout", str(u / "ca.key"), "-out", str(u / "ca.pem"))
    o("req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-subj", "/CN=sparkdown.dev",
      "-keyout", str(u / "server.key"), "-out", str(u / "server.csr"))
    write(u / "san.ext", "subjectAltName=DNS:sparkdown.dev\nextendedKeyUsage=serverAuth\n")
    o("x509", "-req", "-in", str(u / "server.csr"), "-CA", str(u / "ca.pem"), "-CAkey", str(u / "ca.key"),
      "-CAcreateserial", "-days", "3", "-extfile", str(u / "san.ext"), "-out", str(u / "server.pem"))
    write(u / "serve.py", SERVE)
    port = free_port()
    write_manifest("9.9.9", DEFAULT_NOTES)
    spawn(st, "update-server", [sys.executable, str(u / "serve.py"), str(port)])
    # The app's updater runs the system curl, which reads $CURL_HOME/.curlrc:
    # sparkdown.dev:443 goes to the stand-in, trusting only the run's CA.
    write(u / "curlhome" / ".curlrc", f'connect-to = "sparkdown.dev:443:127.0.0.1:{port}"\ncacert = "{u}/ca.pem"\n')
    st["update"] = {"port": port, "dir": str(u), "curl_home": str(u / "curlhome")}
    save_state(st)
    time.sleep(0.5)


def up_a11y(st):
    """An accessibility bus of our own (AT-SPI), so journeys can read and press
    GTK prompts by name. Uses at-spi2-core from the system, or from
    VERIFY_ATSPI_ROOT (an unpacked at-spi2-core + gir1.2-atspi-2.0)."""
    root = pathlib.Path(os.environ.get("VERIFY_ATSPI_ROOT", "/"))
    conf = root / "usr/share/defaults/at-spi2/accessibility.conf"
    reg = next((p for p in (root / "usr/libexec/at-spi2-registryd", root / "usr/lib/at-spi2-registryd",
                            root / "usr/lib/at-spi2-core/at-spi2-registryd") if p.exists()), None)
    typelib = next((str(p.parent) for p in root.glob("usr/lib/*/girepository-1.0/Atspi-2.0.typelib")), None) or \
        next((str(p.parent) for p in root.glob("usr/lib/girepository-1.0/Atspi-2.0.typelib")), None)
    if not (conf.exists() and reg and typelib):
        st["a11y"] = None
        save_state(st)
        return
    p = subprocess.Popen(["dbus-daemon", f"--config-file={conf}", "--nofork", "--print-address"], env=infra_env(),
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
    record(st, "a11y-bus", p.pid)
    addr = p.stdout.readline().decode().strip()
    env = infra_env(DISPLAY=DISPLAY, DBUS_SESSION_BUS_ADDRESS=st["dbus"], AT_SPI_BUS_ADDRESS=addr)
    spawn(st, "a11y-registry", [str(reg)], env=env)
    st["a11y"] = {"address": addr, "typelib": typelib}
    save_state(st)
    time.sleep(0.5)


def up():
    st = load_state()
    if st.get("pids") and any(alive(p) for p in st["pids"].values()):
        sys.exit(f"{RUN} already has a running bed (harness.py doctor / down)")
    RUN.mkdir(parents=True, exist_ok=True)
    RUN.chmod(0o700)
    st = {"display": DISPLAY, "run": str(RUN), "started": time.time(), "pids": {}}
    save_state(st)
    up_display(st)
    up_stubs(st)
    up_ssh(st)
    up_update(st)
    up_a11y(st)
    save_state(st)
    print(json.dumps({k: st.get(k) for k in ("display", "run", "wm")}))
    return doctor()


def doctor():
    st = load_state()
    ok = True
    rows = []
    if not st:
        print(f"no bed at {RUN} (run harness.py up)")
        return 1
    for name, ent in st.get("pids", {}).items():
        a = alive(ent)
        pid = ent[0] if isinstance(ent, list) else ent
        if name.startswith(("app-", "driver-")):
            rows.append(f"{'up  ' if a else 'gone'} {name} pid {pid}")
            continue
        rows.append(f"{'ok  ' if a else 'DOWN'} {name} pid {pid}")
        ok &= a
    if which("xdpyinfo"):
        r = subprocess.run(["xdpyinfo"], capture_output=True, text=True, env=dict(os.environ, DISPLAY=st["display"]))
        rows.append(("ok   " if r.returncode == 0 else "DOWN ") + f"X display {st['display']} answers")
        ok &= r.returncode == 0
    if st.get("ssh"):
        r = subprocess.run([f"{st['bin']}/ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=3", "sd-direct", "true"],
                           capture_output=True, text=True, env=dict(os.environ, SSH_AUTH_SOCK=st["ssh"]["agent_sock"]))
        answers = r.returncode == 0 or "Permission denied" in r.stderr
        rows.append(("ok   " if answers else "DOWN ") + f"test sshd answers on sd-direct ({r.stderr.strip()[-60:] or 'connected'})")
        ok &= answers
    else:
        rows.append(f"MISSING test sshd: {st.get('ssh_missing')}; run scripts/bootstrap.py (remote journeys need it)")
        ok = False
    if st.get("update"):
        r = subprocess.run(["curl", "-sS", "--max-time", "5", "https://sparkdown.dev/update/linux-x86_64/x86_64/0.0.1"],
                           capture_output=True, text=True, env=dict(os.environ, CURL_HOME=st["update"]["curl_home"]))
        good = r.returncode == 0 and '"version"' in r.stdout
        rows.append(("ok   " if good else "DOWN ") + "update stand-in serves the manifest through curl" + ("" if good else f": {r.stderr.strip()[:120]}"))
        ok &= good
    rows.append(("ok   " if st.get("a11y") else "skip ") + "accessibility bus (GTK prompt text and buttons)" +
                ("" if st.get("a11y") else ": not available (run scripts/bootstrap.py); prompt text checks report PARTIAL"))
    print("\n".join(rows))
    print("DOCTOR: OK" if ok else "DOCTOR: NOT READY")
    return 0 if ok else 1


def down():
    st = load_state()
    pids = st.get("pids", {})
    # Apps and drivers first, the display last.
    order = sorted(pids.items(), key=lambda kv: (0 if kv[0].startswith(("app-", "driver-")) else 2 if kv[0] == "xvfb" else 1))
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for name, ent in order:
            if alive(ent):  # only while the same process still holds the pid
                try:
                    os.kill(int(ent[0] if isinstance(ent, list) else ent), sig)
                except OSError:
                    pass
        time.sleep(1.5)
    # tmux servers this run's profiles and remote HOME started: exact sockets under $VERIFY_RUN.
    socks = [p for p in RUN.glob("**/default") if p.is_socket()] if RUN.exists() else []
    for sock in socks:
        subprocess.run(["tmux", "-S", str(sock), "kill-server"], capture_output=True)
    shutil.rmtree(RUN, ignore_errors=True)
    print(f"down: stopped {len(order)} recorded processes and {len(socks)} tmux servers, removed {RUN}")
    return 0


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else "doctor"
    sys.exit({"up": up, "doctor": doctor, "down": down,
              "env": lambda: print(json.dumps(load_state(), indent=2)) or 0}[cmd]())
