"""Drive the built kalari binary end to end. Usage: prove.py <repo> <run-dir>"""

import json
import os
import pathlib
import sqlite3
import subprocess
import sys

repo, run = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
kalari = str(repo / "target/debug/kalari.exe")
fake = str(repo / "target/debug/fake_mcp_server.exe")
state = run / "state"
state.mkdir(parents=True)
db = state / "kalari.db"
config = state / "config.toml"
ENV_CANARY = "canary-env-7f3a91"
ARG_CANARY = "canary-arg-c25e08"
results = []


def record(name, ok, log):
    (run / f"{name}-{'pass' if ok else 'fail'}.log").write_text(log, encoding="utf-8")
    results.append((name, ok))
    print(("PASS" if ok else "FAIL"), name)


def scrub(text):
    return text.replace(ENV_CANARY, "<ENV_CANARY>").replace(ARG_CANARY, "<ARG_CANARY>")


def add(args, answers=""):
    done = subprocess.run(
        [kalari, "add", *args, "--db", str(db)],
        input=answers, capture_output=True, text=True, timeout=90,
    )
    leaked = any(c in done.stdout + done.stderr for c in (ENV_CANARY, ARG_CANARY))
    log = f"$ kalari add {' '.join(args)}\nstdin: {answers!r}\nexit: {done.returncode}\n" \
          f"canary in output: {leaked}\n--- stdout\n{done.stdout}--- stderr\n{done.stderr}"
    return done, leaked, scrub(log)


def keychain():
    out = subprocess.run(["cmdkey", "/list"], capture_output=True, text=True).stdout
    return sorted(l.split("target=")[-1].strip() for l in out.splitlines() if "s8proof" in l and l.strip().endswith(".kalari"))


def query(sql):
    with sqlite3.connect(db) as conn:
        return conn.execute(sql).fetchall()


config.write_text(
    "# hand-written comment\nversion = 1\n\n[permissions]\nrules = [\n"
    '  { match = "other__*", effect = "deny" }, # keep me\n]\n',
    encoding="utf-8",
)
source = run / "servers.json"
source.write_text(json.dumps({"mcpServers": {"s8proof": {
    "command": fake,
    "args": [f"--token={ARG_CANARY}"],
    "env": {"API_KEY": ENV_CANARY, "FAKE_MCP_INCLUDE_TEST_TOOLS": "1"},
}}}), encoding="utf-8")

try:
    assert keychain() == [], "s8proof keychain entries already exist; not touching them"

    done, leaked, log = add([str(source)], "y\ny\n")
    text = config.read_text(encoding="utf-8")
    servers = query("select server_name, status, approved_command_json from approved_servers")
    tools = query("select tool_name, status from approved_tools")
    entries = keychain()
    plain = [c for c in (ENV_CANARY, ARG_CANARY)
             for f in state.iterdir() if f.is_file() and c.encode() in f.read_bytes()]
    ok = (done.returncode == 0 and not leaked and not plain
          and "keychain:s8proof/API_KEY" in text and "keychain:s8proof/TOKEN" in text
          and "# hand-written comment" in text and "# keep me" in text
          and len(entries) == 2 and len(servers) == 1 and len(tools) > 2)
    record("happy-path", ok, f"{log}\n--- config.toml\n{scrub(text)}\n--- approved_servers\n{servers}"
           f"\n--- approved_tools\n{tools}\n--- keychain targets\n{entries}"
           f"\n--- plaintext canaries in state files: {len(plain)}\n")

    before = config.read_bytes()
    done, _, log = add([str(source)])
    ok = done.returncode != 0 and "--as <alias>" in done.stderr and config.read_bytes() == before
    record("duplicate-name", ok, log)

    done, leaked, log = add([str(source), "--as", "s8proof-two", "--yes"])
    ok = done.returncode == 0 and not leaked and "[servers.s8proof-two]" in config.read_text("utf-8")
    record("alias", ok, f"{log}\n--- keychain targets\n{keychain()}\n")

    npx = json.dumps({"command": "npx", "args": ["-y", "example-mcp", f"--token={ARG_CANARY}"]})
    before, held = config.read_bytes(), keychain()
    done, leaked, log = add([npx, "--as", "s8proof-npx"], "n\n")
    ok = (done.returncode != 0 and not leaked and "unpinned" in done.stdout
          and "keychain:s8proof-npx/TOKEN" in done.stdout
          and config.read_bytes() == before and keychain() == held)
    record("unpinned-npx-declined", ok, scrub(log))

    done, leaked, log = add([str(source), "--as", "s8proof-no"], "y\nn\n")
    ok = (done.returncode != 0 and not leaked and config.read_bytes() == before
          and keychain() == held)
    record("rules-declined-cleans-up", ok, f"{log}\n--- keychain targets\n{keychain()}\n")

    # serve: an allowed call reaches the server, and it receives the real secret.
    text = config.read_text("utf-8").replace(
        "rules = [", 'rules = [\n  { match = "s8proof__get_env", effect = "allow" },', 1)
    text = text.replace('{ match = "s8proof__get_env", effect = "ask" },', "")
    config.write_text(text, encoding="utf-8")
    messages = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "proof", "version": "1"}}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
         "params": {"name": "s8proof__echo", "arguments": {"text": "hello"}}},
        {"jsonrpc": "2.0", "id": 3, "method": "tools/call",
         "params": {"name": "s8proof__get_env", "arguments": {"key": "API_KEY"}}},
        {"jsonrpc": "2.0", "id": 4, "method": "tools/call",
         "params": {"name": "s8proof__mutate_item", "arguments": {"target": "x"}}},
    ]
    serve = subprocess.Popen([kalari, "serve", "--db", str(db)], stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    replies = []
    for message in messages:
        serve.stdin.write(json.dumps(message) + "\n")
        serve.stdin.flush()
        if "id" in message:
            replies.append(serve.stdout.readline())
    serve.stdin.close()
    serve.wait(timeout=30)
    ok = ("hello" in replies[1] and ENV_CANARY in replies[2]
          and "ERR_APPROVAL_REQUIRED" in replies[3])
    record("serve-uses-onboarded-server", ok, scrub("".join(replies)))
finally:
    for target in keychain():
        subprocess.run(["cmdkey", f"/delete:{target}"], capture_output=True)
    print("keychain entries left:", keychain())
    print(f"{sum(ok for _, ok in results)}/{len(results)} passed")
