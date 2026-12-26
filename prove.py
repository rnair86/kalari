"""Drives the real kalari binary over stdio. Usage: prove.py <target-debug-dir>"""
import json, pathlib, sqlite3, subprocess, sys, tempfile, time
bin_dir = pathlib.Path(sys.argv[1]).resolve()
LONG = "very_long_tool_name_exceeding_forty_eight_characters_total"
ALLOW = 'version = 1\n[permissions]\ndefault = "allow"\n'
failed = 0

class Session:
    def __init__(self, config, gated=False):
        self.tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.dir = pathlib.Path(self.tmp.name)
        cmd = [str(bin_dir / "kalari.exe"), "serve", "--db", str(self.dir / "kalari.db")]
        subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=20)  # creates the schema
        db = sqlite3.connect(self.dir / "kalari.db")
        spec = {"command": str(bin_dir / "fake_mcp_server.exe"), "env": {"FAKE_MCP_SPAWN_MARKER": str(self.dir / "spawns"), "FAKE_MCP_INIT_GATE": str(self.dir / "gate")}}
        if not gated: self.open_gate()
        db.execute("INSERT INTO approved_servers (server_name,launch_hash,approved_command_json,status,approved_at) VALUES ('github','h',?,'approved',1)", [json.dumps(spec)])
        for t in ("echo", "get_secret", LONG):
            db.execute("INSERT INTO approved_tools (server_name,tool_name,canonical_hash,status,approved_at) VALUES ('github',?,'h','approved',1)", [t])
        db.commit(); db.close()
        if config is not None: self.config(config)
        self.p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf8")
        self.id = 0
        self.rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "proof", "version": "1"}})
        self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})
        print(f"kalari serve started, pid {self.p.pid}")
    def open_gate(self): (self.dir / "gate").touch()
    def config(self, text):
        (self.dir / "config.toml").write_text(text, encoding="utf8"); print("config.toml <-\n    " + text.strip().replace("\n", "\n    "))
    def write(self, m): self.p.stdin.write(json.dumps(m) + "\n"); self.p.stdin.flush()
    def rpc(self, method, params):
        self.id += 1; self.write({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        return json.loads(self.p.stdout.readline())
    def call(self, name, args):
        r = self.rpc("tools/call", {"name": name, "arguments": args}); print(f"tools/call {name} -> {json.dumps(r.get('error') or r['result'])}"); return r
    def spawns(self):
        f = self.dir / "spawns"; n = len(f.read_text().splitlines()) if f.exists() else 0; print(f"upstream spawns: {n}"); return n
    def close(self): self.p.stdin.close(); self.p.wait(15); self.tmp.cleanup()

def check(name, ok):
    global failed; failed += not ok; print(f"[{'PASS' if ok else 'FAIL'}] {name}\n")
code = lambda r: r.get("error", {}).get("data", {}).get("code")

print("== AC1: deny beats overlapping allow, no spawn")
s = Session('version = 1\n[permissions]\nrules = [\n  { match = "github__get_*", effect = "allow" },\n  { match = "*__get_secret", effect = "deny" },\n]')
r = s.call("github__get_secret", {}); check("AC1", code(r) == "ERR_TOOL_DENIED" and s.spawns() == 0); s.close()

print("== AC2: invalid config refused at startup")
for label, text, want in [("invalid effect", 'version = 1\n[permissions]\nrules = [{ match = "a__*", effect = "block" }]', "block"),
                          ("server name with __", 'version = 1\n[servers.a__b]\ncommand = "x"', "invalid server name 'a__b'")]:
    with tempfile.TemporaryDirectory() as d:
        (pathlib.Path(d) / "config.toml").write_text(text)
        p = subprocess.run([str(bin_dir / "kalari.exe"), "serve", "--db", d + "/kalari.db"], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=20)
        print(f"exit {p.returncode}: {p.stderr.strip().replace(d, '<dir>')}"); check(f"AC2 {label}", p.returncode != 0 and want in p.stderr)

print("== AC3: truncated tool blocked by its original name after a live edit")
s = Session(ALLOW); name = next(t["name"] for t in s.rpc("tools/list", {})["result"]["tools"] if "very_long" in t["name"]); print("original:", "github__" + LONG)
a = s.call(name, {"value": "ok"}); s.config(ALLOW + f'rules = [{{ match = "github__{LONG}", effect = "deny" }}]'); b = s.call(name, {"value": "ok"})
print("same pid still running:", s.p.pid, s.p.poll() is None)
check("AC3", "result" in a and code(b) == "ERR_TOOL_DENIED" and s.p.poll() is None); s.close()

print("== Extra: no config means ask, which fails closed until S4")
s = Session(None); r = s.call("github__echo", {"text": "x"}); check("ask fails closed", code(r) == "ERR_APPROVAL_REQUIRED" and s.spawns() == 0); s.close()

print("== Extra: config broken mid-session blocks calls, then recovers")
s = Session(ALLOW); s.config("version = 1\n[permissions"); a = s.call("github__echo", {"text": "x"}); s.config(ALLOW); b = s.call("github__echo", {"text": "hi"})
check("broken config fails closed", code(a) == "ERR_CONFIG_INVALID" and "result" in b); s.close()
print("== Extra: deny added while the upstream is still starting")
s = Session(ALLOW, gated=True); s.id += 1
s.write({"jsonrpc": "2.0", "id": s.id, "method": "tools/call", "params": {"name": "github__echo", "arguments": {"text": "x"}}})
deadline = time.time() + 10
while not (s.dir / "spawns").exists() and time.time() < deadline: time.sleep(0.01)
n = s.spawns(); print("call sent, upstream started but not initialized"); s.config(ALLOW.replace("allow", "deny")); s.open_gate()
r = json.loads(s.p.stdout.readline()); print("response ->", json.dumps(r)); check("deny during startup blocks", n == 1 and code(r) == "ERR_TOOL_DENIED"); s.close()
print("failures:", failed); sys.exit(bool(failed))
