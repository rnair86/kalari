"""Drive the built kalari binary against anthropics/skills with a disposable database."""
import json, os, re, sqlite3, subprocess, sys

exe, run = sys.argv[1], sys.argv[2]
data = os.path.join(run, "data"); os.makedirs(data, exist_ok=True)
db = os.path.join(data, "kalari.db")
env = dict(os.environ, PATH="")  # no npx, git or shell reachable through PATH

def cli(*args, stdin=""):
    p = subprocess.run([exe, *args, "--db", db], input=stdin, capture_output=True,
                       text=True, encoding="utf-8", env=env, timeout=300)
    out = re.sub(r"^--- (?!end of)(.+?) ---$.*?^--- end of \1 ---$", r"--- \1 --- [body omitted from proof]",
                 p.stdout, flags=re.M | re.S)
    if len(out) > 6000:
        out = out[:3000] + "\n[... omitted from proof ...]\n" + out[-1500:]
    print(f"$ kalari {' '.join(args)}\n{out}{p.stderr}[exit {p.returncode}]\n")

def serve(calls):
    p = subprocess.Popen([exe, "serve", "--db", db, "--project", data], stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, env=env, text=True, encoding="utf-8")
    def send(m):
        p.stdin.write(json.dumps(m) + "\n"); p.stdin.flush()
    send({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-11-25",
          "capabilities": {}, "clientInfo": {"name": "proof", "version": "1"}}})
    p.stdout.readline()
    send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    for i, (method, params) in enumerate(calls, 1):
        send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
        r = json.loads(p.stdout.readline())
        if method == "tools/list":
            d = r["result"]["tools"][-1]["description"]
            print(f"tools/list load_skill description ({len(d)} chars): {d}")
        elif "error" in r:
            print(f"load_skill {params['arguments']} -> error: {r['error']['message']}")
        else:
            text = "".join(c["text"] for c in r["result"]["content"])
            print(f"load_skill {params['arguments']} -> {len(text)} chars; first 3 lines: {text.splitlines()[:3]}")
    p.stdin.close(); p.wait(timeout=30); print()

def load(**a):
    return ("tools/call", {"name": "load_skill", "arguments": a})

def rows(sql):
    print(sql, "->", sqlite3.connect(db).execute(sql).fetchall(), "\n")

print("### AC1 install from pasted npx command, then load")
cli("add", "npx skills add anthropics/skills --skill pdf -y", stdin="y\n")
rows("select skill_name, source_repo, source_path, active_commit from installed_skills")
serve([("tools/list", {}), load(name="pdf"), load(name="pdf", file="../../kalari.db")])
rows("select event_kind, capability_name, decision, outcome from activity_events")

print("### AC2 invalid input")
cli("add", "npx evil-pkg")
cli("add", "npx skills add anthropics/skills --skill pdf; echo pwned")

print("### collision")
cli("add", "anthropics/skills", "--skill", "pdf", "--yes")

print("### AC3 update A -> B, then rollback")
old = "4e6907a33c3c0c9ce7c1836980546aaba78a34b5"
cli("add", f"https://github.com/anthropics/skills/tree/{old}/skills/pdf", "--as", "pdf-old", "--yes")
# Disposable-state edit: drop the '#<sha>' pin so 'update' can move to the default branch.
c = sqlite3.connect(db); c.execute("update installed_skills set source_repo='anthropics/skills' where skill_name='pdf-old'"); c.commit(); c.close()
serve([load(name="pdf-old")])
cli("skill", "update", "pdf-old", stdin="y\n")
rows("select active_commit, active_digest from installed_skills where skill_name='pdf-old'")
serve([load(name="pdf-old")])
cli("skill", "rollback", "pdf-old")
rows("select active_commit, active_digest from installed_skills where skill_name='pdf-old'")
serve([load(name="pdf-old")])
cli("skill", "list")
