#!/usr/bin/env python3
"""Regression: the TUI header must survive both wrap models.

Runs jobqtop in an 80x24 pty with a long job list and renders the captured
output twice:

  * eager   - a host that wraps as soon as the last column is written
              (legacy conhost/ConPTY renderers, some serial terminals)
  * delayed - VT100 delayed wrap (xterm, tmux, Windows Terminal)

The four header rows (global status, CPU/MEM/SLOTS, class gauges, class tabs)
must be present in both.  A full-width write on the bottom row scrolls an
eager host, which previously pushed the header off the screen: that is the
regression this test pins down.
"""
import fcntl
import os
import pty
import re
import select
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.path.join(REPO, "target", "debug")
COLS, ROWS = 80, 24

CSI = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])")


class Screen:
    def __init__(self, cols, rows, eager):
        self.cols, self.rows, self.eager = cols, rows, eager
        self.grid = [[" "] * cols for _ in range(rows)]
        self.x = self.y = 0
        self.pending = False

    def scroll(self):
        self.grid.pop(0)
        self.grid.append([" "] * self.cols)

    def lf(self):
        if self.y == self.rows - 1:
            self.scroll()
        else:
            self.y += 1
        self.pending = False

    def put(self, ch):
        if self.pending:
            self.x = 0
            self.lf()
        if ch == "\r":
            self.x = 0
            self.pending = False
            return
        if ch == "\n":
            self.lf()
            return
        if ch < " ":
            return
        self.grid[self.y][self.x] = ch
        if self.x == self.cols - 1:
            if self.eager:
                self.x = 0
                self.lf()
            else:
                self.pending = True
        else:
            self.x += 1

    def csi(self, params, final):
        nums = []
        for v in (params.split(";") if params else []):
            v = v.lstrip("?>!")
            nums.append(int(v) if v.isdigit() else None)
        if final in "Hf":
            row = (nums[0] if len(nums) > 0 and nums[0] else 1)
            col = (nums[1] if len(nums) > 1 and nums[1] else 1)
            self.y = min(row, self.rows) - 1
            self.x = min(col, self.cols) - 1
            self.pending = False
        elif final == "J" and (nums[0] if nums else 0) == 2:
            self.grid = [[" "] * self.cols for _ in range(self.rows)]
        elif final == "K":
            mode = nums[0] if nums and nums[0] is not None else 0
            row = self.grid[self.y]
            if mode == 0:
                for i in range(self.x, self.cols):
                    row[i] = " "
            elif mode == 2:
                for i in range(self.cols):
                    row[i] = " "

    def text(self):
        return ["".join(r) for r in self.grid]


def render(data, eager):
    s = Screen(COLS, ROWS, eager)
    txt = data.decode("utf-8", "replace")
    i = 0
    while i < len(txt):
        ch = txt[i]
        if ch == "\x1b":
            m = CSI.match(txt, i)
            if m:
                s.csi(m.group(1), m.group(2))
                i = m.end()
                continue
            if i + 1 < len(txt) and txt[i + 1] in "()":
                i += 3
                continue
            i += 2
            continue
        s.put(ch)
        i += 1
    return s.text()


def seed(db, n):
    subprocess.run([os.path.join(BIN, "jqinit"), "--db", db], check=True,
                   stdout=subprocess.DEVNULL)
    con = sqlite3.connect(db)
    now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    for i in range(1, n + 1):
        con.execute(
            "INSERT INTO jobs (job_id,seq,job_name,owner,owner_uid,class,priority,state,"
            "submitted_at,queued_at,updated_at,started_at,attempt,resources_cpu,"
            "retry_limit,steps,trigger) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (f"1.{i}.jobque.local", i, f"seed-job-{i}", "niwan", os.getuid(), "batch",
             0, "R", now, now, now, now, 1, 1, 0, "[]", "manual"))
    con.execute("INSERT OR REPLACE INTO meta(key,value) VALUES('daemon_status','running')")
    con.execute("INSERT OR REPLACE INTO meta(key,value) VALUES('daemon_heartbeat',?)", (now,))
    con.commit()
    con.close()


def own_tty():
    """Make the pty (fd 0 after Popen's dup) this child's controlling tty.

    crossterm's terminal::size() opens /dev/tty before falling back to stdout.
    Without a controlling tty of its own the child inherits the test runner's
    terminal and draws for that size instead of the pty size set below.
    """
    os.setsid()
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)


def run(db, workdir):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    env = dict(os.environ, TERM="xterm-256color")
    proc = subprocess.Popen(
        [os.path.join(BIN, "jobqtop"), "--db", db, "--socket", workdir + "/s.sock",
         "--allowed-root", workdir + "/root", "--catalog-dir", workdir + "/defs", "-d", "2"],
        stdin=slave, stdout=slave, stderr=slave, env=env, close_fds=True,
        preexec_fn=own_tty)
    os.close(slave)
    data = b""
    end = time.time() + 1.5
    while time.time() < end:
        r, _, _ = select.select([master], [], [], 0.1)
        if r:
            try:
                chunk = os.read(master, 65536)
            except OSError:
                break
            if not chunk:
                break
            data += chunk
    try:
        proc.kill()
        proc.wait(timeout=3)
    except Exception:
        pass
    os.close(master)
    return data


def check(screen, model):
    names = ["global status", "CPU/MEM/SLOTS", "class gauges", "class tabs"]
    prefixes = ["jobque ", "CPU[", "batch [", "[0]All"]
    errors = []
    for i, (name, prefix) in enumerate(zip(names, prefixes)):
        if not screen[i].startswith(prefix):
            errors.append(f"{model}: row {i} ({name}) = {screen[i].rstrip()!r}")
    return errors


def main():
    workdir = tempfile.mkdtemp(prefix="jq-header-")
    try:
        os.makedirs(os.path.join(workdir, "root"))
        os.makedirs(os.path.join(workdir, "defs"))
        db = os.path.join(workdir, "jobque.db")
        seed(db, 40)
        data = run(db, workdir)
        if not data:
            print("FAIL: jobqtop produced no output")
            return 1
        errors = []
        for eager in (True, False):
            model = "eager" if eager else "delayed"
            screen = render(data, eager)
            errors += check(screen, model)
            if errors:
                print(f"--- {model} screen (80x24, 40 jobs) ---")
                for n, line in enumerate(screen[:6]):
                    print(f"{n}|{line.rstrip()}")
        if errors:
            print("FAIL")
            for e in errors:
                print(" ", e)
            return 1
        print("TUI HEADER OK")
        return 0
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
