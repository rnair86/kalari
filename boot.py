"""Usage: boot.py <old kalari> <new kalari>. Alternates launches and times initialize."""
import json, os, statistics as st, subprocess, sys, tempfile, time
from pathlib import Path
d = Path(tempfile.mkdtemp()); env = {"SystemRoot": os.environ["SystemRoot"]}
m = json.dumps({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}) + "\n"
l = '{"jsonrpc":"2.0","method":"notifications/initialized"}\n{"jsonrpc":"2.0","id":2,"method":"tools/list"}\n'
def boot(exe, db):
    t = time.perf_counter(); p = subprocess.Popen([exe, "serve", "--project", str(d), "--db", str(db)], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    p.stdin.write(m); p.stdin.flush(); p.stdout.readline(); p.stdin.write(l); p.stdin.flush(); p.stdout.readline(); t = (time.perf_counter() - t) * 1000
    p.stdin.close(); p.wait(); return t
r = {"old": [], "new": []}
for i in range(43):
    for n, exe in zip(("old", "new"), sys.argv[1:3]):
        (d / n).mkdir(exist_ok=True); x = boot(exe, d / n / "kalari.db")
        if i >= 3: r[n].append(x)
for n, x in r.items(): print(f"{n}: median {st.median(x):.1f} ms, slowest {max(x):.1f} ms, {len(x)} launches")
