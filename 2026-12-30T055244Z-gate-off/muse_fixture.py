import os

def build(root):
    base = root / "muse/typed-root"
    env = {**os.environ, "XDG_CONFIG_HOME": str(base / "xdg"), "XDG_DATA_HOME": str(base / "data"),
           "XDG_STATE_HOME": str(base / "statehome"), "META_API_KEY": "dummy"}
    argv = [os.path.expandvars(r"%LOCALAPPDATA%\Programs\muse\muse.cmd"), "exec", "--trust-workspace",
            "--base-url", "http://127.0.0.1:8765/v1", "--model", "muse-spark-1.1",
            "--no-foreign-personal-context", "--disable-reminders", "--max-model-steps", "4",
            "Call the probe tools"]
    if os.environ.get("GATE_OFF"):
        argv[2:2] = ["--approval-mode", "never", "--disable-approval"]
    return base / "project dir", env, argv, root / "logs/muse-typed-root.log"
