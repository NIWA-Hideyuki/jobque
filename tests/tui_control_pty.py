#!/usr/bin/env python3
"""PTY regression for the merged jobqtop control panel (former jobqctl)."""
import os, pty, re, select, subprocess, tempfile, time, fcntl, termios, struct

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
BIN = os.path.join(ROOT, "target", "debug")


def own_tty():
    """Give the pty child its own controlling terminal so crossterm reads the
    pty size from /dev/tty instead of the test runner's terminal."""
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def strip_ansi(s):
    return re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]|\x1b[\(\)][A-Za-z0-9]|\x1b[=>]", "", s)


def read_available(fd, seconds=0.5):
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
    return strip_ansi(out)


def main():
    td = tempfile.mkdtemp(prefix="jq-ctl-tui-")
    db = os.path.join(td, "jobque.db")
    sock = os.path.join(td, "jobqd.sock")
    cat = os.path.join(td, "defs")
    root = os.path.join(td, "root")
    os.makedirs(cat)
    os.makedirs(root)
    subprocess.run([os.path.join(BIN, "jqinit"), "--db", db], check=True, capture_output=True)
    yml = os.path.join(td, "ctl.yaml")
    with open(yml, "w") as f:
        f.write("""apiVersion: jobque/v1
kind: Job
metadata: { name: ctl-probe }
spec:
  class: batch
  steps:
    - name: main
      image: alpine
      command: ["/bin/true"]
""")
    r = subprocess.run(
        [os.path.join(BIN, "jobqtop"), "--db", db, "--socket", sock,
         "--allowed-root", root, "submit", yml],
        capture_output=True, text=True, check=True)
    job_id = r.stdout.strip().split()[-1]

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 160, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", LINES="40", COLUMNS="160")
    p = subprocess.Popen(
        [os.path.join(BIN, "jobqtop"), "--db", db, "--socket", sock,
         "--allowed-root", root, "--catalog-dir", cat, "-d", "2"],
        stdin=slave, stdout=slave, stderr=slave, env=env, close_fds=True,
        preexec_fn=own_tty)
    os.close(slave)
    try:
        read_available(master, 0.8)
        # F11 is deliberately unbound: Windows Terminal consumes it for fullscreen.
        os.write(master, b"\x1b[23~")
        s = read_available(master, 0.4)
        assert "Control (former jobqctl)" not in s, s[-1500:]
        # The ASCII key opens the panel instead.
        os.write(master, b"c")
        s = read_available(master, 0.6)
        assert "Control (former jobqctl)" in s, s[-2000:]
        assert "Explain job" in s and "Queues / class limits" in s, s[-2000:]

        # 1 = explain; the prompt is pre-filled with the selected job id.
        os.write(master, b"1")
        s = read_available(master, 0.4)
        assert "Explain job id:" in s and job_id in s, s[-2000:]
        os.write(master, b"\r")
        s = read_available(master, 0.8)
        assert "Job ID:" in s and "Result:" in s, s[-2500:]
        assert "eligible for dispatch" in s, s[-2500:]

        # 7 = queues (read-only operation, no prompt).
        os.write(master, b"7")
        s = read_available(master, 0.6)
        assert "max=4" in s and "weight=3" in s, s[-2500:]

        # 3 = backup with an explicit path; sidecar must be created too.
        bak = os.path.join(td, "panel.db")
        os.write(master, b"3")
        s = read_available(master, 0.4)
        assert "Backup path" in s, s[-2000:]
        os.write(master, (bak + "\r").encode())
        s = read_available(master, 0.8)
        assert "control 3 done" in s or "backup:" in s, s[-2500:]
        assert os.path.isfile(bak) and os.path.isfile(bak + ".sha256")

        # Reopen the panel, then leave and quit.
        os.write(master, b"\x1b")
        read_available(master, 0.4)
        os.write(master, b"c")
        s = read_available(master, 0.5)
        assert "Control (former jobqctl)" in s, s[-2000:]
        os.write(master, b"\x1b")
        read_available(master, 0.4)
        os.write(master, b"q")
        p.wait(timeout=5)
        assert p.returncode == 0, f"exit code {p.returncode}"
        print("CONTROL PTY OK (job %s)" % job_id)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        os.close(master)


if __name__ == "__main__":
    main()
