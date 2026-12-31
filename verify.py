"""Usage: verify.py <kalari binary> <fake_mcp_server binary>. Disposable Windows profile only."""
import json, os, shutil, subprocess, sys, tempfile
from pathlib import Path
sys.stdout.reconfigure(encoding="utf-8")
kalari, fake = (Path(a).resolve() for a in sys.argv[1:3])
tmp = Path(tempfile.mkdtemp()).resolve()
failures = 0
def show(text): print(str(text).replace(json.dumps(str(tmp))[1:-1], "<fixture>").replace(str(tmp), "<fixture>").replace(str(kalari), "<kalari>").replace(json.dumps(str(kalari))[1:-1], "<kalari>"))
def check(name, ok):
    global failures
    failures += not ok
    print(("PASS " if ok else "FAIL ") + name)
# Nothing but what Windows itself needs: no profile, home, app-data, XDG or KALARI_* variables.
env = {k: os.environ[k] for k in ("SystemRoot",) if k in os.environ}
show(f"environment passed to every process: {sorted(env)}")
def run(*args):
    r = subprocess.run([str(kalari), *map(str, args)], env=env, cwd=tmp, capture_output=True, text=True, encoding="utf-8", stdin=subprocess.DEVNULL)
    show(f"$ kalari {' '.join(map(str, args))} [exit {r.returncode}]"); return r
for agent, file in (("claude-code", ".mcp.json"), ("opencode", "opencode.json")):
    print(f"== {agent}")
    root = tmp / agent / "Kalari démo 日本語"; project = root / "my pröject"; db = root / "data dir" / "kalari.db"
    elsewhere = tmp / agent / "elsewhere"; project.mkdir(parents=True); elsewhere.mkdir()
    upstream = tmp / agent / fake.name; shutil.copy(fake, upstream)
    spec = tmp / agent / "server.json"; spec.write_text(json.dumps({"mcpServers": {"demo": {"command": str(upstream), "args": []}}}), encoding="utf-8")
    r = run("add", spec, "--yes", "--db", db); check("server added", r.returncode == 0) or None
    if r.returncode: show(r.stdout + r.stderr)
    r = run("connect", agent, "--yes", "--project", project, "--db", db); check("agent connected", r.returncode == 0)
    if r.returncode: show(r.stdout + r.stderr)
    config = json.loads((project / file).read_text(encoding="utf-8"))
    entry = config["mcpServers"]["kalari"] if agent == "claude-code" else config["mcp"]["servers"]["kalari"]
    argv = [entry["command"], *entry["args"]] if agent == "claude-code" else entry["command"]
    show("generated: " + json.dumps(argv, ensure_ascii=False))
    check("separate absolute arguments", argv[1:] == ["serve", "--project", str(project), "--db", str(db)] and Path(argv[0]).is_absolute())
    upstream.unlink()  # listing cannot rely on starting it
    p = subprocess.Popen(argv, env=env, cwd=elsewhere, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8")
    msgs = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "proof", "version": "1"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"}, {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}]
    tools = None
    for m in msgs:
        p.stdin.write(json.dumps(m) + "\n"); p.stdin.flush()
        while "id" in m:
            reply = json.loads(p.stdout.readline())
            if reply.get("id") == m["id"]:
                if m["id"] == 2: tools = [t["name"] for t in reply["result"]["tools"]]
                break
    _, err = p.communicate(timeout=20)
    show(f"tools/list: {tools}"); show(f"serve stderr: {err.strip() or '(empty)'}")
    check("seeded tools listed with the upstream executable deleted", any(t.startswith("demo__") for t in tools))
    check("nothing written to the working directory", not list(elsewhere.iterdir()))
    r = run("doctor", "--project", project, "--db", db); check("unedited entry passes the audit", "Bypass check: ok" in r.stdout)
    path = project / file; path.write_text(path.read_text(encoding="utf-8").replace("kalari.db", "other.db"), encoding="utf-8")
    r = run("doctor", "--project", project, "--db", db); show("\n".join(l for l in r.stdout.splitlines() if l.startswith(("Bypass", "Database mismatch"))))
    check("changed database flagged as a bypass", r.returncode != 0 and "Bypass: bypassing direct MCP server 'kalari'" in r.stdout)
print("== path that is not valid Unicode")
bad = tmp / "bad-\ud800" / "kalari.db"; proj = tmp / "plain"; proj.mkdir()
r = subprocess.run([str(kalari), "connect", "claude-code", "--yes", "--project", str(proj), "--db", str(bad)], env=env, cwd=tmp, capture_output=True, text=True, encoding="utf-8")
show(f"[exit {r.returncode}] {r.stderr.strip()}")
check("refused before writing a config", r.returncode != 0 and "not valid Unicode" in r.stderr and not list(proj.iterdir()))
print(f"failures={failures}"); sys.exit(bool(failures))
