"""verify-sparkdown driving library: one App per journey, driven over
tauri-driver + WebKitWebDriver (web content), xdotool/wmctrl (native windows
and GTK prompts), tmux (terminal sessions) and the run's test sshd.

Read SKILL.md first. Nothing here touches the user's own HOME, tmux server,
ssh config or agent: every path is under the run dir ($VERIFY_RUN)."""
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import time

HERE = pathlib.Path(__file__).resolve().parent
REPO = HERE.parents[3]  # .cursor/skills/verify-sparkdown/scripts -> repo root
sys.path.insert(0, str(REPO / "e2e" / "lib"))
sys.path.insert(0, str(HERE))
import harness  # noqa: E402
import wd  # noqa: E402

UID = os.getuid()
ELEM = wd.ELEM
BACKTICK = "\u0060"
TITLE_JS = wd.TITLE_JS


class JourneyFail(AssertionError):
    pass


def check(cond, msg):
    if not cond:
        raise JourneyFail(msg)


def wait_for(pred, secs=20, step=0.4, what=None):
    end = time.time() + secs
    while True:
        err = None
        try:
            last = pred()
        except Exception as e:  # noqa: BLE001
            last, err = None, e
        if last:
            return last
        if time.time() > end:
            if what:
                raise JourneyFail(f"timed out after {secs}s waiting for {what}" + (f" ({str(err)[:200]})" if err else ""))
            return last
        time.sleep(step)


def free_port():
    return harness.free_port()


class Ctx:
    """The run: bed state, evidence dir, app binary."""

    def __init__(self, bin_path, evidence, repo=REPO):
        self.st = harness.load_state()
        if not self.st:
            sys.exit("no bed: run harness.py up first")
        self.bin = os.path.abspath(bin_path)
        self.ev = pathlib.Path(evidence)
        self.ev.mkdir(parents=True, exist_ok=True)
        self.repo = pathlib.Path(repo)
        self.run = pathlib.Path(self.st["run"])
        self.display = self.st["display"]
        self.ssh = self.st.get("ssh") or {}
        self.rh = pathlib.Path(self.st["remote_home"])
        self.webkit = harness.which(os.environ.get("VERIFY_WEBKIT_DRIVER", ""), "WebKitWebDriver", "/usr/bin/WebKitWebDriver")
        self.tauri_driver = harness.which(os.environ.get("VERIFY_TAURI_DRIVER", ""), "tauri-driver",
                                          os.path.expanduser("~/.cargo/bin/tauri-driver"))

    def xenv(self):
        return dict(os.environ, DISPLAY=self.display, DBUS_SESSION_BUS_ADDRESS=self.st["dbus"])

    # --- the ssh host (this machine with its own HOME)
    def rtmux_sock(self, host="direct"):
        return self.rh / f"tmux-{host}" / f"tmux-{UID}" / "default"

    def rtmux(self, *args, host="direct"):
        p = subprocess.run(["tmux", "-S", str(self.rtmux_sock(host)), *args], capture_output=True, text=True)
        return p.stdout.strip() if p.returncode == 0 else ""

    def _tmux_ls(self, sock):
        p = subprocess.run(["tmux", "-S", str(sock), "ls", "-F", "#{session_name} #{session_attached}"], capture_output=True, text=True)
        if p.returncode == 0:
            return dict(line.rsplit(" ", 1) for line in p.stdout.strip().splitlines() if line.strip())
        err = (p.stderr or "").strip()
        if any(msg in err for msg in ("no server running", "No such file or directory", "no sessions")):
            return {}
        raise JourneyFail(f"tmux ls failed on {sock} (exit {p.returncode}): {err[:200]}")

    def rsessions(self, host="direct"):
        return self._tmux_ls(self.rtmux_sock(host))

    def rtmux_reset(self):
        for h in ("direct", "fish"):
            if self.rtmux_sock(h).is_socket():
                subprocess.run(["tmux", "-S", str(self.rtmux_sock(h)), "kill-server"], capture_output=True)

    def agent(self, *args):
        env = dict(os.environ, SSH_AUTH_SOCK=self.ssh["agent_sock"], SSH_ASKPASS=str(pathlib.Path(self.ssh["key"]).parent / "askpass"),
                   SSH_ASKPASS_REQUIRE="force", DISPLAY=self.display)
        return subprocess.run(["ssh-add", *args], capture_output=True, text=True, env=env)

    def agent_load(self):
        r = self.agent(self.ssh["key"])
        check(r.returncode == 0, f"ssh-add failed: {r.stderr.strip()[:200]}")

    def agent_clear(self):
        self.agent("-D")

    def passphrase(self):
        return pathlib.Path(self.ssh["passphrase_file"]).read_text().strip()

    def remote_grok_entry(self, present):
        cfg = self.rh / ".grok" / "config.toml"
        if present:
            cfg.parent.mkdir(parents=True, exist_ok=True)
            cfg.write_text('[mcp_servers.sparkdown]\ncommand = "x"\nargs = ["--mcp-stdio"]\n')
        elif cfg.exists():
            cfg.unlink()

    def sshd_log(self):
        try:
            return (self.run / "logs" / "sshd-auth.log").read_text(errors="replace")
        except OSError:
            return ""

    def sshd_children(self):
        """PIDs of active child processes forked by the run's test sshd."""
        pid_file = pathlib.Path(self.ssh["key"]).parent / "sshd.pid"
        if not pid_file.exists():
            return []
        try:
            ppid = int(pid_file.read_text().strip())
        except ValueError:
            return []
        kids = []
        for entry in pathlib.Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            try:
                stat = (entry / "stat").read_text()
                after = stat.rsplit(")", 1)[1].split()
                if int(after[1]) == ppid:
                    kids.append(int(entry.name))
            except (OSError, IndexError, ValueError):
                continue
        return kids

    def xdg_open_calls(self):
        try:
            return [ln.split(" ", 1)[1] for ln in (self.run / "xdg-open.log").read_text().splitlines() if " " in ln]
        except OSError:
            return []

    def update_requests(self):
        try:
            return (self.run / "upd" / "requests.log").read_text().splitlines()
        except OSError:
            return []

    def manifest(self, version, notes=None):
        harness.write_manifest(version, notes or harness.DEFAULT_NOTES)


class App:
    """One SparkDown process with its own profile, started by tauri-driver."""

    def __init__(self, ctx, jid, profile=None):
        self.ctx = ctx
        self.jid = jid
        self.ev = ctx.ev / jid
        self.ev.mkdir(parents=True, exist_ok=True)
        self.n = 0
        self.p = pathlib.Path(profile) if profile else ctx.run / "p" / jid
        self.home = self.p / "h"  # short: ssh control sockets live under it
        self.s = None
        self.driver = None
        self.log = open(self.ev / "journey.log", "a")
        if not profile:
            # A journey starts from an empty profile, even in a bed that ran it before:
            # an ssh control master left under the old profile would answer the
            # first connect without asking for the passphrase.
            self.stop_masters()
            shutil.rmtree(self.p, ignore_errors=True)
        self.make_profile()

    def stop_masters(self):
        """End the ssh control masters (ControlPersist) this profile's app left
        behind: only processes whose title is this profile's own socket dir."""
        prefix = f"ssh: {self.home}/.ssh/"
        for d in pathlib.Path("/proc").iterdir():
            if not d.name.isdigit():
                continue
            try:
                cmd = (d / "cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")
                if cmd.startswith(prefix):
                    os.kill(int(d.name), signal.SIGTERM)
            except (OSError, ValueError):
                continue

    # ------------------------------------------------------------ profile
    def make_profile(self):
        """An empty data dir: no config.json; the app creates everything."""
        for d in (".config", ".local/share", ".cache", ".local/bin", ".ssh"):
            (self.home / d).mkdir(parents=True, exist_ok=True)
        for d in ("xdg", "tmux"):
            (self.p / d).mkdir(parents=True, exist_ok=True)
            (self.p / d).chmod(0o700)
        (self.home / ".ssh").chmod(0o700)
        if self.ctx.ssh:
            shutil.copy(self.ctx.ssh["config"], self.home / ".ssh" / "config")
        prof = self.home / ".profile"
        if not prof.exists():
            prof.write_text(f'PATH="{self.home}/.local/bin:{self.ctx.st["bin"]}:$PATH"\n')
        lp = self.p / "local-proj"
        if not lp.exists():
            lp.mkdir(parents=True)
            (lp / "notes.md").write_text("# Local project\n\nThe agent chips here start local agents.\n")
            subprocess.run(["git", "init", "-q", "-b", "main", str(lp)], capture_output=True)
            for a in (["add", "-A"], ["-c", "user.name=v", "-c", "user.email=v@example.invalid", "commit", "-qm", "init"]):
                subprocess.run(["git", "-C", str(lp), *a], capture_output=True)
        rp = self.ctx.rh / "remote-proj"
        if not rp.exists():
            rp.mkdir(parents=True)
            (rp / "notes.md").write_text("# Remote project\n\nOpened on the test host.\n")

    def config_path(self):
        return self.home / ".config" / "com.sparkdown.editor" / "config.json"

    def config(self):
        try:
            return json.loads(self.config_path().read_text())
        except (OSError, ValueError):
            return {}

    def env(self):
        e = self.ctx.xenv()
        e.update(HOME=str(self.home), XDG_CONFIG_HOME=str(self.home / ".config"),
                 XDG_DATA_HOME=str(self.home / ".local/share"), XDG_CACHE_HOME=str(self.home / ".cache"),
                 XDG_RUNTIME_DIR=str(self.p / "xdg"), TMUX_TMPDIR=str(self.p / "tmux"),
                 CURL_HOME=self.ctx.st["update"]["curl_home"],
                 PATH=f"{self.ctx.st['bin']}:{self.home}/.local/bin:/usr/local/bin:/usr/bin:/bin")
        if self.ctx.ssh:
            e["SSH_AUTH_SOCK"] = self.ctx.ssh["agent_sock"]
        if self.ctx.st.get("a11y"):
            e["AT_SPI_BUS_ADDRESS"] = self.ctx.st["a11y"]["address"]
            e.pop("NO_AT_BRIDGE", None)
        for k in ("TMUX", "TMUX_PANE", "SPARKDOWN_FOLDER", "SPARKDOWN_MCP", "SPARKDOWN_MCP_TOKEN"):
            e.pop(k, None)
        return e

    # ------------------------------------------------------------ launch
    def say(self, *a):
        line = time.strftime("%H:%M:%S ") + " ".join(str(x) for x in a)
        self.log.write(line + "\n")
        self.log.flush()

    def launch(self, folder=None, wait=True):
        """Start the app (folder=None: no folder argument). Ready = the page
        answers and shows the app shell (#app), not just a live process."""
        args = [str(folder)] if folder else []
        for attempt in range(3):
            self.end_session()
            port, nport = free_port(), free_port()
            st = harness.load_state()
            self.driver = harness.spawn(st, f"driver-{self.jid}", [self.ctx.tauri_driver, "--port", str(port), "--native-port", str(nport),
                                                                       "--native-driver", self.ctx.webkit], env=self.env())
            self.base = f"http://127.0.0.1:{port}"
            for _ in range(40):
                try:
                    socket.create_connection(("127.0.0.1", port), timeout=0.5).close()
                    break
                except OSError:
                    time.sleep(0.25)
            time.sleep(0.5)
            try:
                self.s = wd.Session(self.base, {"tauri:options": {"application": self.ctx.bin, "args": args}})
                break
            except wd.WebDriverError as e:
                # The driver sometimes drops the first session request while it starts.
                self.say(f"session attempt {attempt + 1} failed: {e}")
                if attempt == 2:
                    raise
        self.say("launched", args, "driver pid", self.driver.pid, "app pid", self.app_pid())
        if self.app_pid():
            harness.record(harness.load_state(), f"app-{self.jid}", self.app_pid())
        if wait:
            wait_for(lambda: self.s.js("return !!document.getElementById('app') && document.readyState === 'complete'"),
                     30, what="the app shell (#app) to load")
            time.sleep(2.5)
        return self

    def app_pid(self):
        """The app: the child of the WebKitWebDriver our tauri-driver started."""
        if not self.driver:
            return None
        def kids(pid):
            return [int(p.name) for p in pathlib.Path("/proc").iterdir() if p.name.isdigit() and _ppid(p.name) == pid]
        for wk in kids(self.driver.pid):
            for app in kids(wk):
                return app
        return None

    def alive(self):
        pid = self.app_pid()
        return bool(pid) and harness.alive(pid)

    def end_session(self):
        if self.s:
            try:
                self.s.quit()
            except Exception:  # noqa: BLE001
                pass
            self.s = None
        if self.driver:
            pid = self.app_pid()
            try:
                os.killpg(self.driver.pid, signal.SIGTERM)  # the group our tauri-driver leads
            except OSError:
                pass
            for sig in (signal.SIGTERM, signal.SIGKILL):
                if pid and harness.alive(pid):
                    try:
                        os.kill(pid, sig)
                    except OSError:
                        pass
                    time.sleep(1)
            try:
                self.driver.wait(5)
            except Exception:  # noqa: BLE001
                pass
            self.driver = None
            harness.drop_pid(f"driver-{self.jid}")
            harness.drop_pid(f"app-{self.jid}")

    def close(self):
        """End the journey: app, driver, and this profile's tmux server.
        When a journey is failing (an exception is in flight), the screen and
        the open windows are captured first, so a failure always has a picture."""
        if sys.exc_info()[0] is not None and getattr(self, "s", None) is not None:
            try:
                self.shot("on-failure")
                self.say("on failure: windows", [(l, t) for _, l, t in self.windows()])
            except Exception:  # noqa: BLE001
                pass
        self.end_session()
        self.stop_masters()
        if self.tmux_sock().is_socket():
            subprocess.run(["tmux", "-S", str(self.tmux_sock()), "kill-server"], capture_output=True)
        self.log.close()

    # ------------------------------------------------------------ evidence
    def shot(self, name):
        """Full-display screenshot (shows native GTK prompts too)."""
        self.n += 1
        path = self.ev / f"{self.n:02d}-{name}.png"
        try:
            from PIL import ImageGrab
            ImageGrab.grab(xdisplay=self.ctx.display).save(str(path))
        except Exception:  # noqa: BLE001
            subprocess.run(["import", "-window", "root", str(path)], capture_output=True, env=self.ctx.xenv())
        self.say("shot", path.name)
        return path

    def save(self, name, data):
        path = self.ev / name
        path.write_text(data if isinstance(data, str) else json.dumps(data, indent=2))
        return path

    # ------------------------------------------------------------ windows
    def windows(self):
        """[(handle, label, title)] for every webview."""
        out = []
        for h in self.s.handles():
            try:
                self.s.switch(h)
                r = self.s.js_async(TITLE_JS) or {}
                out.append((h, r.get("label"), r.get("title")))
            except Exception:  # noqa: BLE001
                out.append((h, None, None))
        return out

    def use(self, match, secs=20, exclude=()):
        """Switch WebDriver to the window whose title matches the regex
        'match' (or whose label equals it)."""
        def find():
            for h, label, title in self.windows():
                if h in exclude:
                    continue
                if label == match or (title and re.search(match, title)):
                    self.s.switch(h)
                    return h
            return None
        return wait_for(find, secs, what=f"a window matching {match!r}")

    def title(self):
        r = self.s.js_async(TITLE_JS) or {}
        return r.get("title") or ""

    def label(self):
        return self.s.js("return window.__TAURI_INTERNALS__.metadata.currentWindow.label")

    def xwins(self, name):
        r = subprocess.run(["xdotool", "search", "--name", name], capture_output=True, text=True, env=self.ctx.xenv())
        return r.stdout.split()

    def xid(self, title=None):
        """X window id of the current webview's window (by its exact title).

        GTK also keeps unmapped helper windows with the same title, so only
        visible ones count, and the largest wins."""
        t = title or self.title()
        r = subprocess.run(["xdotool", "search", "--onlyvisible", "--name", "^" + re.escape(t) + "$"],
                           capture_output=True, text=True, env=self.ctx.xenv())
        best = None
        for w in r.stdout.split():
            g = subprocess.run(["xdotool", "getwindowgeometry", w], capture_output=True, text=True, env=self.ctx.xenv()).stdout
            m = re.search(r"Geometry: (\d+)x(\d+)", g)
            area = int(m.group(1)) * int(m.group(2)) if m else 0
            if best is None or area > best[0]:
                best = (area, w)
        return best[1] if best else None

    def native(self, title, key, secs=8):
        """Answer a native GTK prompt titled 'title': Return = its default
        (OK) button, Escape = Cancel. Returns True when one was answered."""
        w = wait_for(lambda: (self.xwins("^" + re.escape(title) + "$") or [None])[0], secs)
        if not w:
            return False
        e = self.ctx.xenv()
        subprocess.run(["xdotool", "windowactivate", "--sync", w], env=e, capture_output=True)
        subprocess.run(["xdotool", "windowfocus", "--sync", w], env=e, capture_output=True)
        time.sleep(0.4)
        subprocess.run(["xdotool", "key", key], env=e, capture_output=True)
        self.say("native", title, key)
        wait_for(lambda: w not in self.xwins("^" + re.escape(title) + "$"), 6)
        return True

    def prompts(self, press=None):
        """GTK prompts of the app over the bed's accessibility bus:
        [{name, role, text, buttons, pressed}]; [] when the bed has none.
        With press="Don't Save", activates that button."""
        a = self.ctx.st.get("a11y")
        if not a:
            return []
        env = dict(self.ctx.xenv(), AT_SPI_BUS_ADDRESS=a["address"], GI_TYPELIB_PATH=a["typelib"])
        args = ["/usr/bin/python3", str(REPO / "e2e" / "linux" / "atspi_dialogs.py")] + (["--press", press] if press else [])
        try:
            p = subprocess.run(args, capture_output=True, text=True, timeout=30, env=env)
            out = json.loads(p.stdout or "[]")
        except Exception as e:  # noqa: BLE001
            self.say("at-spi failed", e)
            return []
        self.say("prompts", json.dumps(out)[:600])
        return out

    def answer(self, title, button, key, secs=8):
        """Answer the GTK prompt titled 'title'. Reads its text first (over
        AT-SPI when the bed has it), then presses 'button' by name, or falls
        back to 'key' (Return = default button, Escape = Cancel).
        Returns the prompt text ('' when unreadable), or None when no prompt showed."""
        w = wait_for(lambda: (self.xwins("^" + re.escape(title) + "$") or [None])[0], secs)
        if not w:
            return None
        time.sleep(0.5)
        ds = [d for d in self.prompts() if d.get("name") == title or title in d.get("text", "")]
        text = ds[0]["text"] if ds else ""
        pressed = False
        if ds and button:
            done = self.prompts(press=button)
            pressed = any(p for d in done for p in d.get("pressed", []) if not p.startswith("failed"))
        if not pressed:
            self.native(title, key, 2)
        else:
            self.say("pressed", repr(button), "in", title)
            wait_for(lambda: w not in self.xwins("^" + re.escape(title) + "$"), 6)
        self.save(f"prompt-{self.n:02d}-{re.sub('[^a-z]+', '-', title.lower())}.txt", text or "(text not readable: no accessibility bus)")
        return text

    def native_open(self, title):
        return bool(self.xwins("^" + re.escape(title) + "$"))

    def resize(self, width, height=700):
        w = self.xid()
        check(w, "no X window for the current webview")
        subprocess.run(["xdotool", "windowsize", w, str(width), str(height)], env=self.ctx.xenv(), capture_output=True)
        time.sleep(1.5)

    # ------------------------------------------------------------ input
    def key(self, *keys):
        self.s.chord(*keys)
        time.sleep(0.4)

    def js(self, script, *args):
        return self.s.js(script, *args)

    def visible(self, css):
        return bool(self.s.js("const e=document.querySelector(arguments[0]); return !!e && e.offsetParent!==null && !e.classList.contains('hidden')", css))

    def click_css(self, css, wait=10):
        el = self.s.find(css, wait)
        self.s.click(el)
        time.sleep(0.4)

    def click_text(self, css, text, wait=10):
        """Click the first visible 'css' element whose text contains 'text'."""
        def find():
            return self.s.js("""const [c,t]=arguments; return [...document.querySelectorAll(c)].find(e=>e.offsetParent!==null && e.textContent.toLowerCase().includes(t.toLowerCase())) || null""", css, text)
        el = wait_for(find, wait, what=f"{css} with text {text!r}")
        self.s.click(el[ELEM])
        time.sleep(0.4)

    def click_at(self, x, y, button=0):
        """A real pointer click at viewport coordinates (where the user's
        pointer is), not at wherever an element has moved to."""
        acts = [{"type": "pointerMove", "x": int(x), "y": int(y), "origin": "viewport", "duration": 0},
                {"type": "pointerDown", "button": button}, {"type": "pause", "duration": 60},
                {"type": "pointerUp", "button": button}]
        self.s.cmd("POST", "/actions", {"actions": [{"type": "pointer", "id": "mouse", "parameters": {"pointerType": "mouse"}, "actions": acts}]})
        try:
            self.s.cmd("DELETE", "/actions")
        except Exception:  # noqa: BLE001
            pass
        time.sleep(0.4)

    def screen_origin(self):
        """Top-left of the current window's client area on the X screen."""
        geo = subprocess.run(["xdotool", "getwindowgeometry", "--shell", self.xid()], capture_output=True, text=True, env=self.ctx.xenv()).stdout
        g = dict(ln.split("=", 1) for ln in geo.split() if "=" in ln)
        return int(g["X"]), int(g["Y"])

    def xclick(self, x, y, button=1):
        """A click through the X server (XTEST) at viewport coordinates:
        exactly what a mouse does. button: 1 left, 2 middle, 3 right.
        WebDriver's synthesized non-left clicks also fire 'click' in
        WebKitGTK, a real middle click does not; use this for them."""
        ox, oy = self.screen_origin()
        e = self.ctx.xenv()
        subprocess.run(["xdotool", "mousemove", str(ox + int(x)), str(oy + int(y))], env=e, capture_output=True)
        time.sleep(0.2)
        subprocess.run(["xdotool", "click", str(button)], env=e, capture_output=True)
        time.sleep(0.5)

    def mouse_away(self):
        """Park the pointer in the window's top-left corner, away from the content."""
        ox, oy = self.screen_origin()
        subprocess.run(["xdotool", "mousemove", str(ox + 3), str(oy + 3)], env=self.ctx.xenv(), capture_output=True)
        time.sleep(0.3)

    def xkey(self, *keys):
        """Press keys through the X server (XTEST) after activating this window:
        a real keyboard event, not WebDriver's synthesized one (WebKit's
        :focus-visible follows the real input source)."""
        xid = self.xid()
        e = self.ctx.xenv()
        if xid:
            subprocess.run(["xdotool", "windowactivate", "--sync", xid], env=e, capture_output=True)
            subprocess.run(["xdotool", "windowfocus", "--sync", xid], env=e, capture_output=True)
        for k in keys:
            subprocess.run(["xdotool", "key", k], env=e, capture_output=True)
            time.sleep(0.4)

    def grab_rect(self, rect, path=None):
        """The X-screen pixels of a viewport rect [l, t, r, b] (WebGL and
        outlines included), as a PIL image."""
        from PIL import ImageGrab
        ox, oy = self.screen_origin()
        im = ImageGrab.grab(xdisplay=self.ctx.display).crop((ox + int(rect[0]), oy + int(rect[1]), ox + int(rect[2]), oy + int(rect[3])))
        if path:
            im.save(str(path))
        return im

    def crop_dark(self, el, path):
        """Screenshot the element's rect from the X screen (canvas content
        included) and count dark pixels: a blank pane has almost none."""
        from PIL import ImageGrab
        r = self.s.js("const r=arguments[0].getBoundingClientRect(); return [r.left, r.top, r.right, r.bottom]", {ELEM: el})
        ox, oy = self.screen_origin()
        im = ImageGrab.grab(xdisplay=self.ctx.display).crop((ox + int(r[0]), oy + int(r[1]), ox + int(r[2]), oy + int(r[3])))
        im.save(str(path))
        return sum(1 for p in im.convert("L").getdata() if p < 110)

    def el_center(self, el):
        return self.s.js("const r=arguments[0].getBoundingClientRect(); return [r.left+r.width/2, r.top+r.height/2]", {ELEM: el})

    def type_keys(self, text):
        acts = []
        for ch in text:
            k = {"\n": wd.KEYS["enter"], "\t": "\ue004"}.get(ch, ch)
            acts += [{"type": "keyDown", "value": k}, {"type": "keyUp", "value": k}]
        self.s.cmd("POST", "/actions", {"actions": [{"type": "key", "id": "kbd", "actions": acts}]})
        time.sleep(0.3)

    def palette(self, text, pick=None, keyboard=False):
        """Ctrl+Shift+P, type, and pick the first item containing 'pick' (default: the text)."""
        self.key("ctrl", "shift", "p")
        inp = self.s.find(".pal-input", 8)
        self.s.type(inp, text)
        time.sleep(0.8)
        items = self.s.js("return [...document.querySelectorAll('.pal-item')].map(e=>e.textContent)")
        self.say("palette", text, "->", items[:6])
        target = pick or text
        if keyboard:
            idx = wait_for(
                lambda: self.s.js(
                    "const needle = arguments[0].toLowerCase();"
                    "const i = [...document.querySelectorAll('.pal-item')].findIndex(e => (e.textContent || '').toLowerCase().includes(needle));"
                    # A one-element list, so the first position (0) is still a found item for wait_for.
                    "return i >= 0 ? [i] : null;",
                    target,
                ),
                6,
                what=f"palette item {target!r}",
            )
            idx = idx[0]
            if idx:
                self.xkey(*(["Down"] * idx))
            self.xkey("Return")
        else:
            self.click_text(".pal-item", target, 6)
        time.sleep(0.8)

    # ------------------------------------------------------------ terminals
    def terminal_drawer_open(self):
        return bool(self.s.js(
            "const p = document.getElementById('terminal-panel');"
            "return !!(p && !p.classList.contains('hidden') && p.offsetParent !== null);"
        ))

    def open_terminal(self):
        """Ctrl+backtick when the drawer is closed (the shortcut toggles the drawer)."""
        if not self.terminal_drawer_open():
            self.key("ctrl", BACKTICK)
            # A shortcut sent while the page is still loading is lost; retry only
            # if the drawer itself stayed closed so a slow pane never toggles it off.
            if not wait_for(self.terminal_drawer_open, 6):
                self.say("terminal drawer still closed after the first Ctrl+backtick; sending it again")
                self.key("ctrl", BACKTICK)
        wait_for(lambda: self.panes(), 15, what="a terminal pane")
        time.sleep(1.5)

    def panes(self):
        return self.s.js("""return [...document.querySelectorAll('#terminal-host .terminal-pane')].filter(p=>p.offsetParent!==null).map((p,i)=>({
            i, id: p.dataset.termId, name: (p.querySelector('.terminal-pane-name')||{}).textContent,
            cwd: (p.querySelector('.terminal-pane-cwd')||{}).textContent, header: (p.querySelector('.terminal-pane-header')||{}).textContent.replace(/\\s+/g,' ').trim(),
            chip: !!p.querySelector('.terminal-agent-btn'),
            focused: !!p.querySelector('.xterm.focus') || p.classList.contains('focused') || p.classList.contains('is-focused')}))""") or []

    def term_send(self, text, pane=None):
        """Type into a terminal pane (default: the one with the agent chips, i.e. the focused one)."""
        idx = pane
        if idx is None:
            ps = self.panes()
            idx = next((p["i"] for p in ps if p["chip"]), next((p["i"] for p in ps if p["focused"]), 0))
        el = self.s.js("return [...document.querySelectorAll('#terminal-host .terminal-pane')].filter(p=>p.offsetParent!==null)[arguments[0]].querySelector('.xterm-helper-textarea')", idx)
        self.s.type(el[ELEM], text)
        time.sleep(0.6)

    def chip_rect(self):
        return self.s.js("""const b=[...document.querySelectorAll('#terminal-host .terminal-pane .terminal-agent-btn[data-bin=grok]')].find(e=>e.offsetParent!==null);
            if(!b) return null; const panes=[...document.querySelectorAll('#terminal-host .terminal-pane')].filter(p=>p.offsetParent!==null);
            const r=b.getBoundingClientRect(); return {x:r.left+r.width/2, y:r.top+r.height/2, pane: panes.indexOf(b.closest('.terminal-pane'))}""")

    def tmux_sock(self):
        return self.p / "tmux" / f"tmux-{UID}" / "default"

    def ltmux(self, *args):
        p = subprocess.run(["tmux", "-S", str(self.tmux_sock()), *args], capture_output=True, text=True)
        return p.stdout.strip() if p.returncode == 0 else ""

    def lsessions(self):
        return self.ctx._tmux_ls(self.tmux_sock())

    def capture(self, session, sock=None):
        args = ["tmux", "-S", str(sock or self.tmux_sock()), "capture-pane", "-p", "-t", f"={session}:"]
        return subprocess.run(args, capture_output=True, text=True).stdout

    def pane_commands(self, sock=None):
        out = subprocess.run(["tmux", "-S", str(sock or self.tmux_sock()), "list-panes", "-a", "-F", "#{session_name} #{pane_current_command}"],
                             capture_output=True, text=True).stdout
        return [ln.split(" ", 1) for ln in out.splitlines() if " " in ln]

    # ------------------------------------------------------------ remote
    def open_remote(self, host, path, new_window=False, typed_host=None):
        """File > Open Remote Folder (Ctrl+Shift+O): host, folder, the
        new-window box, Connect."""
        self.key("ctrl", "shift", "o")
        wait_for(lambda: self.visible(".remote-dialog"), 8, what="the Open Remote Folder dialog")
        if typed_host:
            self.s.js("const s=document.querySelector('select[aria-label=\"SSH host\"]'); if(!s) return; const o=[...s.options].find(o=>!o.value || /type|other|enter|manual/i.test(o.textContent)); if(o){s.value=o.value; s.dispatchEvent(new Event('change',{bubbles:true}));}")
            inp = self.s.find("input[aria-label^='SSH host (']", 5)
            self.s.type(inp, typed_host)
        else:
            ok = self.s.js("""const s=document.querySelector('select[aria-label="SSH host"]'); const o=[...s.options].find(o=>o.value===arguments[0]||o.textContent.trim()===arguments[0]);
                if(!o) return [...s.options].map(o=>o.textContent).join('|'); s.value=o.value; s.dispatchEvent(new Event('change',{bubbles:true})); return true""", host)
            check(ok is True, f"host {host} not in the picker: {ok}")
        p = self.s.find("input[aria-label='Remote folder path']", 5)
        self.s.js("arguments[0].value=''; arguments[0].dispatchEvent(new Event('input',{bubbles:true}))", {ELEM: p})
        self.s.type(p, path)
        nw = self.s.js("const c=document.querySelector('.remote-dialog .remote-check input[type=checkbox]'); return c?c.checked:null")
        if nw is not None and bool(nw) != bool(new_window):
            self.s.click(self.s.find(".remote-dialog .remote-check input[type=checkbox]", 3))
        self.shot("remote-dialog")
        self.click_text(".remote-dialog .remote-btn-primary", "Connect", 5)
        self.say("connect", host or typed_host, path, "new window" if new_window else "same window")

    def remote_label(self):
        return self.s.js("const c=document.getElementById('status-remote'); return c && !c.classList.contains('hidden') ? c.textContent.trim() : ''") or ""

    def askpass_open(self):
        return self.visible(".askpass-dialog")

    def unlock(self, passphrase=None):
        wait_for(self.askpass_open, 20, what="the Unlock SSH key dialog")
        inp = self.s.find(".askpass-dialog input", 5)
        self.s.type(inp, passphrase if passphrase is not None else self.ctx.passphrase())
        self.click_text(".askpass-dialog .remote-btn-primary", "Unlock", 5)

    def disconnect(self):
        self.click_css("#status-remote")
        self.click_text(".sd-ctxmenu-item", "Disconnect", 5)


def _ppid(pid):
    try:
        return int(pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()[1])
    except (OSError, IndexError, ValueError):
        return -1


def wait_gone(pid, secs):
    return wait_for(lambda: not harness.alive(pid), secs)
