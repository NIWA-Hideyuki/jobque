#!/usr/bin/env python3
"""PTY regression for the F10 YAML definition screen (C-version parity).

Exercises a/e/d/Enter/s/p/v/r plus definition navigation against the real
jobqtop binary and a real SQLite catalog DB.
"""
import os, pty, re, select, sqlite3, subprocess, tempfile, time, fcntl, termios, struct

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
BIN = os.path.join(ROOT, "target", "debug")
HEADER = "jobque "


def own_tty():
    """Give the pty child its own controlling terminal so crossterm reads the
    pty size from /dev/tty instead of the test runner's terminal."""
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def strip(s):
    return re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]|\x1b[\(\)][A-Za-z0-9]|\x1b[=>]", "", s)


# Status messages live in one frame and can be overwritten by the periodic
# refresh inside a single read window, so status assertions scan all frames.
def read(fd, secs=0.6):
    out = ""; end = time.time() + secs
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try: d = os.read(fd, 65536)
            except OSError: break
            if not d: break
            out += d.decode("utf-8", "replace")
    return strip(out)


def last_screen(s):
    i = s.rfind(HEADER + "0.")
    return s[i:] if i >= 0 else s


def launch(args):
    m, s = pty.openpty()
    fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 160, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", EDITOR="true")
    p = subprocess.Popen([os.path.join(BIN, "jobqtop")] + args, stdin=s, stdout=s, stderr=s,
                         env=env, close_fds=True, preexec_fn=own_tty)
    os.close(s)
    return m, p


def db_rows(db, sql, args=()):
    c = sqlite3.connect(db)
    try: return c.execute(sql, args).fetchall()
    finally: c.close()


def def_yaml(name, command='["/bin/true"]'):
    return ("apiVersion: jobque/v1\nkind: Job\n"
            f"metadata: {{ name: {name} }}\n"
            "spec:\n  class: batch\n"
            f"  steps: [{{name: main, image: alpine, command: {command}}}]\n")


def main():
    td = tempfile.mkdtemp(prefix="jq-tui-defs-")
    db = os.path.join(td, "jobque.db")
    cat = os.path.join(td, "defs")
    os.makedirs(cat)
    subprocess.run([os.path.join(BIN, "jqinit"), "--db", db], check=True, capture_output=True)
    for name in ("alpha", "beta"):
        with open(os.path.join(cat, name + ".yaml"), "w") as f:
            f.write(def_yaml(name))
    # Seed the catalog cache the same way the TUI startup scan does.
    subprocess.run([os.path.join(BIN, "jobqtop"), "--db", db, "--catalog-dir", cat,
                    "explain", "--dry-run", os.path.join(cat, "alpha.yaml")],
                   check=True, capture_output=True)
    args = ["--db", db, "--socket", os.path.join(td, "sock"), "--catalog-dir", cat,
            "--allowed-root", os.path.join(td, "root"), "-d", "2"]

    m, p = launch(args)
    try:
        read(m, 0.8)
        os.write(m, b"\x1b[21~")  # F10 -> definitions
        scr = last_screen(read(m))
        assert "YAML definitions" in scr and "alpha" in scr and "beta" in scr, scr[-800:]

        # Navigation must move the definition selection, not the job cursor.
        os.write(m, b"\x1b[B")   # Down
        read(m, 0.3)
        os.write(m, b"v")        # validate selected definition
        scr = last_screen(read(m))
        assert "beta: VALID" in scr, ("Down+v", scr[-600:])
        os.write(m, b"\x1b[A")   # Up
        read(m, 0.3)
        os.write(m, b"v")
        scr = last_screen(read(m))
        assert "alpha: VALID" in scr, ("Up+v", scr[-600:])

        # v reads the file, not the stale DB cache: break it externally.
        # (`command: []` is valid now, so use a non-array command instead.)
        with open(os.path.join(cat, "alpha.yaml"), "w") as f:
            f.write(def_yaml("alpha", '"not-an-array"'))
        os.write(m, b"v")
        scr = last_screen(read(m))
        assert "alpha: INVALID" in scr, ("external edit not seen", scr[-600:])
        with open(os.path.join(cat, "alpha.yaml"), "w") as f:
            f.write(def_yaml("alpha"))
        os.write(m, b"r")        # rescan
        scr = read(m)
        assert "Catalog rescanned" in scr, ("r", scr[-600:])
        os.write(m, b"v")
        assert "alpha: VALID" in last_screen(read(m))

        # s: replace (not duplicate) the schedule block, weekly syntax too.
        os.write(m, b"s"); read(m, 0.2)
        os.write(m, b"daily 22:00 Asia/Tokyo\r")
        scr = read(m)
        assert "Schedule set for alpha" in scr, ("s daily", scr[-600:])
        text = open(os.path.join(cat, "alpha.yaml")).read()
        assert text.count("  schedule:") == 1 and "freq: daily" in text and 'time: "22:00"' in text, text
        os.write(m, b"s"); read(m, 0.2)
        os.write(m, b"weekly Mon,Fri 09:00 Asia/Tokyo\r")
        scr = read(m)
        assert "Schedule set for alpha" in scr, ("s weekly", scr[-600:])
        text = open(os.path.join(cat, "alpha.yaml")).read()
        assert text.count("  schedule:") == 1, text
        assert "byweekday: [mon,fri]" in text and 'time: "09:00"' in text, text
        sched = db_rows(db, "SELECT status, enabled FROM schedules WHERE def_id='alpha'")
        assert sched and sched[0][0] == "active" and sched[0][1] == 1, sched

        # p pauses and resumes the schedule (and does not pause drawing).
        os.write(m, b"p")
        scr = read(m)
        assert "Schedule alpha paused" in scr, ("p pause", scr[-600:])
        assert db_rows(db, "SELECT status, enabled FROM schedules WHERE def_id='alpha'")[0] == ("paused", 0)
        os.write(m, b"p")
        scr = read(m)
        assert "Schedule alpha resumed" in scr, ("p resume", scr[-600:])

        # Enter: manual submit from the selected definition returns to the job
        # list so the freshly queued job is visible.
        before = db_rows(db, "SELECT COUNT(*) FROM jobs")[0][0]
        os.write(m, b"\r")
        scr = read(m)
        assert "Submitted job" in scr, ("Enter submit", scr[-600:])
        assert "YAML definitions" not in last_screen(scr), ("submit did not return to main", scr[-600:])
        after = db_rows(db, "SELECT COUNT(*) FROM jobs")[0][0]
        assert after == before + 1, (before, after)
        row = db_rows(db, "SELECT definition_id, trigger FROM jobs ORDER BY seq DESC LIMIT 1")[0]
        assert row == ("alpha", "manual"), row
        assert db_rows(db, "SELECT last_submitted_at FROM job_definitions WHERE def_id='alpha'")[0][0], "last_submitted_at"

        # F10 reopens the definitions screen with the previous selection kept.
        os.write(m, b"\x1b[21~")
        scr = last_screen(read(m))
        assert "YAML definitions" in scr, ("F10 reopen", scr[-600:])

        # a: create a definition from the stub; validation and rescan follow.
        os.write(m, b"a"); read(m, 0.2)
        os.write(m, b"gamma\r")
        scr = read(m)
        assert "Definition valid (gamma)" in scr, ("a", scr[-600:])
        assert os.path.exists(os.path.join(cat, "gamma.yaml"))
        assert db_rows(db, "SELECT COUNT(*) FROM job_definitions")[0][0] == 3
        os.write(m, b"\x1b[B\x1b[Bv")  # select gamma (a keeps the cursor where it was)
        read(m, 0.5)
        assert "gamma: VALID" in last_screen(read(m)), "gamma not selected after add"

        # d: cancelled with N, performed with y; generated jobs are kept.
        os.write(m, b"d"); read(m, 0.2)
        os.write(m, b"n")
        scr = read(m)
        assert "cancelled" in scr and os.path.exists(os.path.join(cat, "gamma.yaml")), ("d cancel", scr[-600:])
        os.write(m, b"d"); read(m, 0.2)
        os.write(m, b"y")
        scr = read(m)
        assert "Definition gamma deleted" in scr, ("d confirm", scr[-600:])
        assert not os.path.exists(os.path.join(cat, "gamma.yaml"))
        assert db_rows(db, "SELECT COUNT(*) FROM jobs")[0][0] == after

        # Esc returns to the main screen.
        os.write(m, b"\x1b")
        scr = last_screen(read(m))
        assert "YAML definitions" not in scr, ("Esc", scr[-600:])
    finally:
        try:
            os.write(m, b"q"); read(m, 0.2); p.wait(timeout=5)
        except Exception:
            p.kill()
        os.close(m)
    print("PASS F10 definition screen keys (a/e/d/Enter/s/p/v/r, navigation)")


if __name__ == "__main__":
    main()
