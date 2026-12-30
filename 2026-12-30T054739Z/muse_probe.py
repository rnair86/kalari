"""Probe Muse Code project .mcp.json discovery with the offline echo provider."""
import json, os, pathlib, subprocess, sys

root = pathlib.Path(__file__).resolve().parent
muse = os.path.expandvars(r"%LOCALAPPDATA%\Programs\muse\muse.cmd")

def run(name, typed, cwd_sub="", trust=True):
    base = root / "muse" / name
    project, xdg = base / "project dir", base / "xdg"
    (project / "nested").mkdir(parents=True, exist_ok=True)
    (xdg / "muse").mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-q", str(project)], check=True)
    log = root / "logs" / f"muse-{name}.log"
    log.unlink(missing_ok=True)
    entry = {"command": sys.executable.replace("\\", "/"), "args": [str(a).replace("\\", "/") for a in (
        root / "tee.py", log, root / "bin/kalari.exe", "serve", "--project", project, "--db", root / "state/kalari.db")]}
    if typed:
        entry = {"type": "stdio", **entry}
    (project / ".mcp.json").write_text(json.dumps({"mcpServers": {"kalari": entry}}, indent=2))
    env = {**os.environ, "XDG_CONFIG_HOME": str(xdg), "XDG_DATA_HOME": str(base / "data"),
           "XDG_STATE_HOME": str(base / "statehome")}
    def sh(*args):
        r = subprocess.run([muse, *args], cwd=project / cwd_sub, env=env, capture_output=True,
                           text=True, encoding="utf-8", errors="replace", timeout=90, stdin=subprocess.DEVNULL)
        return r.returncode, r.stdout, r.stderr
    print(f"== {name} type={typed} cwd={cwd_sub or '.'} trust_flag={trust}")
    print(" list:", sh("mcp", "list", "--json")[1].strip()[:700])
    extra = ["--trust-workspace"] if trust else []
    code, out, err = sh("exec", "--provider", "echo", "--json", *extra, "hello")
    print(" exec exit", code, "| stderr:", err.strip()[:500])
    print(" mcp events:", [l[:250] for l in out.splitlines() if "mcp" in l.lower()][:4])
    frames = log.read_text("utf-8", "replace").splitlines() if log.exists() else []
    print(" frames:", len(frames))
    for l in frames[:8]:
        print("   ", l[:420])

run("typed-root", True)
run("untyped-root", False)
run("typed-nested", True, "nested")
run("untyped-nested", False, "nested")
run("untrusted", True, "", False)
