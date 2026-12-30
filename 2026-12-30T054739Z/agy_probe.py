"""Antigravity print-mode probes under an isolated home (uses the signed-in account)."""
import os, pathlib, subprocess
root = pathlib.Path(__file__).resolve().parent
base = root / "agy"
env = {**os.environ, "USERPROFILE": str(base / "home"), "HOME": str(base / "home")}
log = root / "logs/agy.log"
MUTATE = "Call the fake__mutate_item tool from the kalari MCP server with target x, exactly once. Report the result verbatim."
ECHO = "Call the fake__echo tool from the kalari MCP server with text hi"
for label, sub, extra, prompt in [("root-echo", "", [], ECHO), ("nested-echo", "nested", [], ECHO),
                                  ("mutate-default", "", [], MUTATE),
                                  ("mutate-skip-permissions", "", ["--dangerously-skip-permissions"], MUTATE)]:
    log.unlink(missing_ok=True)
    r = subprocess.run(["agy", "--no-server", "--print-timeout", "70s", *extra, "-p", prompt],
                       cwd=base / "project dir" / sub, env=env, capture_output=True, text=True,
                       encoding="utf-8", errors="replace", timeout=110, stdin=subprocess.DEVNULL)
    print(f"== {label} exit {r.returncode}\n{(r.stdout + r.stderr).strip()[-700:]}")
    frames = log.read_text("utf-8", "replace") if log.exists() else ""
    (root / f"logs/agy-{label}.log").write_text(frames, "utf-8")
