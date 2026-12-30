"""Run each client's headless mode against the scripted mock model."""
import json, os, pathlib, subprocess, sys, time
import codex_fixture, muse_fixture

root = pathlib.Path(__file__).resolve().parent
server = subprocess.Popen([sys.executable, root / "mock_model.py"])
time.sleep(1)

def run(label, argv, cwd, env, log):
    (root / "logs/mock.log").unlink(missing_ok=True)
    log.unlink(missing_ok=True)
    try:
        r = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, encoding="utf-8",
                           errors="replace", timeout=90, stdin=subprocess.DEVNULL)
        status = f"exit {r.returncode}"
    except subprocess.TimeoutExpired:
        r, status = None, "TIMEOUT 90s"
    print(f"== {label}: {status}")
    mock = root / "logs/mock.log"
    if os.environ.get("GATE_OFF"):
        print("  client approval gate: OFF")
    for line in (mock.read_text("utf-8").splitlines()[-1:] if mock.exists() else ["no model request"]):
        print("  model saw:", line[:900])
    if log.exists():
        for l in log.read_text("utf-8", "replace").splitlines():
            if "elicit" in l or "input_required" in l or '"tools/call"' in l:
                print("  ", l[:300])
    if r and not mock.exists():
        print(r.stderr[-800:])

try:
    target = sys.argv[1]
    if target == "muse":
        project, env, argv, log = muse_fixture.build(root)
        run("muse exec on-request", argv, project, env, log)
    else:
        for policy in ("on-request", "never"):
            project, env, argv, log = codex_fixture.build(root, policy)
            run(f"codex exec {policy}", argv, project, env, log)
finally:
    server.kill()
