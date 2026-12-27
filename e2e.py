"""End-to-end proof: real kalari binary, real Windows Credential Manager, fake upstream."""
import json, os, pathlib, sqlite3, subprocess, sys, tempfile

kalari, fake, out = sys.argv[1], sys.argv[2], pathlib.Path(sys.argv[3])
CANARY = "kalari-proof-canary-5d81c4"
TARGET = "kalari-proof/API_KEY.kalari"


def run(name, extra_env, calls, account="kalari-proof/API_KEY"):
    work = pathlib.Path(tempfile.mkdtemp())
    db = work / "kalari.db"
    env = dict(os.environ, PROOF_UNRELATED_PARENT="parent-only")
    subprocess.run([kalari, "serve", "--db", db], input=b"", capture_output=True, env=env, timeout=30)
    (work / "config.toml").write_text('version = 1\n[permissions]\ndefault = "allow"\n')
    spec = {"command": fake, "args": [], "env": dict(
        API_KEY=f"keychain:{account}", FAKE_MCP_SPAWN_MARKER=str(work / "spawns.log"), **extra_env)}
    con = sqlite3.connect(db)
    con.execute("INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at) "
                "VALUES ('demo','h',?,'approved',1)", [json.dumps(spec)])
    for tool in ("get_env", "leak"):
        con.execute("INSERT INTO approved_tools (server_name, tool_name, canonical_hash, status, approved_at) "
                    "VALUES ('demo',?,'h','approved',1)", [tool])
    con.commit()
    con.close()

    proc = subprocess.Popen([kalari, "serve", "--db", db], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True, encoding="utf-8")

    def send(msg):
        proc.stdin.write(json.dumps(msg) + "\n")
        proc.stdin.flush()

    send({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "proof", "version": "0"}}})
    proc.stdout.readline()
    send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    replies = []
    for i, (tool, args) in enumerate(calls, 1):
        send({"jsonrpc": "2.0", "id": i, "method": "tools/call",
              "params": {"name": f"demo__{tool}", "arguments": args}})
        replies.append(proc.stdout.readline().strip())
    proc.stdin.close()
    stderr = proc.stderr.read()
    proc.wait(timeout=30)
    spawns = (work / "spawns.log").read_text().count("spawn") if (work / "spawns.log").exists() else 0
    stored = db.read_bytes().count(CANARY.encode()) + (work / "config.toml").read_text().count(CANARY)
    log = "\n".join([f"# {name}", "## agent replies", *replies, "## kalari stderr", stderr.strip(),
                     "## counts", f"upstream spawns: {spawns}",
                     f"canary in replies: {''.join(replies).count(CANARY)}",
                     f"canary in kalari stderr: {stderr.count(CANARY)}",
                     f"canary in kalari.db + config.toml: {stored}", ""])
    (out / f"{name}.log").write_text(log, encoding="utf-8")
    print(log)


subprocess.run(["cmdkey", f"/generic:{TARGET}", "/user:kalari-proof/API_KEY", f"/pass:{CANARY}"],
               check=True, capture_output=True)
try:
    run("ac1-injection", {}, [("get_env", {"key": "API_KEY"}), ("get_env", {"key": "PROOF_UNRELATED_PARENT"})])
    run("ac2-missing-secret", {}, [("get_env", {"key": "API_KEY"})], account="kalari-proof/NOT_STORED")
    run("ac3-startup-failure", {"FAKE_MCP_FAIL_INIT": "1"}, [("get_env", {"key": "API_KEY"})])
    run("ac3-error-and-crash", {}, [("leak", {"mode": "error"}), ("leak", {"mode": "result"}), ("leak", {"mode": "crash"})])
finally:
    subprocess.run(["cmdkey", f"/delete:{TARGET}"], check=True, capture_output=True)
