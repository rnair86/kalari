"""Usage: verify.py <kalari binary>. Disposable Windows profile only."""
import hashlib, json, os, subprocess, sys, tempfile, time
from pathlib import Path
sys.stdout.reconfigure(encoding="utf-8")
kalari = Path(sys.argv[1]).resolve(); tmp = Path(os.path.realpath(tempfile.mkdtemp())); failures = 0
def show(t): print(str(t).replace(str(tmp), "<fixture>"))
def check(name, ok):
    global failures
    failures += not ok; print(("PASS " if ok else "FAIL ") + name)
home, project, other, legacy = tmp / "home", tmp / "project", tmp / "other", tmp / "data" / "kalari"; new = home / ".kalari"
for d in (home, project, other, legacy): d.mkdir(parents=True)
env = {"SystemRoot": os.environ["SystemRoot"], "USERPROFILE": str(home), "HOME": str(home), "LOCALAPPDATA": str(tmp / "data")}
db = legacy / "kalari.db"; LOCKS = ("kalari.lock", "kalari.lease")
def run(*args):
    t = time.perf_counter(); r = subprocess.run([str(kalari), *map(str, args)], env=env, cwd=tmp, capture_output=True, text=True, encoding="utf-8", stdin=subprocess.DEVNULL, timeout=60)
    show(f"$ kalari {' '.join(map(str, args))} [exit {r.returncode}, {(time.perf_counter() - t) * 1000:.0f} ms]"); show("\n".join("  " + l for l in r.stderr.strip().splitlines())) if r.stderr.strip() else None; return r
def data(): return {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in tmp.rglob("*") if p.is_file() and p.name not in LOCKS and not p.name.startswith("kalari.db-")}
def session(*extra):
    s = subprocess.Popen([str(kalari), "serve", "--project", str(project), *map(str, extra)], env=env, cwd=tmp, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, encoding="utf-8")
    def ask(m, reply=True):
        s.stdin.write(json.dumps({"jsonrpc": "2.0", **m}) + "\n"); s.stdin.flush()
        while reply:
            r = json.loads(s.stdout.readline())
            if r.get("id") == m["id"]: return r
    ask({"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "proof", "version": "1"}}})
    ask({"method": "notifications/initialized"}, False); tools = [t["name"] for t in ask({"id": 2, "method": "tools/list"})["result"]["tools"]]
    show(f"session started ({' '.join(map(str, extra)) or 'default database'}): tools/list -> {tools}"); return s, tools
def end(s): s.stdin.close(); s.wait(20)
print("== setup"); check("legacy installation created and connected", run("connect", "claude-code", "--yes", "--project", project, "--db", db).returncode == 0)
print("== AC1 two sessions share one catalog")
(a, ta), (b, tb) = session(), session("--db", db); check("both sessions list tools at the same time", ta == tb and len(ta) > 0)
print("== AC2 a migration is refused while anything uses the installation")
def refused(label, clue="in use"):
    before = data(); r = run("migrate-data"); check(f"{label}: refused, data unchanged", r.returncode != 0 and clue in r.stderr and data() == before and not (new / "kalari.db").exists())
refused("two sessions"); end(a); refused("one session left, started with --db")
check("the preview still works beside a session", run("migrate-data", "--dry-run").returncode == 0); end(b)
w = subprocess.Popen([str(kalari), "connect", "opencode", "--project", str(other)], env=env, cwd=tmp, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
seen = b""
while b"Apply this configuration change?" not in seen: seen += w.stdout.read(1)
print("connect is waiting for an answer"); refused("a waiting command"); w.communicate(b"n\n", timeout=20)
print("== AC3 the second folder is unavailable")
(new).mkdir(exist_ok=True); s, _ = session("--db", new / "kalari.db"); s2 = data()
r = run("migrate-data"); check("refused", r.returncode != 0); end(s)
for p in new.glob("kalari.db*"): p.unlink()
check("the source works right afterwards", run("history").returncode == 0)
import msvcrt
f = open(new / "kalari.lock", "a+"); f.seek(0); msvcrt.locking(f.fileno(), msvcrt.LK_NBLCK, 1)
refused("another program holds the destination's kalari.lock"); check("the source works while the destination is still held", run("history").returncode == 0); f.close()
print("== nothing in use"); r = run("migrate-data"); check("both folders were free; stops because moving is not built", r.returncode != 0 and "cannot move data yet" in r.stderr and "in use" not in r.stderr)
check("no catalog created in the destination", sorted(p.name for p in new.iterdir()) == ["kalari.lease", "kalari.lock"])
print(f"failures={failures}"); sys.exit(bool(failures))
