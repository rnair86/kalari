"""Open the Muse TUI on the trusted fixture against the mock model."""
import pathlib, subprocess, sys
import muse_fixture

root = pathlib.Path(__file__).resolve().parent
project, env, argv, log = muse_fixture.build(root)
log.unlink(missing_ok=True)
server = subprocess.Popen([sys.executable, root / "mock_model.py"], env={**env, "FLAT": "1"})
try:
    subprocess.run([argv[0], "--trust-workspace", "--base-url", "http://127.0.0.1:8765/v1",
                    "--model", "muse-spark-1.1"], cwd=project, env=env)
finally:
    server.kill()
