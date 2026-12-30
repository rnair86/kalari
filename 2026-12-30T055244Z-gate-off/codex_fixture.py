import os

def build(root, policy):
    base = root / "codex/trusted"
    home = base / "home"
    text = (home / "config.toml").read_text()
    if "model_providers" not in text:
        text = ('model = "mock-model"\nmodel_provider = "mock"\n\n'
                '[model_providers.mock]\nname = "mock"\nbase_url = "http://127.0.0.1:8765/v1"\n'
                'wire_api = "responses"\n\n') + text
        (home / "config.toml").write_text(text)
    cfg = base / "project dir/.codex/config.toml"
    line = 'default_tools_approval_mode = "approve"\n'
    body = cfg.read_text().replace(line, "")
    cfg.write_text(body + (line if os.environ.get("GATE_OFF") else ""))
    env = {**os.environ, "CODEX_HOME": str(home)}
    argv = [os.path.expandvars(r"%LOCALAPPDATA%\Programs\OpenAI\Codex\bin\codex.exe"), "-a", policy,
            "exec", "--sandbox", "read-only", "Call the probe tools"]
    return base / "project dir", env, argv, root / "logs/codex-trusted.log"
