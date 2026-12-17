#!/usr/bin/env python3
"""PTY regression for jobqtop: rendered tokens, key paths, exit code and store state."""
import os, pty, re, select, subprocess, sys, tempfile, time, fcntl, termios, struct

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
BIN = os.path.join(ROOT, "target", "debug")

def own_tty():
    """Give the pty child its own controlling terminal so crossterm reads the
    pty size from /dev/tty instead of the test runner's terminal."""
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

def strip_ansi(s):
    return re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]|\x1b[\(\)][A-Za-z0-9]|\x1b[=>]", "", s)

def read_raw_available(fd, seconds=0.4):
    out = ""
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try:
                data = os.read(fd, 65536)
            except OSError:
                break
            if not data:
                break
            out += data.decode("utf-8", "replace")
    return out

def read_available(fd, seconds=0.4):
    return strip_ansi(read_raw_available(fd, seconds))

def main():
    td = tempfile.mkdtemp(prefix="jq-tui-")
    db = os.path.join(td, "jobque.db")
    sock = os.path.join(td, "jobqd.sock")
    cat = os.path.join(td, "defs")
    root = os.path.join(td, "root")
    os.makedirs(cat); os.makedirs(root)
    subprocess.run([os.path.join(BIN, "jqinit"), "--db", db], check=True, capture_output=True)
    yml = os.path.join(td, "tui.yaml")
    with open(yml, "w") as f:
        f.write("""apiVersion: jobque/v1
kind: Job
metadata: { name: tui-smoke }
spec:
  class: batch
  priority: 4
  output: /out/tui.log
  steps:
    - name: main
      image: alpine
      command: ["/bin/echo", "tui"]
""")
    r = subprocess.run([os.path.join(BIN, "jobqtop"), "--db", db, "submit", yml],
                       capture_output=True, text=True, check=True)
    job_id = r.stdout.strip().split()[-1]
    # A second queued job with no prior dependency stays Q and must render the
    # TUI's dependency-stuck marker (`Q!`) plus the header counter.
    stuck_yml = os.path.join(td, "stuck.yaml")
    with open(stuck_yml, "w") as f:
        f.write("""apiVersion: jobque/v1
kind: Job
metadata: { name: tui-stuck }
spec:
  dependsOn: [ghost-parent]
  steps:
    - name: main
      image: alpine
      command: ["/bin/echo", "stuck"]
""")
    subprocess.run([os.path.join(BIN, "jobqtop"), "--db", db, "submit",
                    "--def-id", "tui-stuck", stuck_yml],
                   capture_output=True, text=True, check=True)

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 40, 160, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", LINES="40", COLUMNS="160")
    p = subprocess.Popen([os.path.join(BIN, "jobqtop"), "--db", db, "--socket", sock,
                          "--allowed-root", root, "--catalog-dir", cat, "-d", "2"],
                         stdin=slave, stdout=slave, stderr=slave, env=env, close_fds=True,
                         preexec_fn=own_tty)
    os.close(slave)
    try:
        raw = read_raw_available(master, 1.0)
        screen = strip_ansi(raw)
        assert "jobque" in screen, screen[-2000:]
        assert "JOB_NAME" in screen, screen[-2000:]
        assert "tui-smoke" in screen, screen[-2000:]
        assert "F1Help" in screen and "F12Info" in screen, screen[-2000:]
        assert "F4Filter" in screen and "F9Actions" in screen, screen[-2000:]
        assert "1 stuck" in screen, screen[-2000:]
        assert "Q!" in screen, screen[-2000:]
        # The legend must be legible: reverse video, not black-on-black.
        pos = raw.find("F1Help")
        assert pos >= 0
        prefix = raw[max(0, pos - 80):pos]
        assert "\x1b[7m" in prefix, repr(prefix)
        assert "\x1b[38;5;0m" not in prefix, repr(prefix)

        # F4 filter prompt -> type a term -> Enter
        os.write(master, b"\x1b[14~tui-smoke\r")
        screen = read_available(master, 0.6)
        assert "filter=tui-smoke" in screen, screen[-1500:]

        # F12 detail view
        os.write(master, b"\x1b[24~")
        screen = read_available(master, 0.6)
        assert "Job " in screen and job_id in screen, screen[-2000:]
        assert "transitions" in screen, screen[-1500:]

        # Back to main, toggle class tab and sort, then quit
        os.write(master, b"\x1b")
        os.write(master, b"\x1b[17~")  # F6 sort
        os.write(master, b"P")          # sort by priority
        os.write(master, b"q")
        p.wait(timeout=5)
        assert p.returncode == 0, f"exit code {p.returncode}"
        print("TUI PTY OK (job %s)" % job_id)
    finally:
        if p.poll() is None:
            p.kill(); p.wait()
        os.close(master)

if __name__ == "__main__":
    main()
