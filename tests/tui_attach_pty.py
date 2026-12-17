#!/usr/bin/env python3
"""PTY regression for full-screen docker attach (F12 -> a).

Uses a stub docker CLI (JOBQUE_DOCKER) so no container is needed: the stub
prints a banner, reads one line from the inherited stdin, echoes it, and exits.
The test asserts the terminal is handed over (banner + typed input visible) and
that jobqtop restores its own screen afterwards.
"""
import os, pty, re, select, sqlite3, subprocess, tempfile, time, fcntl, termios, struct

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
BIN = os.path.join(ROOT, "target", "debug")


def own_tty():
    """Give the pty child its own controlling terminal so crossterm reads the
    pty size from /dev/tty instead of the test runner's terminal."""
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def strip(s):
    return re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]|\x1b[\(\)][A-Za-z0-9]|\x1b[=>]", "", s)


def read(fd, secs=0.8):
    out = ""; end = time.time() + secs
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try: d = os.read(fd, 65536)
            except OSError: break
            if not d: break
            out += d.decode("utf-8", "replace")
    return strip(out)


def read_raw(fd, secs=0.8):
    out = b""; end = time.time() + secs
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try: d = os.read(fd, 65536)
            except OSError: break
            if not d: break
            out += d
    return out


def main():
    td = tempfile.mkdtemp(prefix="jq-tui-attach-")
    db = os.path.join(td, "jobque.db")
    cat = os.path.join(td, "defs")
    root = os.path.join(td, "root")
    os.makedirs(cat)
    os.makedirs(os.path.join(root, "out"))
    subprocess.run([os.path.join(BIN, "jqinit"), "--db", db], check=True, capture_output=True)

    yaml = os.path.join(cat, "attach-me.yaml")
    with open(yaml, "w") as f:
        f.write("apiVersion: jobque/v1\nkind: Job\n"
                "metadata: { name: attach-me }\n"
                "spec:\n  class: batch\n  service: true\n  output: /out/attach.log\n"
                "  steps: [{name: main, image: alpine, command: [\"/bin/sleep\", \"60\"]}]\n")
    common = ["--db", db, "--socket", os.path.join(td, "sock"), "--catalog-dir", cat,
              "--allowed-root", root]
    subprocess.run([os.path.join(BIN, "jobqtop")] + common + ["submit", yaml],
                   check=True, capture_output=True)
    c = sqlite3.connect(db)
    try:
        c.execute("UPDATE jobs SET state='R', container_id='fakecontainer', started_at='2026-01-01T00:00:00Z'")
        c.commit()
    finally:
        c.close()

    stub = os.path.join(td, "docker-stub.sh")
    with open(stub, "w") as f:
        f.write("#!/bin/sh\necho \"ATTACH-STUB $2\"\nIFS= read -r line\necho \"INPUT:$line\"\nexit 0\n")
    os.chmod(stub, 0o755)

    m, s = pty.openpty()
    fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 160, 0, 0))
    env = dict(os.environ, TERM="xterm-256color", JOBQUE_DOCKER=stub)
    p = subprocess.Popen([os.path.join(BIN, "jobqtop")] + common + ["-d", "2"],
                         stdin=s, stdout=s, stderr=s, env=env, close_fds=True,
                         preexec_fn=own_tty)
    os.close(s)
    stream = ""
    try:
        stream += read(m, 0.8)
        os.write(m, b"\x1b[24~")  # F12 detail
        stream += read(m, 0.6)
        os.write(m, b"a")         # full-screen attach
        stream += read(m, 1.0)
        assert "ATTACH-STUB fakecontainer" in stream, ("attach did not take the terminal", stream[-800:])
        os.write(m, b"hello world\n")
        stream += read(m, 1.0)
        assert "INPUT:hello world" in stream, ("stdin not forwarded", stream[-800:])
        stream += read(m, 1.0)
        assert "back to jobqtop" in stream, ("did not return to jobqtop", stream[-800:])
        # The TUI must be drawn again after the handover.
        assert "F10Defs" in stream[-2000:], ("jobqtop screen missing after attach", stream[-800:])
        os.write(m, b"\x1b")      # detail -> main
        read(m, 0.3)
        os.write(m, b"q")
        # The exit path must end with a newline so the shell prompt cannot
        # resume mid-line after a full-screen attach handover.
        tail = read_raw(m, 0.8)
        p.wait(timeout=5)
        assert tail.endswith(b"\r\n"), ("missing exit newline", tail[-80:])
    finally:
        try: p.kill()
        except Exception: pass
        os.close(m)
    print("PASS full-screen attach (terminal handover, stdin, return to jobqtop)")


if __name__ == "__main__":
    main()
