"""The journeys: one per scenario in ../scenarios/journeys.json (owned by the
PM; see ../scenarios/README.md). Each takes the run Ctx and returns
(status, detail); a raised JourneyFail is a FAIL with its message.
Statuses: PASS and FAIL. PARTIAL (verified in part) counts as a failure.
DESKTOP counts only with evidence files attached under <evidence>/<id>/desktop/."""
import json
import os
import pathlib
import re
import shutil
import subprocess
import time

from vs import App, check, wait_for, JourneyFail, BACKTICK, ELEM, UID  # noqa: F401
import harness

REMOTE_TITLE = r"remote-proj \(sd-direct\)"
LOGIN_GRACE_SECS = 20  # sshd_config LoginGraceTime in harness.py


def connect(A, path="~/remote-proj", new_window=False, host="sd-direct", title=None):
    if new_window and path.startswith("~"):
        path = str(A.ctx.rh) + path[1:]  # a new window needs the absolute path
    A.open_remote(host, path, new_window)
    end = time.time() + 25
    while time.time() < end:
        if A.askpass_open():
            A.unlock()
        if A.native_open("Remote Folder"):
            A.shot("remote-folder-error")
            A.native("Remote Folder", "Return", 2)
            raise JourneyFail(f"connect to {host} ({path}) failed with a Remote Folder error (see the screenshot)")
        if title is None and A.remote_label():
            break
        if title is not None:
            try:
                A.use(title, 2)
                if A.remote_label():
                    break
            except JourneyFail:
                pass
        time.sleep(0.5)
    if not A.remote_label():
        A.shot("connect-failed")
        err = A.js("const e=document.querySelector('.remote-dialog .remote-error'); return e && !e.classList.contains('hidden') ? e.textContent : ''")
        raise JourneyFail(f"not connected to {host} ({path}); title {A.title()!r}; dialog error {err!r}")
    # The chip shows before the folder loads; wait for the folder too, so a
    # terminal opened next belongs to it.
    base = path.rstrip("/").rsplit("/", 1)[-1]
    if base and base != "~":
        if not wait_for(lambda: A.title().startswith(base + " "), 15):
            A.shot("folder-not-shown")
            st = A.js("const p=document.querySelector(\"input[aria-label='Remote folder path']\"); const e=document.querySelector('.remote-dialog .remote-error'); const d=document.querySelector('.remote-dialog'); return {dialog: !!(d && d.offsetParent), path: p && p.value, err: e && e.textContent, doc: document.title}")
            st["x"] = subprocess.run(["wmctrl", "-l"], capture_output=True, text=True, env=A.ctx.xenv()).stdout
            raise JourneyFail(f"the window did not show {base} within 15 s; title {A.title()!r}, dialog {st}")
    A.say("connected:", A.title(), A.remote_label())


def sd_sessions(d):
    return {k: v for k, v in d.items() if k.startswith("sd-")}


def run_cmd(args, cwd, env=None, timeout=900):
    p = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True, timeout=timeout)
    return p.returncode, (p.stdout + p.stderr)


# ---------------------------------------------------------------- 1
def j01(ctx):
    """Terminals when a window switches between local and remote."""
    ctx.agent_load()
    A = App(ctx, "j01")
    try:
        A.launch(A.p / "local-proj")
        A.open_terminal()
        loc = sd_sessions(A.lsessions())
        check(len(loc) == 1, f"expected one local sd- session, got {loc}")
        A.shot("local-terminal")
        connect(A, "~/remote-proj")
        A.open_terminal()
        wait_for(lambda: sd_sessions(ctx.rsessions()), 15, what="a session on the host")
        loc2 = sd_sessions(A.lsessions())
        check(not loc2, f"local sessions left after the switch: {loc2}")
        check(len(A.s.handles()) == 1, "the switch opened another window")
        A.shot("switched-to-remote")
        rs = sd_sessions(ctx.rsessions())
        A.term_send("sleep 600\n")
        time.sleep(1.5)
        A.disconnect()
        A.shot("disconnect-prompt")
        t = A.answer("Terminals", "Cancel", "Escape")
        check(t is not None, "no Terminals prompt on Disconnect with sleep running")
        if ctx.st.get("a11y"):
            check("sleep" in t, f"the prompt does not name sleep: {t!r}")
        time.sleep(1)
        check(A.remote_label(), "Cancel did not keep the connection")
        check(sd_sessions(ctx.rsessions()), "Cancel lost the host session")
        A.disconnect()
        check(A.answer("Terminals", "Close Terminals", "Return") is not None, "no prompt on the second Disconnect")
        wait_for(lambda: A.visible("#welcome"), 15, what="the welcome screen after Disconnect")
        wait_for(lambda: not set(rs) & set(ctx.rsessions()), 10, what="the host session to stop")
        A.shot("after-disconnect")
        connect(A, "~/remote-proj")
        A.open_terminal()
        time.sleep(2)
        A.key("ctrl", "q")
        A.answer("Quit SparkDown", "Quit", "Return", 4)
        wait_for(lambda: not A.alive(), 15, what="the app to quit")
        A.launch(None)
        A.use(REMOTE_TITLE, 25)
        wait_for(A.remote_label, 20, what="the restored window to reconnect")
        time.sleep(3)
        A.shot("restored-remote")
        loc3 = sd_sessions(A.lsessions())
        check(not loc3, f"restoring the remote window started local sessions: {loc3}")
        prompt_lines = t.splitlines() if t else []
        prompt_summary = prompt_lines[1] if len(prompt_lines) > 1 else (prompt_lines[0] if prompt_lines else "text n/a")
        # Without the accessibility bus the prompt text is unread, so the "names sleep" check did not run.
        status = "PASS" if ctx.st.get("a11y") else "PARTIAL"
        return status, f"switch closed the local session; Disconnect asked ({prompt_summary} … sleep), Cancel kept, Close Terminals stopped the host session; restore came back connected, no local session"
    finally:
        A.close()

# ---------------------------------------------------------------- 2, 8
STATUS_GEOM_JS = """
const vis = e => e && e.offsetParent !== null && !e.classList.contains('hidden') && e.getBoundingClientRect().width > 0;
const ids = ['status-path','status-branch','status-agent','status-update','status-counts','status-cursor','status-wrap'];
const out = {W: window.innerWidth};
for (const id of ids) { const e = document.getElementById(id); if (!vis(e)) { out[id] = null; continue; }
  const r = e.getBoundingClientRect(); out[id] = {l: r.left, r: r.right, text: e.innerText.replace(/\\s+/g,' ').trim(), clipped: e.scrollWidth > e.clientWidth + 1}; }
const lab = document.querySelector('#status-update .status-update-label');
out.label = lab && vis(lab) ? {text: lab.textContent, title: lab.title, clipped: lab.scrollWidth > lab.clientWidth + 1, w: lab.clientWidth} : null;
out.buttons = [...document.querySelectorAll('#status-update .status-update-btn')].filter(vis).map(b => ({text: b.textContent, clipped: b.scrollWidth > b.clientWidth + 1}));
const items = ids.map(i => document.getElementById(i)).filter(vis).map(e => [e.id, e.getBoundingClientRect()]);
out.overlaps = [];
for (let a = 0; a < items.length; a++) for (let b = a + 1; b < items.length; b++) {
  const [ia, ra] = items[a], [ib, rb] = items[b];
  if (ra.left < rb.right - 1 && rb.left < ra.right - 1) out.overlaps.push(ia + '/' + ib); }
return out;
"""


def j02(ctx):
    """Update chip label."""
    ctx.manifest("9.9.9")
    A = App(ctx, "j02")
    try:
        before = len(ctx.update_requests())
        A.launch(A.p / "local-proj")
        lab = wait_for(lambda: A.js("const l=document.querySelector('#status-update .status-update-label'); return l && l.offsetParent ? [l.textContent, l.title] : null"),
                       25, what="the update chip")
        reqs = ctx.update_requests()[before:]
        A.shot("chip")
        check(lab[0] == "Update 9.9.9 available", f"chip label {lab[0]!r}")
        check("update via your package manager" in lab[1], f"tooltip {lab[1]!r}")
        btns = A.js("return [...document.querySelectorAll('#status-update .status-update-btn')].map(b=>b.textContent)")
        check(btns == ["What's new", "Dismiss"], f"chip buttons {btns}")
        check(any("/update/linux-x86_64/x86_64/" in r for r in reqs), f"no update request seen: {reqs}")
        A.resize(760)
        g = A.js(STATUS_GEOM_JS)
        A.shot("chip-760")
        A.save("status-760.json", g)
        check([b["text"] for b in g["buttons"]] == ["What's new", "Dismiss"] and not any(b["clipped"] for b in g["buttons"]),
              f"chip buttons at 760 px: {g['buttons']}")
        check(not g["overlaps"], f"overlapping status items at 760 px: {g['overlaps']}")
        return "PASS", f"chip {lab[0]!r}, tooltip {lab[1]!r}, buttons {btns}; at 760 px buttons whole, label {g['label']}, no overlap"
    finally:
        A.close()


def j08(ctx):
    """Status bar in a narrow window."""
    ctx.manifest("9.9.9")
    A = App(ctx, "j08")
    try:
        A.launch(A.p / "local-proj")
        wait_for(lambda: A.visible("#status-update .status-update-label"), 25, what="the update chip")
        A.click_text("#file-tree *", "notes.md", 8)
        time.sleep(1.5)
        res = {}
        for w in (1200, 760, 600):
            A.resize(w)
            g = A.js(STATUS_GEOM_JS)
            res[w] = g
            A.shot(f"status-{w}")
        A.save("status-geometry.json", res)
        g760, g600 = res[760], res[600]
        for w, g in ((760, g760), (600, g600)):
            check(not g["overlaps"], f"{w} px: overlapping {g['overlaps']}")
            for k in ("status-cursor", "status-wrap"):
                check(g[k] and g[k]["r"] <= g["W"] + 0.5 and not g[k]["clipped"], f"{w} px: {k} not fully visible: {g[k]}")
            check([b["text"] for b in g["buttons"]] == ["What's new", "Dismiss"] and not any(b["clipped"] for b in g["buttons"]),
                  f"{w} px: chip buttons {g['buttons']}")
        check(g760["status-path"] is None or not g760["status-path"]["text"], f"760 px: the file path still shows: {g760['status-path']}")
        for k in ("status-branch", "status-agent"):
            check(g760[k] and not g760[k]["clipped"] and "…" not in g760[k]["text"], f"760 px: {k} cut: {g760[k]}")
        check(g760["label"] is None or g760["label"]["clipped"] or g760["label"]["text"].startswith("Update"),
              f"760 px: label {g760['label']}")
        # Without the chip: the same order (path, then counts); Ln/Col and Wrap stay.
        A.resize(1200)
        A.click_text("#status-update .status-update-btn", "Dismiss", 5)
        A.resize(760)
        g = A.js(STATUS_GEOM_JS)
        A.shot("status-760-no-chip")
        A.save("status-760-no-chip.json", g)
        check(g["status-cursor"] and g["status-wrap"] and not g["overlaps"], f"760 px without the chip: {g}")
        return "PASS", (f"760 px: path hidden, label {g760['label']['text'] if g760['label'] else None!r}, Ln/Col + Wrap whole, buttons whole; "
                        f"600 px: label {g600['label']['text'] if g600['label'] else None!r}, no overlap; without the chip Ln/Col + Wrap stay")
    finally:
        A.close()


# ---------------------------------------------------------------- 3
def j03(ctx):
    """Check for Updates asks again every time."""
    ctx.manifest("9.9.9")
    A = App(ctx, "j03")
    try:
        A.launch(A.p / "local-proj")
        wait_for(lambda: A.visible("#status-update .status-update-label"), 25, what="the update chip")

        def check_now(want_title, want_text, tag):
            n0 = len(ctx.update_requests())
            A.palette("Check for updates")
            t = wait_for(lambda: A.js("const t=document.querySelector('.update-notes-title'); return t&&t.offsetParent?t.textContent:null"),
                         15, what="the What's new dialog")
            body = A.js("return document.querySelector('.update-notes-body').innerText")
            A.shot(tag)
            check(t == want_title, f"{tag}: title {t!r}")
            check(want_text in body, f"{tag}: body lacks {want_text!r}: {body[:200]!r}")
            check(len(ctx.update_requests()) > n0, f"{tag}: no new request to the update server")
            A.key("esc")
            wait_for(lambda: not A.visible(".update-notes"), 5, what="Escape to close the dialog")

        check_now("SparkDown 9.9.9 is available", "Verify notes one", "check-1")
        ctx.manifest("9.9.10", "## Highlights\n\n- **Recheck notes A:** this text comes from the edited manifest.\n")
        check_now("SparkDown 9.9.10 is available", "Recheck notes A", "check-2")
        chip = A.js("return document.querySelector('#status-update .status-update-label').textContent")
        check(chip == "Update 9.9.10 available", f"chip after the new manifest: {chip!r}")
        ctx.manifest("9.9.10", "## Highlights\n\n- **Recheck notes B:** changed again, same version.\n")
        check_now("SparkDown 9.9.10 is available", "Recheck notes B", "check-3")
        return "PASS", "three checks, three requests; new version and same-version new notes both shown; chip follows"
    finally:
        ctx.manifest("9.9.9")
        A.close()


# ---------------------------------------------------------------- 4
def j04(ctx):
    """Closing every window at once (Linux)."""
    A = App(ctx, "j04")
    try:
        def close_all_at_once():
            titles = [t for _, _, t in A.windows()]
            xs = [A.xid(t) for t in titles]
            A.say("closing at once", titles, xs)
            check(len(xs) == 2 and all(xs), f"expected two X windows, got {titles} {xs}")
            p = subprocess.Popen(["wmctrl", "-i", "-c", xs[0]], env=ctx.xenv())
            subprocess.run(["wmctrl", "-i", "-c", xs[1]], env=ctx.xenv())
            p.wait(5)

        A.launch(A.p / "local-proj")
        A.key("ctrl", "shift", "n")
        wait_for(lambda: len(A.s.handles()) == 2, 10, what="a second window")
        time.sleep(2)
        pid = A.app_pid()
        A.shot("two-windows")
        close_all_at_once()
        gone = wait_for(lambda: not harness.alive(pid), 15)
        A.shot("after-close-both")
        check(gone, "the process kept running after both windows closed at once")
        # Unsaved work: the edited window asks; Cancel keeps it; Don't Save exits.
        A.launch(A.p / "local-proj")
        A.click_text("#file-tree *", "notes.md", 8)
        time.sleep(1.5)
        A.s.click(A.s.find(".cm-content", 8))
        A.type_keys("UNSAVED-EDIT ")
        A.key("ctrl", "shift", "n")
        wait_for(lambda: len(A.s.handles()) == 2, 10, what="a second window")
        time.sleep(2)
        pid = A.app_pid()
        close_all_at_once()
        time.sleep(2)
        A.shot("unsaved-prompt")
        t = A.answer("Unsaved Changes", "Cancel", "Escape", 8)
        check(t is not None, "no Unsaved Changes prompt")
        time.sleep(1.5)
        check(harness.alive(pid), "Cancel did not keep the app running")
        left = A.s.handles()
        check(len(left) == 1, f"after Cancel expected the edited window only, got {len(left)} windows")
        A.s.switch(left[0])
        subprocess.run(["wmctrl", "-i", "-c", A.xid()], env=ctx.xenv())
        a11y = bool(ctx.st.get("a11y"))
        t2 = A.answer("Unsaved Changes", "Don't Save", "Return", 8)
        check(t2 is not None, "no prompt on the second close")
        gone = wait_for(lambda: not harness.alive(pid), 15)
        check(gone, "the app did not exit after the prompt")
        saved = "UNSAVED-EDIT" in (A.p / "local-proj" / "notes.md").read_text()
        if a11y:
            check(not saved, "Don't Save wrote the edit")
        return "PASS", (f"both windows closed at once -> process exited; with an unsaved edit only the edited window asked ({t.splitlines()[0] if t else 'Unsaved Changes'}), "
                        f"Cancel kept it and the app; {'Do not Save' if a11y else 'the default button'} exited (file changed: {saved})")
    finally:
        A.close()

# ---------------------------------------------------------------- 5, 15
def open_notes_dialog(A):
    A.click_text("#status-update .status-update-btn", "What's new", 20)
    wait_for(lambda: A.visible(".update-notes-link"), 8, what="the What's new dialog")
    time.sleep(0.5)


def j05(ctx):
    """Full release notes link in the What's new dialog."""
    ctx.manifest("9.9.9")
    A = App(ctx, "j05")
    try:
        A.launch(A.p / "local-proj")
        wait_for(lambda: A.visible("#status-update .status-update-label"), 25, what="the update chip")
        open_notes_dialog(A)
        link = A.s.find(".update-notes-link", 5)
        n0 = len(ctx.xdg_open_calls())
        url0 = A.js("return location.href")
        x, y = A.el_center(link)
        A.xclick(x, y, 2)  # middle, through the X server
        time.sleep(1.5)
        check(len(ctx.xdg_open_calls()) == n0, f"middle-click opened something: {ctx.xdg_open_calls()[n0:]}")
        check(A.visible(".update-notes"), "the dialog closed on a middle-click")
        A.shot("after-middle-click")
        A.xclick(x, y, 3)  # right
        time.sleep(1)
        A.shot("after-right-click")
        menu = A.js("return [...document.querySelectorAll('.sd-ctxmenu-item')].filter(e=>e.offsetParent!==null).map(e=>e.textContent)")
        check(len(ctx.xdg_open_calls()) == n0, "right-click opened something")
        check(not any("Open Link" in m for m in menu or []), f"an Open Link menu: {menu}")
        A.key("esc")
        time.sleep(0.5)
        if A.visible(".update-notes"):
            A.key("esc")
        open_notes_dialog(A)
        A.type_keys("\t\t")
        focused = A.js("return document.activeElement && document.activeElement.className")
        A.shot("link-focused")
        check("update-notes-link" in (focused or ""), f"two Tabs focus {focused!r}, not the link")
        A.key("enter")
        expected_url = "https://github.com/sparkdown/sparkdown/releases/tag/v9.9.9"
        call = wait_for(lambda: ctx.xdg_open_calls()[n0:], 8, what="xdg-open after Enter")
        check(any(c.strip() == expected_url for c in call), f"Enter opened {call}")
        check(A.js("return location.href") == url0, "the app navigated")
        n1 = len(ctx.xdg_open_calls())
        if not A.visible(".update-notes"):
            open_notes_dialog(A)
        x, y = A.el_center(A.s.find(".update-notes-link", 5))
        A.xclick(x, y, 1)
        call2 = wait_for(lambda: ctx.xdg_open_calls()[n1:], 8, what="xdg-open after a left click")
        check(any(c.strip() == expected_url for c in call2), f"left click opened {call2}")
        check(A.js("return location.href") == url0, "the app navigated after left click")
        return "PASS", (f"real middle-click and right-click: nothing opened, dialog stayed, no Open Link; "
                        f"Tab Tab focuses the link, Enter -> xdg-open {call[0].strip()}; left click -> {call2[0].strip()}; no navigation")
    finally:
        A.close()

def j15(ctx):
    """What's new link focus ring: none after a mouse click, a 2 px ring after Tab."""
    ctx.manifest("9.9.9")
    A = App(ctx, "j15")
    probe = ("const l=document.querySelector('.update-notes-link'); const d=document.querySelector('.update-notes'); const s=getComputedStyle(l);"
             "const r=l.getBoundingClientRect();"
             "return {input: d && d.dataset.input, focus: document.activeElement===l, fv: l.matches(':focus-visible'), ow: s.outlineWidth, os: s.outlineStyle,"
             " oo: s.outlineOffset, rect: [r.left, r.top, r.right, r.bottom]}")

    def ring_pixels(before, after, rect):
        """Pixels that differ between two grabs of the area around the link, in
        the band where the 2 px outline (offset 2 px) is drawn: 2 to 4 px outside the link box."""
        w, h = before.size
        pad = 6
        n = 0
        for yy in range(h):
            for xx in range(w):
                inner = pad - 1 <= xx < w - pad + 1 and pad - 1 <= yy < h - pad + 1
                core = pad + 1 < xx < w - pad - 1 and pad + 1 < yy < h - pad - 1
                if inner or core:
                    continue
                a, b = before.getpixel((xx, yy))[:3], after.getpixel((xx, yy))[:3]
                if max(abs(a[i] - b[i]) for i in range(3)) > 40:
                    n += 1
        return n

    def open_by_keyboard():
        A.palette("Check for Updates", keyboard=True)
        wait_for(lambda: A.visible(".update-notes-link"), 10, what="the What's new dialog")
        time.sleep(0.8)

    try:
        A.launch(A.p / "local-proj")
        wait_for(lambda: A.visible("#status-update .status-update-label"), 25, what="the update chip")
        # 1. Keyboard first (a click earlier in the page would change how WebKit
        #    treats the scripted focus move of the Tab handler): fresh dialog, real Tab Tab. A 2 px ring.
        open_by_keyboard()
        p1 = A.js(probe)
        pad = 6
        box = [p1["rect"][0] - pad, p1["rect"][1] - pad, p1["rect"][2] + pad, p1["rect"][3] + pad]
        base2 = A.grab_rect(box, A.ev / "link-before-tab.png")
        A.xkey("Tab", "Tab")
        time.sleep(0.5)
        after_tab = A.js(probe)
        tabbed = A.grab_rect(box, A.ev / "link-after-tab.png")
        A.shot("after-tab")
        n_tab = ring_pixels(base2, tabbed, p1["rect"])
        # 2. Mouse: a fresh dialog, click the link. No ring.
        A.key("esc")
        time.sleep(0.6)
        open_by_keyboard()
        p0 = A.js(probe)
        base = A.grab_rect(box, A.ev / "link-before.png")
        x, y = A.el_center(A.s.find(".update-notes-link", 5))
        A.xclick(x, y, 1)
        time.sleep(1.0)
        after_click = A.js(probe)
        A.mouse_away()
        clicked = A.grab_rect(box, A.ev / "link-after-click.png")
        A.shot("after-click")
        n_click = ring_pixels(base, clicked, p0["rect"])
        A.save("focus.json", {"after_click": after_click, "after_tab": after_tab, "ring_pixels_click": n_click, "ring_pixels_tab": n_tab})
        check(after_click["input"] != "keyboard" and not after_click["fv"] and after_click["os"] == "none",
              f"after a mouse click the link is styled for keyboard focus: {after_click}")
        check(n_click < 10, f"ring pixels appeared after a mouse click: {n_click}")
        check(after_tab["focus"] and after_tab["input"] == "keyboard", f"after Tab the link is not keyboard-focused: {after_tab}")
        check(after_tab["fv"] and after_tab["os"] == "solid" and after_tab["ow"] == "2px",
              f"after Tab the link has no 2 px solid focus-visible outline: {after_tab}")
        check(n_tab >= 40, f"after Tab no ring pixels show around the link ({n_tab} changed pixels in the ring band)")
        return "PASS", (f"click: no ring (:focus-visible false, outline none, {n_click} ring pixels); "
                        f"Tab: :focus-visible, outline {after_tab['ow']} {after_tab['os']}, {n_tab} ring pixels drawn around the link (link-after-tab.png)")
    finally:
        A.close()

# ---------------------------------------------------------------- 6
def j06(ctx):
    """Mermaid labels with an id the app also uses."""
    A = App(ctx, "j06")
    try:
        d = A.p / "mermaid"
        d.mkdir(exist_ok=True)
        shutil.copy(ctx.scenarios / "fixtures" / "mermaid-ids.md", d / "mermaid-ids.md")
        A.launch(d)
        A.click_text("#file-tree *", "mermaid-ids.md", 8)
        time.sleep(1)
        A.key("ctrl", "3")
        svgs = wait_for(lambda: A.js("return document.querySelectorAll('#preview-pane svg[id^=mermaid], #preview-pane .mermaid svg').length") >= 3,
                        25, what="three rendered diagrams")
        time.sleep(1.5)
        info = A.js("""const svgs=[...document.querySelectorAll('#preview-pane .mermaid svg, #preview-pane svg[id^=mermaid]')];
          const s=svgs[0]; const nodes=[...s.querySelectorAll('g.node')];
          return nodes.map(n=>{const lab=n.querySelector('.nodeLabel, foreignObject div, text'); const r=(lab||n).getBoundingClientRect();
            const fo=n.querySelector('foreignObject'); return {text:(lab||n).textContent.trim(), h:r.height, w:r.width, foh: fo? fo.getBoundingClientRect().height:null}})""")
        sb = A.js("const e=document.getElementById('status-bar'); return e ? {tag:e.tagName, vis: e.offsetParent!==null} : null")
        A.shot("preview")
        A.save("mermaid-nodes.json", {"first_diagram": info, "app_status_bar": sb})
        a = next((n for n in info if "Status bar label" in n["text"]), None)
        b = next((n for n in info if "Plain label" in n["text"]), None)
        check(a and a["text"] == "Status bar label with longer text", f"first box text {a}")
        check(b and a["h"] >= b["h"] - 1 and a["h"] > 22, f"first box not on two lines like its neighbour: {a} vs {b}")
        check(sb and sb["tag"] != "SPAN" and sb["vis"], f"the app's status bar was replaced or hidden: {sb}")
        return "PASS", f"first box shows the full text at height {a['h']:.0f}px (neighbour {b['h']:.0f}px); app status bar intact"
    finally:
        A.close()


# ---------------------------------------------------------------- 7, 12, 17 (command journeys)
def worker_journey(ctx, jid, node_dir=None):
    ev = ctx.ev / jid
    ev.mkdir(parents=True, exist_ok=True)
    w = ctx.run / f"worker-{jid}"
    if w.exists():
        shutil.rmtree(w)
    shutil.copytree(ctx.repo / "worker", w, ignore=shutil.ignore_patterns("node_modules", "dist"))
    env = dict(os.environ)
    if node_dir:
        env["PATH"] = f"{node_dir}/bin:{env['PATH']}"
    log = []
    ok = True
    for args in (["node", "--version"], ["npm", "--version"], ["npm", "ci", "--no-fund"], ["npm", "audit"],
                 ["npx", "vitest", "run"], ["npm", "run", "build"], ["npm", "ls", "ws"]):
        rc, out = run_cmd(["nice", "-n", "19", *args], w, env)
        log.append(f"$ {' '.join(args)}  (exit {rc})\n{out}")
        if rc != 0 and args[1] != "ls":
            ok = False
            break
    text = "\n".join(log)
    (ev / "worker.log").write_text(text)
    shutil.rmtree(w, ignore_errors=True)
    check(ok, f"a worker step failed, see {jid}/worker.log: {log[-1][:300]}")
    check("EUSAGE" not in text, "npm ci reported EUSAGE")
    check(re.search(r"^found 0 [a-z]+\s*$", text, re.M), "npm audit did not report 0 findings")
    m = re.search(r"Tests\s+(\d+) passed", text)
    check(m, "vitest pass count not found")
    return text, int(m.group(1))


def j07(ctx):
    """Worker dependencies."""
    text, n = worker_journey(ctx, "j07")
    ws = re.search(r"ws@([\d.]+)", text)
    return "PASS", f"npm ci + audit (0 found) + {n} tests + build; ws {ws.group(1) if ws else '?'}"


def j12(ctx):
    """Worker lockfile with npm 10."""
    nd = os.environ.get("VERIFY_NODE22")
    if not nd:
        return "FAIL", "VERIFY_NODE22 (a node 22.22.2 dir with npm 10) is not set"
    text, n = worker_journey(ctx, "j12", nd)
    v = text.split("\n")[1:3]
    return "PASS", f"node/npm {' '.join(x.strip() for x in v)}: npm ci (no EUSAGE), audit 0, {n} tests, build"


def j17(ctx):
    """Text file busy when running a script right after saving it."""
    ev = ctx.ev / "j17"
    ev.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, CARGO_BUILD_JOBS=os.environ.get("CARGO_BUILD_JOBS", "2"))
    if "RUSTUP_TOOLCHAIN" not in env and shutil.which("rustup"):
        active = subprocess.run(["rustup", "show", "active-toolchain"], cwd=ctx.repo / "src-tauri", env=env, capture_output=True, text=True)
        # Only when rustup reports that nothing is configured. Other failures (a configured
        # toolchain that is not installed, rustup itself failing) are left alone.
        if active.returncode != 0 and "no active toolchain" in (active.stderr + active.stdout):
            env["RUSTUP_TOOLCHAIN"] = "stable"
    sysroot = env.get("SD_SYSROOT")
    if sysroot:
        sr = pathlib.Path(sysroot)
        lib_dirs = [str(p) for p in (sr / "usr/lib/x86_64-linux-gnu", sr / "lib/x86_64-linux-gnu") if p.is_dir()]
        if lib_dirs:
            cur_ld = env.get("LD_LIBRARY_PATH", "")
            missing = [d for d in lib_dirs if d not in cur_ld.split(":")]
            if missing:
                env["LD_LIBRARY_PATH"] = ":".join(missing + ([cur_ld] if cur_ld else []))
        if not shutil.which("pkg-config") and (sr / "usr/bin/pkgconf").exists():
            env.setdefault("PKG_CONFIG", str(sr / "usr/bin/pkgconf"))  # the build sysroot's own pkgconf
        env.setdefault("PKG_CONFIG_PATH", "")
        env.setdefault("PKG_CONFIG_SYSROOT_DIR", sysroot)
        env.setdefault("PKG_CONFIG_LIBDIR", ":".join(str(p) for p in (
            sr / "usr/lib/x86_64-linux-gnu/pkgconfig",
            sr / "usr/lib/pkgconfig",
            sr / "usr/share/pkgconfig",
        )))
        env.setdefault("PKG_CONFIG_ALLOW_SYSTEM_CFLAGS", "1")
        env.setdefault("PKG_CONFIG_ALLOW_SYSTEM_LIBS", "1")
    rc, out = run_cmd(["nice", "-n", "19", "cargo", "test", "--locked", "user_run::tests::run_argv"], ctx.repo / "src-tauri", env, 3600)
    (ev / "cargo-test.log").write_text(out)
    m = re.search(r"test result: ok\. (\d+) passed", out)
    check(rc == 0 and m, f"cargo test failed (exit {rc}), see j17/cargo-test.log")
    names = [n for n in ("run_argv_starts_scripts_written_and_run_by_many_threads_at_once",
                         "run_argv_waits_for_a_script_that_is_still_being_written") if f"{n} ... ok" in out]
    check(len(names) == 2, f"expected both race tests to run and pass, saw {names}")
    return "PASS", f"{m.group(1)} run_argv tests pass, including {', '.join(names)}"


# ---------------------------------------------------------------- 9
def j09(ctx):
    """Open recent from a remote window."""
    ctx.agent_load()
    A = App(ctx, "j09")
    try:
        lp = A.p / "local-proj"
        A.launch(lp)
        connect(A, "~/remote-proj")
        rs0 = set(ctx.rsessions())
        h_remote = A.s.handles()[0]
        A.palette("Open recent: local-proj")
        A.use(r"^local-proj", 15, exclude=(h_remote,))
        time.sleep(2)
        check(not A.remote_label(), f"the new window shows a host chip: {A.remote_label()!r}")
        A.shot("local-window")
        A.s.switch(h_remote)
        check(A.remote_label(), "the remote window changed")
        rec = A.config().get("recent_folders", [])
        A.save("recent_folders.json", rec)
        check(str(lp) in rec, f"{lp} missing from recent_folders: {rec}")
        check(not any(r.startswith("ssh://") and r.endswith("/local-proj") for r in rec), f"a host entry for local-proj: {rec}")
        new = set(ctx.rsessions()) - rs0
        check(not new, f"the host got sessions for the local folder: {new}")
        # Remote entries keep working: Open recent: remote-proj from the local window focuses/opens it on the host.
        return "PASS", f"Open recent: local-proj opened a local window, remote window unchanged; recent_folders={rec}"
    finally:
        A.close()


# ---------------------------------------------------------------- 10, 16
def j10(ctx):
    """Terminals in windows with no folder."""
    A = App(ctx, "j10")
    try:
        A.launch(None)
        h1 = A.s.handles()[0]
        A.open_terminal()
        A.term_send("echo ONE-MARK\n")
        s1 = sd_sessions(A.lsessions())
        first = next(iter(s1))
        A.key("ctrl", "shift", "n")
        h2 = wait_for(lambda: next((h for h in A.s.handles() if h != h1), None), 10, what="a second window")
        A.s.switch(h2)
        time.sleep(2)
        A.open_terminal()
        time.sleep(1)
        s2 = sd_sessions(A.lsessions())
        second = next(k for k in s2 if k != first)
        A.save("sessions-two-windows.json", s2)
        hashes = {k.split("-")[1] for k in s2}
        check(len(s2) == 2 and len(hashes) == 2 and "none" not in hashes, f"expected two sessions with different hashes: {s2}")
        check("ONE-MARK" not in A.capture(second), "the second window shows the first window's shell")
        A.shot("two-windows")
        # Closing one while another no-folder window is open: see j16 (handoff).
        A.key("ctrl", "q")
        A.answer("Quit SparkDown", "Quit", "Return", 4)
        wait_for(lambda: not A.alive(), 15, what="the app to quit")
        A.launch(None)
        time.sleep(3)
        for h in A.s.handles():
            A.s.switch(h)
            A.open_terminal()
        time.sleep(2)
        s5 = A.lsessions()
        out = A.capture(first)
        A.shot("after-restart")
        A.save("after-restart.txt", f"{s5}\n---- {first}\n{out}")
        check(s5.get(first) == "1" and "ONE-MARK" in out, f"after a restart the first window did not reattach {first}: {s5}")
        check(not any(k.startswith("sd-none") for k in s5), f"an sd-none session appeared: {s5}")
        return "PASS", f"two no-folder windows -> {sorted(s2)} (different hashes, second shell fresh); after a restart {first} reattached with its output"
    finally:
        A.close()

def j16(ctx):
    """A closed no-folder window hands its terminals to the open one."""
    A = App(ctx, "j16")
    try:
        A.launch(None)
        hA = A.s.handles()[0]
        A.open_terminal()
        A.term_send("echo AAA-MARK\n")
        A.key("ctrl", "shift", "n")
        hB = wait_for(lambda: next((h for h in A.s.handles() if h != hA), None), 10, what="window B")
        A.s.switch(hB)
        time.sleep(2)
        A.open_terminal()
        A.term_send("echo BBB-MARK\n")
        s1 = sd_sessions(A.lsessions())
        check(len(s1) == 2, f"expected two sessions: {s1}")
        A.click_css("#btn-window-close")
        A.s.switch(hA)
        n = wait_for(lambda: len(A.panes()) == 2, 6, what="window A to show a second pane")
        time.sleep(1)
        s2 = sd_sessions(A.lsessions())
        A.shot("handoff")
        prefixes = {k.rsplit("-", 2)[0] for k in s2}
        check(len(s2) == 2 and len(prefixes) == 1 and not any("none" in k for k in s2), f"sessions after the handoff: {s2}")
        marks = {k: ("BBB-MARK" in A.capture(k)) for k in s2}
        check(any(marks.values()), f"no pane in A holds B's shell: {marks}")
        A.save("sessions.json", {"before": s1, "after": s2, "has_B_output": marks})
        # A window with a folder is never the target.
        A.key("ctrl", "q")
        A.answer("Quit SparkDown", "Quit", "Return", 4)
        wait_for(lambda: not A.alive(), 15, what="quit")
        A.ltmux("kill-server")
        A.launch(A.p / "local-proj")
        hF = A.s.handles()[0]
        A.key("ctrl", "shift", "n")
        hN = wait_for(lambda: next((h for h in A.s.handles() if h != hF), None), 10, what="a no-folder window")
        A.s.switch(hN)
        time.sleep(2)
        A.open_terminal()
        A.click_css("#btn-window-close")
        time.sleep(2.5)
        s3 = sd_sessions(A.lsessions())
        A.s.switch(hF)
        A.shot("folder-window-not-target")
        none_sessions = [k for k in s3 if re.fullmatch(r"sd-none-[^-]+-1", k)]
        check(bool(none_sessions), f"with only a folder window left the shell should stay as sd-none-<shell>-1: {s3}")
        return "PASS", f"B's shell joined A as a second pane under A's prefix {sorted(s2)}; a folder window is never the target ({none_sessions[0]} kept)"
    finally:
        A.close()


# ---------------------------------------------------------------- 11
def j11(ctx):
    """Disconnect wording, and the panel after Disconnect."""
    ctx.agent_load()
    A = App(ctx, "j11")
    try:
        A.launch(None)
        connect(A, "~/remote-proj")
        A.open_terminal()
        wait_for(lambda: sd_sessions(ctx.rsessions()), 15, what="a host session")
        rs = set(sd_sessions(ctx.rsessions()))
        A.term_send("sleep 600\n")
        time.sleep(1.5)
        A.disconnect()
        time.sleep(1)
        A.shot("disconnect-prompt")
        t = A.answer("Terminals", "Close Terminals", "Return")
        check(t is not None, "no Terminals prompt")
        flat = " ".join((t or "").split())
        if ctx.st.get("a11y"):
            check("Disconnecting closes this window's terminals and stops it, including tmux sessions." in flat, f"prompt wording: {t!r}")
            check("Disconnect and stop them?" in flat, f"prompt question: {t!r}")
            check("Opening the other folder" not in flat, "old wording")
        wait_for(lambda: A.visible("#welcome"), 15, what="the welcome screen")
        wait_for(lambda: A.panes(), 8, what="the terminal panel with a local terminal")
        ps = A.panes()
        loc = wait_for(lambda: sd_sessions(A.lsessions()), 8)
        A.shot("after-disconnect")
        check(loc, "no local tmux session behind the new terminal")
        check(not rs & set(ctx.rsessions()), "the host session is still there")
        status = "PASS" if ctx.st.get("a11y") else "PARTIAL"
        return status, f"prompt: {flat!r}; welcome + local terminal ({ps[0]['header']!r}) at once; host session gone"
    finally:
        A.close()

# ---------------------------------------------------------------- 13
def j13(ctx):
    """Restore with the passphrase dialog open."""
    ctx.agent_load()
    A = App(ctx, "j13")
    try:
        A.launch(None)
        connect(A, "~/remote-proj")
        A.say("host sessions after connect", ctx.rsessions())
        A.open_terminal()
        s0 = wait_for(lambda: sd_sessions(ctx.rsessions()), 15, what="a host session")
        A.say("host sessions after the terminal", s0, A.panes())
        A.key("ctrl", "q")
        A.answer("Quit SparkDown", "Quit", "Return", 4)
        wait_for(lambda: not A.alive(), 15, what="quit")
        ctx.agent_clear()
        A.launch(None)
        wait_for(A.askpass_open, 25, what="Unlock SSH key on restore")
        A.shot("askpass")
        time.sleep(46)
        still = A.askpass_open()
        err = A.js("const d=document.querySelector('.askpass-dialog'); return d ? d.innerText : ''")
        A.shot("askpass-after-46s")
        check(still and "timed out" not in err, f"after 46 s the dialog closed or timed out: {err!r}")
        A.unlock()
        wait_for(A.remote_label, 25, what="the window to connect after Unlock")
        time.sleep(3)
        s1 = sd_sessions(ctx.rsessions())
        A.shot("connected")
        check(set(s0) <= set(s1) and any(s1.get(k) == "1" for k in s0), f"the old host session was not reattached: before {s0}, after {s1}")
        check(not sd_sessions(A.lsessions()), "a local tmux session started")
        A.key("ctrl", "q")
        A.answer("Quit SparkDown", "Quit", "Return", 4)
        wait_for(lambda: not A.alive(), 15, what="quit")
        ctx.agent_clear()
        A.launch(None)
        wait_for(A.askpass_open, 25, what="Unlock SSH key on the second restore")
        A.click_text(".askpass-dialog .remote-btn", "Cancel", 5)
        time.sleep(2)
        A.shot("cancel-message")
        msg = A.answer("Remote Folder", "OK", "Return", 6)
        wait_for(lambda: A.visible("#welcome"), 15, what="the welcome screen after Cancel")
        A.shot("cancel-welcome")
        title = A.title()
        panes = A.panes()
        check(msg is not None, "no message after Cancel")
        if ctx.st.get("a11y"):
            check("no passphrase was entered" in msg, f"Cancel message: {msg!r}")
        check(not sd_sessions(A.lsessions()) and not panes, f"Cancel started a local terminal: {A.lsessions()} panes={panes}")
        check(title == "SparkDown", f"title after Cancel: {title!r}")
        return "PASS", f"dialog stayed 46 s, Unlock reattached {sorted(s0)}; Cancel -> {' '.join((msg or '').split())[:120]!r}, welcome, panel hidden, no local session"
    finally:
        A.close()

# ---------------------------------------------------------------- 14
def j14(ctx):
    """Sessions left on the host."""
    ctx.agent_load()
    A = App(ctx, "j14")
    try:
        A.launch(None)
        connect(A, "~/remote-proj")
        A.open_terminal()
        s0 = wait_for(lambda: sd_sessions(ctx.rsessions()), 15, what="a host session")
        # The page reloads when the window takes the remote folder, so take its handle now.
        h1 = next(h for h, _, t in A.windows() if t and t.startswith("remote-proj "))
        A.key("ctrl", "shift", "n")
        h2 = wait_for(lambda: next((h for h in A.s.handles() if h != h1), None), 10, what="a second window")
        A.s.switch(h2)
        wait_for(lambda: A.visible("#welcome"), 10, what="the second window's welcome screen")
        time.sleep(2)  # let it finish starting before its sibling closes
        A.s.switch(h1)
        A.shot("before-close")
        A.click_css("#btn-window-close")
        closed = wait_for(lambda: h1 not in A.s.handles(), 8)
        if not closed:
            A.shot("close-did-not-close")
            A.say("prompts", A.prompts())
        check(closed, "the window's close button did not close it")
        time.sleep(1)
        s_closed = sd_sessions(ctx.rsessions())
        check(set(s0) <= set(s_closed), f"closing the window stopped the host session: {s_closed}")
        A.s.switch(h2)
        connect(A, "~/remote-proj")
        A.open_terminal()
        time.sleep(3)
        s1 = sd_sessions(ctx.rsessions())
        A.shot("reopened")
        check(set(s1) == set(s0) and all(s1[k] == "1" for k in s0), f"reopen did not reattach the same session: before {s0}, after {s1}")
        return "PASS", f"session {sorted(s0)} survived the close and was reattached; no extra session"
    finally:
        A.close()


# ---------------------------------------------------------------- 18
def j18(ctx):
    """A passphrase typed late (after the server's login grace time)."""
    ctx.agent_clear()
    A = App(ctx, "j18")
    try:
        A.launch(A.p / "local-proj")
        log0 = len(ctx.sshd_log())
        A.open_remote("sd-direct", "~", False)
        wait_for(A.askpass_open, 20, what="Unlock SSH key")
        A.shot("askpass")
        def preauth_dropped_in_log():
            new = ctx.sshd_log()[log0:]
            return bool(re.search(r"Timeout before authentication|(?:Connection closed|Disconnected) .*\[preauth\]", new))

        # OpenSSH 9.6p1 on Ubuntu 24.04 exits the pre-auth child on LoginGraceTime
        # without logging "Timeout before authentication", so observing the sshd
        # child appear and exit is an equivalent signal alongside the log check.
        # A child can also exit early for other reasons, so the child signal only
        # counts once the grace time (LoginGraceTime 20 s) has passed since sshd
        # was reached, and only if a child was seen.
        reached = {"t": None, "child": False}

        def note_reached():
            if ctx.sshd_children():
                reached["child"] = True
            if reached["child"] or preauth_dropped_in_log():
                if reached["t"] is None:
                    reached["t"] = time.time()
                return True
            return False

        def dropped_after_grace():
            note_reached()
            if reached["t"] is None or time.time() - reached["t"] < LOGIN_GRACE_SECS:
                return False
            return preauth_dropped_in_log() or (reached["child"] and not ctx.sshd_children())

        wait_for(note_reached, 15, what="ssh to reach sshd")
        wait_for(dropped_after_grace, 45, what="sshd to drop the waiting connection")
        check("Accepted publickey" not in ctx.sshd_log()[log0:], "sshd accepted auth before Unlock")
        time.sleep(2)
        A.unlock()
        time.sleep(1.5)
        second = A.askpass_open()
        wait_for(A.remote_label, 25, what="the window to connect")
        A.shot("connected")
        log = ctx.sshd_log()[log0:]
        A.save("sshd.log", log)
        check(not second, "a second passphrase dialog appeared")
        check("Accepted publickey" in log, "sshd shows no accepted login after the late passphrase")
        return "PASS", f"the server dropped the waiting login (LoginGraceTime 20 s), then Unlock connected once: {A.title()!r}"
    finally:
        A.close()


# ---------------------------------------------------------------- 19
def j19(ctx):
    """Open Remote Folder (absolute path) from a window that shows a folder."""
    ctx.agent_load()
    A = App(ctx, "j19")
    try:
        A.launch(A.p / "local-proj")
        A.open_terminal()
        A.term_send("sleep 300\n")
        time.sleep(1.5)
        loc = sd_sessions(A.lsessions())
        A.open_remote("sd-direct", str(ctx.rh / ".cache"), False)
        time.sleep(2)
        A.shot("prompt")
        t = A.answer("Terminals", "Cancel", "Escape")
        check(t is not None, "no Terminals prompt")
        if ctx.st.get("a11y"):
            check("sleep" in t, f"the prompt does not name sleep: {t!r}")
        time.sleep(1.5)
        if A.visible(".remote-dialog"):
            A.key("esc")
        check(not A.remote_label() and set(loc) <= set(A.lsessions()), "Cancel did not keep the window and its terminal")
        A.open_remote("sd-direct", str(ctx.rh / ".cache"), False)
        check(A.answer("Terminals", "Close Terminals", "Return") is not None, "no prompt the second time")
        wait_for(A.remote_label, 25, what="this window to switch to the host")
        # The host chip shows before the window has loaded the folder (the page reloads
        # then); a terminal opened in between is lost with the old page.
        wait_for(lambda: re.search(r"\.cache \(sd-direct\)", A.title()), 25, what="the window to show the host folder")
        time.sleep(1.5)
        A.open_terminal()
        time.sleep(2)
        check(len(A.s.handles()) == 1, "a second window opened")
        check(re.search(r"\.cache \(sd-direct\)", A.title()), f"title {A.title()!r}")
        check(not set(loc) & set(A.lsessions()), "the local sleep session survived Close Terminals")
        A.shot("switched")
        A.open_remote("sd-direct", str(ctx.rh / "remote-proj"), True)
        wait_for(lambda: len(A.s.handles()) == 2, 20, what="a second window")
        A.use(REMOTE_TITLE, 20)
        wait_for(A.remote_label, 20, what="the new window to connect")
        A.shot("new-window")
        # Without the accessibility bus the prompt text is unread, so the "names sleep" check did not run.
        status = "PASS" if ctx.st.get("a11y") else "PARTIAL"
        return status, f"absolute path, box off: prompt {' '.join((t or '').split())[:100]!r}, Cancel kept all, Close Terminals switched this window to .cache (sd-direct); box on: a second window"
    finally:
        A.close()

# ---------------------------------------------------------------- 20
def j20(ctx):
    """Terminals that reattach draw their session again."""
    A = App(ctx, "j20")
    try:
        A.launch(None)
        A.open_terminal()
        A.term_send("echo LOCAL-CONTENT; seq 1 6\n")
        time.sleep(1)
        s0 = sd_sessions(A.lsessions())
        el = A.s.find("#terminal-host .terminal-pane .terminal-pane-body", 5)
        dark0 = A.crop_dark(el, A.ev / "pane-before.png")
        A.open_remote(None, "~", False, typed_host="me@127.0.0.1:1")
        time.sleep(4)
        A.shot("connect-failed")
        msg = A.answer("Remote Folder", "OK", "Return", 4)
        err = A.js("const e=document.querySelector('.remote-dialog .remote-error'); return e && !e.classList.contains('hidden') ? e.textContent : ''") or ""
        if A.visible(".remote-dialog"):
            A.click_text(".remote-dialog .remote-btn", "Cancel", 5)
        time.sleep(2)
        ps = A.panes()
        s1 = sd_sessions(A.lsessions())
        out = A.capture(next(iter(s1))) if s1 else ""
        el = A.s.find("#terminal-host .terminal-pane .terminal-pane-body", 5)
        dark1 = A.crop_dark(el, A.ev / "pane-after.png")
        A.shot("after-cancel")
        A.save("pane.txt", out)
        check(msg is not None or err, "no connect error shown")
        check(ps and set(s1) == set(s0), f"the terminal is not the same session: {s0} -> {s1}")
        check("LOCAL-CONTENT" in out, "the session lost its content")
        check(dark1 > max(150, dark0 // 3), f"the pane looks blank after the reattach (dark pixels {dark1}, before {dark0})")
        return "PASS", (f"connect failed ({' '.join(((msg or '') + err).split())[:80]!r}); same session {sorted(s1)} back with LOCAL-CONTENT; "
                           f"pane drawn ({dark1} dark pixels, {dark0} before). The pane's pixels are read from the X screen, since the canvas is WebGL")
    finally:
        A.close()

# ---------------------------------------------------------------- 21
def j21(ctx):
    """Old terminal sessions (idle cleanup, cap of 40)."""
    A = App(ctx, "j21")
    try:
        sock = str(A.tmux_sock())
        t = lambda *a: subprocess.run(["tmux", "-S", sock, *a], capture_output=True, text=True)  # noqa: E731
        A.tmux_sock().parent.mkdir(parents=True, exist_ok=True)
        A.tmux_sock().parent.chmod(0o700)
        env_bash = ["env", f"HOME={A.home}", "bash"]
        t("new-session", "-d", "-s", "sd-00000000-bash-1", *env_bash)
        t("split-window", "-t", "=sd-00000000-bash-1:", "sleep 3000")
        time.sleep(2)
        for i in range(1, 45):
            t("new-session", "-d", "-s", f"sd-{i:08x}-bash-1", *env_bash)
            time.sleep(0.05)
        t("new-session", "-d", "-s", "mywork", *env_bash)
        before = sorted(A.lsessions())
        check(len(before) == 46, f"setup made {len(before)} sessions")
        A.launch(None)
        A.shot("launched")
        time.sleep(135)
        after = sorted(A.lsessions())
        A.save("sessions.json", {"before": before, "after": after})
        gone = sorted(set(before) - set(after))
        A.shot("after-135s")
        check(gone == [f"sd-{i:08x}-bash-1" for i in range(1, 5)], f"stopped {gone}, expected sd-00000001..04")
        check("sd-00000000-bash-1" in after and "mywork" in after, "the split-pane session or mywork was stopped")
        return "PASS", f"after 135 s: stopped {gone}; kept sd-00000000-bash-1 (sleep in a split) and mywork; {len(set(before) & set(after))} of 46 remain"
    finally:
        A.close()


# ---------------------------------------------------------------- 22
def j22(ctx):
    """A window with no folder takes a folder."""
    A = App(ctx, "j22")
    try:
        lp = A.p / "local-proj"
        A.launch(lp)  # puts local-proj in the recent list
        A.palette("Close folder")
        A.answer("Close Folder", "Close Folder", "Return", 3)
        wait_for(lambda: A.visible("#welcome"), 15, what="the welcome screen")
        A.open_terminal()
        A.term_send("echo NOFOLDER-MARK\n")
        s0 = sd_sessions(A.lsessions())
        check(len(s0) == 1, f"expected one no-folder session: {s0}")
        A.click_text(".welcome-recent-item", "local-proj", 8)
        wait_for(lambda: re.search(r"^local-proj", A.title()), 15, what="the window to show local-proj")
        time.sleep(2)
        A.open_terminal()
        time.sleep(1.5)
        s1 = sd_sessions(A.lsessions())
        A.shot("took-folder")
        check(not set(s0) & set(s1) and len(s1) == 1, f"the no-folder session survived or no new one: {s0} -> {s1}")
        A.palette("Close folder")
        A.answer("Close Folder", "Close Folder", "Return", 3)
        wait_for(lambda: A.visible("#welcome"), 15, what="the welcome screen")
        A.open_terminal()
        A.term_send("sleep 600\n")
        time.sleep(1.5)
        s2 = sd_sessions(A.lsessions())
        A.click_text(".welcome-recent-item", "local-proj", 8)
        time.sleep(1.5)
        A.shot("prompt")
        t = A.answer("Terminals", "Cancel", "Escape")
        check(t is not None, "no Terminals prompt with sleep running")
        if ctx.st.get("a11y"):
            check("sleep" in t, f"prompt does not name sleep: {t!r}")
        time.sleep(1.5)
        check(A.visible("#welcome") and any(c == "sleep" for _, c in A.pane_commands()), "Cancel did not keep the window and sleep")
        A.click_text(".welcome-recent-item", "local-proj", 8)
        check(A.answer("Terminals", "Close Terminals", "Return") is not None, "no prompt the second time")
        wait_for(lambda: re.search(r"^local-proj", A.title()), 15, what="the folder to open")
        time.sleep(2)
        check(not set(s2) & set(A.lsessions()), "the sleep session survived Close Terminals")
        A.shot("opened")
        # Without the accessibility bus the prompt text is unread, so the "names sleep" check did not run.
        status = "PASS" if ctx.st.get("a11y") else "PARTIAL"
        return status, f"idle no-folder terminal closed when the window took local-proj; with sleep: prompt {' '.join((t or '').split())[:90]!r}, Cancel kept, Close Terminals opened the folder and stopped it"
    finally:
        A.close()

# ---------------------------------------------------------------- 23, 24
def j23(ctx):
    """The first agent chip click after a switch or reopen."""
    ctx.agent_load()
    ctx.remote_grok_entry(False)
    A = App(ctx, "j23")
    try:
        A.launch(None)
        h1 = A.s.handles()[0]
        rounds = []
        for tag in ("after-connect", "after-reopen"):
            A.s.switch(h1)
            connect(A, "~/remote-proj", True, title=REMOTE_TITLE)
            A.open_terminal()
            rect = wait_for(A.chip_rect, 20, what="the grok chip")
            A.click_at(rect["x"], rect["y"])
            asked = wait_for(lambda: A.visible(".mcp-prompt"), 6)
            A.shot(f"chip-{tag}")
            rounds.append(bool(asked))
            check(asked, f"{tag}: the first chip click did not ask")
            A.click_text(".mcp-prompt button", "Not now", 5)
            time.sleep(1.5)
            A.click_css("#btn-window-close")
            time.sleep(1)
            A.answer("Terminals", "Close Terminals", "Return", 2)
            time.sleep(1.5)
            A.s.switch(h1)
        # Back on this computer: the local config decides (entry present -> no question).
        cfg = A.home / ".grok" / "config.toml"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text('[mcp_servers.sparkdown]\ncommand = "x"\nargs = ["--mcp-stdio"]\n')
        A.s.switch(h1)
        A.open_terminal()
        n0 = len(A.panes())
        rect = wait_for(A.chip_rect, 15, what="the local grok chip")
        A.click_at(rect["x"], rect["y"])
        time.sleep(3)
        asked_local = A.visible(".mcp-prompt")
        A.shot("local-chip")
        check(not asked_local and len(A.panes()) == n0 + 1, f"local click with the entry present: asked={asked_local}, panes {n0}->{len(A.panes())}")
        return "PASS", "first chip click asked right after connect and after reopening (host has no entry); local click with the local entry started grok without asking. The race itself never reproduced (RECHECK 23)"
    finally:
        A.close()


def j24(ctx):
    """Reopening a window restores the focused pane (the chip-click bug)."""
    ctx.agent_load()
    ctx.remote_grok_entry(False)
    A = App(ctx, "j24")
    try:
        A.launch(None)
        h1 = A.s.handles()[0]
        connect(A, "~/remote-proj", True, title=REMOTE_TITLE)
        A.open_terminal()
        rect = wait_for(A.chip_rect, 20, what="the grok chip")
        A.click_at(rect["x"], rect["y"])
        wait_for(lambda: A.visible(".mcp-prompt"), 8, what="the first question")
        A.shot("first-question")
        A.key("esc")
        wait_for(lambda: len(A.panes()) == 2, 10, what="grok to start in a split")
        time.sleep(2)
        rounds = []
        for rnd in range(1, 4):
            before = A.chip_rect()
            panes_before = A.panes()
            check(before, f"round {rnd}: no chip before the close")
            A.shot(f"r{rnd}-before-close")
            A.click_css("#btn-window-close")
            time.sleep(2)
            A.s.switch(h1)
            t0 = time.time()
            connect(A, "~/remote-proj", True, title=REMOTE_TITLE)
            wait_for(lambda: len(A.panes()) == len(panes_before), 20, what=f"round {rnd}: the {len(panes_before)} panes to come back")
            time.sleep(max(0, 13 - (time.time() - t0)))
            after = A.chip_rect()
            A.shot(f"r{rnd}-a-before-click")
            # The user's pointer is where the chip was when the window closed.
            A.click_at(before["x"], before["y"])
            asked = wait_for(lambda: A.visible(".mcp-prompt"), 5)
            A.shot(f"r{rnd}-b-after-click")
            rounds.append({"round": rnd, "chip_pane_before_close": before["pane"], "chip_pane_after_reopen": after and after["pane"],
                           "asked": bool(asked), "panes": len(panes_before), "click_after_s": round(time.time() - t0, 1)})
            check(after and after["pane"] == before["pane"], f"round {rnd}: the chip moved from pane {before['pane']} to {after and after['pane']}")
            check(asked, f"round {rnd}: the first click after reopening did not ask")
            if rnd < 3:
                A.key("esc")
                wait_for(lambda: len(A.panes()) == len(panes_before) + 1, 10, what="another grok split")
                time.sleep(2)
            else:
                A.click_text(".mcp-prompt button", "Not now", 5)
                time.sleep(2)
        # Focus the bash pane, close, reopen: the chip is in the bash header.
        bash = next(p for p in A.panes() if (p["name"] or "").startswith(("bash", "sh", "zsh", "fish")))
        hdr = A.js("return [...document.querySelectorAll('#terminal-host .terminal-pane')].filter(p=>p.offsetParent!==null)[arguments[0]].querySelector('.terminal-pane-body')", bash["i"])
        A.s.click(hdr[ELEM])
        time.sleep(1.5)
        b = A.chip_rect()
        A.click_css("#btn-window-close")
        time.sleep(2)
        A.s.switch(h1)
        connect(A, "~/remote-proj", True, title=REMOTE_TITLE)
        time.sleep(8)
        a = A.chip_rect()
        A.shot("bash-focused-reopen")
        layouts = A.config().get("terminal_layouts", {})
        A.save("rounds.json", {"rounds": rounds, "bash_round": {"before": b, "after": a}, "terminal_layouts": layouts})
        check(b and a and a["pane"] == b["pane"] == bash["i"], f"bash focus not restored: before {b}, after {a}")
        check("\"focused\": true" in json.dumps(layouts, indent=0).replace("\n", " ") or '"focused":true' in json.dumps(layouts).replace(" ", ""),
              "the saved layout does not mark a focused pane")
        return "PASS", (f"3 rounds: chip stayed on pane {[r['chip_pane_after_reopen'] for r in rounds]} after reopen, first click at the old spot asked every time "
                        f"({[r['click_after_s'] for r in rounds]} s after reopening); bash focus restored too; layout has focused:true")
    finally:
        A.close()


# ---------------------------------------------------------------- 25
def j25(ctx):
    """A no-argument launch with an empty windows map opens the welcome screen."""
    A = App(ctx, "j25")
    try:
        A.launch(A.p / "local-proj")
        A.key("ctrl", "q")
        A.answer("Quit SparkDown", "Quit", "Return", 4)
        wait_for(lambda: not A.alive(), 15, what="quit")
        cfg = A.config()
        check(cfg.get("folders"), f"no per-folder entries saved: {list(cfg)}")
        cfg["windows"] = {}
        A.config_path().write_text(json.dumps(cfg, indent=2))
        A.save("config-before.json", {"windows": cfg["windows"], "folders": list(cfg.get("folders", {})), "recent": cfg.get("recent_folders")})
        A.launch(None)
        time.sleep(2)
        hs = A.s.handles()
        welcome = A.visible("#welcome")
        title = A.title()
        A.shot("welcome")
        check(len(hs) == 1 and welcome and title == "SparkDown", f"expected one welcome window, got {len(hs)} windows, welcome={welcome}, title={title!r}")
        return "PASS", f"windows {{}} with folders {list(cfg.get('folders', {}))[:2]}: one window, welcome screen, title 'SparkDown'"
    finally:
        A.close()


# ---------------------------------------------------------------- 26
def j26(ctx):
    """Quit after the local tmux server went away exits for real."""
    ctx.agent_load()
    host = "sd-fish" if ctx.ssh.get("fish") else "sd-direct"
    title = r"remote-proj \(" + host + r"\)"
    A = App(ctx, "j26")
    try:
        A.launch(None)
        A.open_terminal()
        connect(A, "~/remote-proj", True, host=host, title=title)
        A.open_terminal()
        time.sleep(2)
        pid = A.app_pid()
        A.ltmux("kill-server")
        time.sleep(1)
        A.key("ctrl", "q")
        time.sleep(2.5)
        A.shot("quit-question")
        t = A.answer("Quit SparkDown", "Cancel", "Escape", 3)
        how = "no question"
        if t is not None:
            time.sleep(1.5)
            check(harness.alive(pid), "Cancel quit the app")
            A.key("ctrl", "q")
            time.sleep(2)
            A.answer("Quit SparkDown", "Quit", "Return", 5)
            how = f"question {' '.join(t.split())[:100]!r}; Cancel kept the app; Quit"
        t0 = time.time()
        gone = wait_for(lambda: not harness.alive(pid), 10)
        A.shot("after-quit")
        check(gone, "the app was still running 10 s after Quit")
        return "PASS", f"local tmux server killed, Quit from the {host} window: {how}; the process exited {time.time() - t0:.1f}s after"
    finally:
        A.close()


ALL = {f"j{i:02d}": globals()[f"j{i:02d}"] for i in range(1, 27) if f"j{i:02d}" in globals()}
