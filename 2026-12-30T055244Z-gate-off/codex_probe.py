"""Drive `codex app-server` against isolated fixtures without a model or auth."""
import json, os, pathlib, queue, subprocess, sys, threading

root = pathlib.Path(__file__).resolve().parent
codex = os.path.expandvars(r"%LOCALAPPDATA%\Programs\OpenAI\Codex\bin\codex.exe")

def toml(s):
    return json.dumps(str(s).replace("\\", "/"))

def fixture(name, trusted):
    base = root / "codex" / name
    project, home = base / "project dir", base / "home"
    (project / ".codex").mkdir(parents=True, exist_ok=True)
    (project / "nested").mkdir(exist_ok=True)
    home.mkdir(exist_ok=True)
    subprocess.run(["git", "init", "-q", str(project)], check=True)
    log = root / "logs" / f"codex-{name}.log"
    log.unlink(missing_ok=True)
    args = [root / "tee.py", log, root / "bin/kalari.exe", "serve", "--project", project,
            "--db", root / "state/kalari.db"]
    (project / ".codex/config.toml").write_text(
        f"[mcp_servers.kalari]\ncommand = {toml(sys.executable)}\nargs = [{', '.join(map(toml, args))}]\n")
    user = ""
    if trusted:
        user = f"[projects.{toml(project).replace('/', chr(92)*2)}]\ntrust_level = \"trusted\"\n"
    (home / "config.toml").write_text(user)
    return project, home

def run(name, trusted, cwd_sub, decisions):
    project, home = fixture(name, trusted)
    env = {**os.environ, "CODEX_HOME": str(home)}
    p = subprocess.Popen([codex, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.DEVNULL, env=env, cwd=project, text=True, encoding="utf-8")
    inbox = queue.Queue()
    threading.Thread(target=lambda: [inbox.put(json.loads(l)) for l in p.stdout], daemon=True).start()
    seq, pending = [0], []

    def send(msg):
        p.stdin.write(json.dumps(msg) + "\n"); p.stdin.flush()

    def request(method, params):
        seq[0] += 1
        send({"id": seq[0], "method": method, "params": params})
        while True:
            m = inbox.get(timeout=60)
            if m.get("method") == "mcpServer/elicitation/request":
                reply = pending.pop(0)
                print("  elicitation:", json.dumps(m["params"])[:600])
                print("  reply:", reply)
                send({"id": m["id"], "result": reply})
            elif m.get("id") == seq[0] and "method" not in m:
                return m

    print(f"== {name} trusted={trusted} cwd={cwd_sub or '.'}")
    request("initialize", {"clientInfo": {"name": "probe", "version": "0"}})
    send({"method": "initialized"})
    t = request("thread/start", {"cwd": str(project / cwd_sub), "approvalPolicy": "on-request"})
    if "error" in t:
        print(" thread error", t["error"]); p.kill(); return
    tid = t["result"]["thread"]["id"]
    s = request("mcpServerStatus/list", {"threadId": tid})
    print(" servers:", {d["name"]: sorted(d["tools"]) for d in s["result"]["data"]} if "result" in s else s["error"])
    calls = [("fake__echo", {"text": "hi"}, None)] + [("fake__mutate_item", {}, d) for d in decisions]
    for tool, arguments, reply in calls:
        if reply: pending.append(reply)
        r = request("mcpServer/tool/call", {"threadId": tid, "server": "kalari", "tool": tool, "arguments": arguments})
        print(f" call {tool}:", json.dumps(r.get("result") or r.get("error"))[:400])
        pending.clear()
    p.kill()

run("trusted", True, "", [
    {"action": "accept", "content": {"decision": "approve"}},
    {"action": "accept", "content": {"decision": "deny"}},
    {"action": "decline"},
    {"action": "cancel"}])
run("untrusted", False, "", [])
run("nested", True, "nested", [])
