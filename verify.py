"""Usage: verify.py <kalari binary> <fake_mcp_server binary>. Disposable Windows profile only."""
import hashlib, json, os, shutil, subprocess, sys, tempfile
from pathlib import Path
sys.stdout.reconfigure(encoding="utf-8")
kalari, fake = (Path(a).resolve() for a in sys.argv[1:3])
tmp = Path(os.path.realpath(tempfile.mkdtemp())); failures = 0
def show(t): print(str(t).replace(str(tmp).replace("\\", "\\\\"), "<fixture>").replace(str(tmp), "<fixture>"))
def check(name, ok):
    global failures
    failures += not ok; print(("PASS " if ok else "FAIL ") + name)
home, project, legacy = tmp / "home", tmp / "Démo project", tmp / "data" / "kalari"; new = home / ".kalari"
home.mkdir(); project.mkdir(); legacy.mkdir(parents=True)
base = {"SystemRoot": os.environ["SystemRoot"], "USERPROFILE": str(home), "HOME": str(home)}
env = {**base, "LOCALAPPDATA": str(tmp / "data")}
def run(*args, env=env):
    r = subprocess.run([str(kalari), *map(str, args)], env=env, cwd=tmp, capture_output=True, text=True, encoding="utf-8", stdin=subprocess.DEVNULL)
    show(f"$ kalari {' '.join(map(str, args))} [exit {r.returncode}]"); return r
def digest(p):
    try: return hashlib.sha256(p.read_bytes()).hexdigest()
    except PermissionError: return "locked by a running session"
def tree(): return {str(p): (p.stat().st_mtime_ns, digest(p) if p.is_file() else "dir") for p in tmp.rglob("*")}
def preview(*args, env=env, echo=True):
    before = tree(); r = run("migrate-data", "--dry-run", *args, env=env)
    if echo: show((r.stdout + r.stderr).rstrip())
    check("no path, timestamp or content changed", tree() == before); return r
print("== setup: a legacy installation, built with ordinary commands")
upstream = tmp / fake.name; shutil.copy(fake, upstream)
spec = tmp / "server.json"; spec.write_text(json.dumps({"mcpServers": {"demo": {"command": str(upstream), "args": []}}}))
(project / ".mcp.json").write_text('{"mcpServers":{"old":{"command":"old-server"}}}')
db = legacy / "kalari.db"
for args in (("add", spec, "--yes", "--db", db), ("connect", "claude-code", "--yes", "--project", project), ("connect", "opencode", "--yes", "--project", project)):
    r = run(*args); r.returncode and show(r.stdout + r.stderr); check("setup step", r.returncode == 0)
upstream.unlink()  # a preview that tried to start it would fail
print("== AC1 known legacy installation")
r = preview(); out = r.stdout
check("exit 0, no blockers", r.returncode == 0 and "Blockers: none" in out)
backup = next((legacy / "backups").iterdir())
for p in (db, new / "kalari.db", legacy / "config.toml", legacy / "managed-configs.json", backup, project / ".mcp.json", project / "opencode.json"):
    check(f"listed: {p.name}", f"'{p}'" in out)
check("both routes ready", out.count("  ready  ") == 2 and "mcpServers.kalari" in out and "mcp.servers.kalari" in out)
check("counts match the catalog", "1 server (0 held)" in out)
print("== AC1 while a session is running")
s = subprocess.Popen([str(kalari), "serve", "--project", str(project)], env=env, cwd=tmp, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, encoding="utf-8")
def ask(m, reply=True):
    s.stdin.write(json.dumps({"jsonrpc": "2.0", **m}) + "\n"); s.stdin.flush()
    while reply:
        if json.loads(s.stdout.readline()).get("id") == m["id"]: return
ask({"id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "proof", "version": "1"}}})
ask({"method": "notifications/initialized"}, False); ask({"id": 2, "method": "tools/list", "params": {}})
show("session files: " + ", ".join(sorted(p.name for p in legacy.glob("kalari.db*"))))
r = preview(echo=False); check("preview succeeds beside a live session", r.returncode == 0)
check("same files, routes and counts listed as when stopped", r.stdout == out)
s.stdin.close(); s.wait(20)
print("== AC2 relative source, overlapping destination")
r = preview("--from", "data/kalari/kalari.db"); check("relative path refused and named", r.returncode != 0 and "data/kalari/kalari.db" in r.stderr)
above = home / "kalari.db"; shutil.copy(db, above)
r = preview("--from", above); check("overlap refused, both folders named", r.returncode != 0 and f"'{home}'" in r.stderr and f"'{new}'" in r.stderr)
above.unlink()
print("== AC3 no legacy location in the environment")
r = preview(env=base); check("without --from: refused with advice", r.returncode != 0 and "--from" in r.stderr)
r = preview("--from", db, env=base, echo=False); check("with --from: inventory succeeds", r.returncode == 0 and out == r.stdout)
print("== a changed agent entry blocks the move")
cfg = project / ".mcp.json"; j = json.loads(cfg.read_text(encoding="utf-8")); j["mcpServers"]["kalari"]["env"] = {"TOKEN": "canary-51d0e7"}; cfg.write_text(json.dumps(j), encoding="utf-8")
r = preview(); check("blocked, nonzero, secret not printed", r.returncode != 0 and "  blocked  claude-code" in r.stdout and "canary" not in r.stdout + r.stderr)
check("destination never created", not new.exists())
print(f"failures={failures}"); sys.exit(bool(failures))
