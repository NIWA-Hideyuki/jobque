#!/usr/bin/env python3
"""PTY checks for the TUI conformance fixes: F9 order, readonly, -f quick submit."""
import os, pty, re, select, subprocess, tempfile, time, fcntl, termios, struct

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
BIN = os.path.join(ROOT, "target", "debug")

def own_tty():
    """Give the pty child its own controlling terminal so crossterm reads the
    pty size from /dev/tty instead of the test runner's terminal."""
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)

def strip(s):
    return re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]|\x1b[\(\)][A-Za-z0-9]|\x1b[=>]", "", s)

def read(fd, secs=0.5):
    out = ""; end = time.time() + secs
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try: d = os.read(fd, 65536)
            except OSError: break
            if not d: break
            out += d.decode("utf-8", "replace")
    return strip(out)

def launch(args, rows=40, cols=160):
    m, s = pty.openpty()
    fcntl.ioctl(s, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    env = dict(os.environ, TERM="xterm-256color")
    p = subprocess.Popen([os.path.join(BIN, "jobqtop")] + args, stdin=s, stdout=s, stderr=s, env=env,
                         close_fds=True, preexec_fn=own_tty)
    os.close(s)
    return m, p

def state(db, jid):
    out = subprocess.run([os.path.join(BIN, "jobqtop"), "--db", db, "list"], capture_output=True, text=True).stdout
    for line in out.splitlines():
        if line.startswith(jid):
            return line.split()[3]
    return ""

def main():
    td = tempfile.mkdtemp(prefix="jq-tui-conf-")
    db = os.path.join(td, "jobque.db")
    os.makedirs(os.path.join(td, "defs")); os.makedirs(os.path.join(td, "root"))
    subprocess.run([os.path.join(BIN, "jqinit"), "--db", db], check=True, capture_output=True)
    yml = os.path.join(td, "job.yaml")
    with open(yml, "w") as f:
        f.write("""apiVersion: jobque/v1
kind: Job
metadata: { name: tui-conf }
spec:
  class: batch
  steps: [{name: main, image: alpine, command: ["/bin/true"]}]
""")
    jid = subprocess.run([os.path.join(BIN, "jobqtop"), "--db", db, "submit", yml],
                         capture_output=True, text=True, check=True).stdout.strip().split()[-1]
    args = ["--db", db, "--socket", os.path.join(td, "sock"), "--allowed-root", os.path.join(td, "root"),
            "--catalog-dir", os.path.join(td, "defs"), "-d", "2"]

    # 1) F9 menu order
    m, p = launch(args)
    scr = read(m, 1.0)
    os.write(m, b"\x1b[20~")  # F9
    scr = read(m, 0.5)
    pos = [scr.find("4  Delete"), scr.find("5  Suspend"), scr.find("6  Resume"), scr.find("7  Terminate")]
    assert all(x >= 0 for x in pos) and pos == sorted(pos), ("F9 order", pos, scr[-1200:])
    os.write(m, b"\x1b"); read(m, 0.3); os.write(m, b"q")
    p.wait(timeout=5); os.close(m)
    print("PASS F9 menu order")

    # 2) readonly: F9 then 1 must not hold the job
    m, p = launch(args + ["--readonly"])
    read(m, 0.8)
    os.write(m, b"\x1b[20~1")
    read(m, 0.5)
    os.write(m, b"q")
    p.wait(timeout=5); os.close(m)
    assert state(db, jid) != "H", ("readonly mutated", state(db, jid))
    print("PASS readonly guards F9")

    # 3) -f quick submit on F10
    before = int(subprocess.run([os.path.join(BIN, "jobqtop"), "--db", db, "list"], capture_output=True, text=True).stdout.count("jobque.local"))
    m, p = launch(args + ["-f", yml])
    read(m, 0.8)
    os.write(m, b"\x1b[21~")  # F10
    scr = read(m, 0.6)
    os.write(m, b"q")
    p.wait(timeout=5); os.close(m)
    after = int(subprocess.run([os.path.join(BIN, "jobqtop"), "--db", db, "list"], capture_output=True, text=True).stdout.count("jobque.local"))
    assert after == before + 1, ("quick submit", before, after, scr[-800:])
    print("PASS -f quick submit on F10")

if __name__ == "__main__":
    main()
