#!/usr/bin/env python3
"""How long Claude Code waits for a hook of Kintsugi. This prints the table in docs/CLAUDE-CODE.md, in about a minute.

    cargo build --release && python3 tests/hook-speed.py [path of kin]

Every hook is a new process, as in Claude Code. The stores are temporary folders next to this repository, because /tmp may
be in memory, where an fsync costs nothing.
"""

import json
import os
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KIN = os.path.abspath(sys.argv[1]) if len(sys.argv) > 1 else os.path.join(ROOT, "target/release/kin")
ACTIONS = 100


class Session:
    def __init__(self, place):
        self.place = place
        self.actions = 0
        self.hook("SessionStart", source="startup")
        self.hook("UserPromptSubmit", prompt="measure")

    def hook(self, event, **more):
        """Runs one hook and returns the milliseconds that it took."""
        text = json.dumps({"session_id": "speed", "hook_event_name": event, "cwd": "/", **more}).encode()
        began = time.perf_counter()
        done = subprocess.run([KIN, "hook", "--key=speed", *self.place], input=text, stdout=subprocess.PIPE, check=True)
        took = (time.perf_counter() - began) * 1000
        if b"deny" in done.stdout or b"systemMessage" in done.stdout:
            sys.exit(f"The hook did not write its journal: {done.stdout.decode()}")
        return took

    def action(self, command):
        """The hooks before and after one command that does nothing."""
        self.actions += 1
        call = {"tool_name": "Bash", "tool_use_id": f"t{self.actions}", "tool_input": {"command": command}}
        before = self.hook("PreToolUse", **call)
        return before, self.hook("PostToolUse", **call, tool_response={"stdout": "ok", "stderr": ""})

    def measure(self, name):
        pairs = [self.action(f"send {n}") for n in range(ACTIONS)]
        harmless = [self.action("ls")[0] for _ in range(ACTIONS)]
        cells = [show(times) for times in (*zip(*pairs), harmless)]
        print(f"| {name} | {' | '.join(cells)} |", flush=True)


def show(times):
    return f"{statistics.median(times):.0f}, {sorted(times)[len(times) * 95 // 100]:.0f}"


def free_port():
    """The first of ten free ports in a row."""
    for first in range(27400, 32000, 10):
        try:
            for port in range(first, first + 10):
                with socket.socket() as s:
                    s.bind(("127.0.0.1", port))
            return first
        except OSError:
            pass
    sys.exit("There are no ten free ports in a row.")


def main():
    folder = tempfile.mkdtemp(prefix="hook-speed-", dir=os.path.dirname(ROOT))
    kin = lambda *args: subprocess.run([KIN, *args], check=True, stdout=subprocess.DEVNULL)
    companion, cluster = None, os.path.join(folder, "cluster")
    try:
        print("| Median, 95th percentile in ms | before an action | after it | a harmless command |")
        print("|---|---|---|---|")
        held = f"--data={folder}/held"
        # `kin run` has a `kin mcp` next to the session, which keeps the store open.
        companion = subprocess.Popen([KIN, "mcp", held], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        companion.stdin.write(b'{"id":1,"method":"tools/call","params":{"name":"jobs","arguments":{}}}\n')
        companion.stdin.flush()
        companion.stdout.readline()
        session = Session([held])
        session.measure("`kin run`, store in a folder")
        while session.actions < 500:
            session.action(f"send more {session.actions}")
        session.measure("the same after 300 actions")
        kin(f"--home={cluster}", "up", "--nodes=3", "--workers=1", f"--port={free_port()}")
        Session([f"--home={cluster}"]).measure("cluster of 3 on this machine")
        Session([f"--data={folder}/alone"]).measure("your own session, if no other process has the store open")
    finally:
        if companion:
            companion.kill()
        if os.path.exists(cluster):
            kin(f"--home={cluster}", "down")
        shutil.rmtree(folder)


if __name__ == "__main__":
    main()
