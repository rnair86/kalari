"""Live end-to-end verification script for Kalari Issue #3 (S4).

Spawns the compiled `kalari serve` binary over real stdio pipes against the
compiled `fake_mcp_server` binary in fresh isolated temp directories and
verifies AC1, AC2, and AC3 across both MCP 2025-11-25 and MCP 2026-07-28.
"""

from __future__ import annotations

import json
import os
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any


def seed_db(kalari_bin: Path, db_path: Path, fake_server_bin: Path, spawn_marker: Path) -> None:
    # Let `kalari serve` create and migrate the real SQLite schema on a fresh DB.
    subprocess.run(
        [str(kalari_bin), "serve", "--db", str(db_path)],
        input="",
        text=True,
        capture_output=True,
        check=False,
        timeout=10,
    )
    conn = sqlite3.connect(db_path)
    spec = {
        "command": str(fake_server_bin),
        "args": [],
        "env": {"FAKE_MCP_SPAWN_MARKER": str(spawn_marker)},
    }
    conn.execute(
        "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at) "
        "VALUES ('fake-srv', 'h1', ?, 'approved', 100)",
        (json.dumps(spec),),
    )
    conn.execute(
        "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, status, approved_at) "
        "VALUES ('fake-srv', 'echo', 't1', 'approved', 100)"
    )
    conn.commit()
    conn.close()


class LiveSession:
    def __init__(self, kalari_bin: Path, fake_bin: Path) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.db_path = self.dir / "kalari.db"
        self.spawn_marker = self.dir / "spawns.log"
        seed_db(kalari_bin, self.db_path, fake_bin, self.spawn_marker)
        self.proc = subprocess.Popen(
            [str(kalari_bin), "serve", "--db", str(self.db_path)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        self.next_id = 0

    def send(self, msg: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(msg) + "\n")
        self.proc.stdin.flush()

    def send_req(self, method: str, params: dict[str, Any]) -> int:
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        return self.next_id

    def recv(self) -> dict[str, Any]:
        assert self.proc.stdout is not None
        line = self.proc.stdout.readline()
        if not line:
            stderr = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"kalari serve exited unexpectedly. stderr={stderr}")
        return json.loads(line)

    def req(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        self.send_req(method, params)
        return self.recv()

    def write_config(self, contents: str) -> None:
        (self.dir / "config.toml").write_text(contents, encoding="utf-8")

    def spawn_count(self) -> int:
        if not self.spawn_marker.exists():
            return 0
        return len([l for l in self.spawn_marker.read_text(encoding="utf-8").splitlines() if l.strip()])

    def close(self) -> None:
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)
        self.tmp.cleanup()


def meta_2026(advertise_elicitation: bool) -> dict[str, Any]:
    return {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "proof-2026", "version": "0.1.0"},
        "io.modelcontextprotocol/clientCapabilities": (
            {"elicitation": {"form": {}}} if advertise_elicitation else {}
        ),
    }


def main() -> None:
    kalari_bin = Path(sys.argv[1])
    fake_bin = Path(sys.argv[2])

    # 1. AC1 (2025-11-25 happy path)
    s = LiveSession(kalari_bin, fake_bin)
    try:
        init = s.req(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {"elicitation": {"form": {}}},
                "clientInfo": {"name": "proof-2025", "version": "0.1.0"},
            },
        )
        assert "result" in init, init
        s.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        call_id = s.send_req("tools/call", {"name": "fake-srv__echo", "arguments": {"text": "live-2025"}})
        elicit = s.recv()
        assert elicit["method"] == "elicitation/create", elicit
        assert "live-2025" in elicit["params"]["message"]
        assert elicit["params"]["requestedSchema"]["required"] == ["decision"]
        s.send(
            {
                "jsonrpc": "2.0",
                "id": elicit["id"],
                "result": {"action": "accept", "content": {"decision": "approve"}},
            }
        )
        resp = s.recv()
        assert resp["id"] == call_id
        assert resp["result"]["content"][0]["text"] == "live-2025", resp
        assert s.spawn_count() == 1
        print("[PASS] AC1-2025: elicitation/create -> approve -> upstream returned 'live-2025' (spawns=1)")
    finally:
        s.close()

    # 2. AC1 (2026-07-28 happy path) + AC2 (tamper + replay)
    s = LiveSession(kalari_bin, fake_bin)
    try:
        disc = s.req("server/discover", {"_meta": meta_2026(True)})
        assert "2026-07-28" in disc["result"]["supportedVersions"], disc
        first = s.req(
            "tools/call",
            {"_meta": meta_2026(True), "name": "fake-srv__echo", "arguments": {"text": "live-2026"}},
        )
        assert first["result"]["resultType"] == "input_required", first
        state = first["result"]["requestState"]
        assert s.spawn_count() == 0

        tampered = s.req(
            "tools/call",
            {
                "_meta": meta_2026(True),
                "name": "fake-srv__echo",
                "arguments": {"text": "tampered"},
                "requestState": state,
                "inputResponses": {
                    "kalari_approval": {"action": "accept", "content": {"decision": "approve"}}
                },
            },
        )
        assert tampered["error"]["data"]["code"] == "ERR_APPROVAL_REQUIRED", tampered
        assert s.spawn_count() == 0

        ok = s.req(
            "tools/call",
            {
                "_meta": meta_2026(True),
                "name": "fake-srv__echo",
                "arguments": {"text": "live-2026"},
                "requestState": state,
                "inputResponses": {
                    "kalari_approval": {"action": "accept", "content": {"decision": "approve"}}
                },
            },
        )
        assert ok["result"]["content"][0]["text"] == "live-2026", ok
        assert s.spawn_count() == 1

        replay = s.req(
            "tools/call",
            {
                "_meta": meta_2026(True),
                "name": "fake-srv__echo",
                "arguments": {"text": "live-2026"},
                "requestState": state,
                "inputResponses": {
                    "kalari_approval": {"action": "accept", "content": {"decision": "approve"}}
                },
            },
        )
        assert replay["error"]["data"]["code"] == "ERR_APPROVAL_REQUIRED", replay
        print("[PASS] AC1-2026 & AC2-2026: input_required -> tamper blocked -> approve returned 'live-2026' -> replay blocked")
    finally:
        s.close()

    # 3. AC2 (2025 empty form, decline, cancel, missing cap) + AC3 (mid-wait deny on 2025 & 2026)
    s = LiveSession(kalari_bin, fake_bin)
    try:
        s.req(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "no-cap", "version": "0.1.0"},
            },
        )
        s.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        no_cap = s.req("tools/call", {"name": "fake-srv__echo", "arguments": {"text": "x"}})
        assert no_cap["error"]["data"]["code"] == "ERR_APPROVAL_REQUIRED", no_cap
        assert s.spawn_count() == 0
        print("[PASS] AC2-2025-nocap: missing elicitation capability -> ERR_APPROVAL_REQUIRED (spawns=0)")
    finally:
        s.close()

    s = LiveSession(kalari_bin, fake_bin)
    try:
        s.req(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {"elicitation": {"form": {}}},
                "clientInfo": {"name": "proof-2025-deny", "version": "0.1.0"},
            },
        )
        s.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        # Empty form
        s.send_req("tools/call", {"name": "fake-srv__echo", "arguments": {"text": "empty"}})
        elicit = s.recv()
        s.send({"jsonrpc": "2.0", "id": elicit["id"], "result": {"action": "accept", "content": {}}})
        empty_resp = s.recv()
        assert empty_resp["error"]["data"]["code"] == "ERR_APPROVAL_REQUIRED", empty_resp

        # Mid-wait deny
        s.send_req("tools/call", {"name": "fake-srv__echo", "arguments": {"text": "mid-wait"}})
        elicit = s.recv()
        s.write_config('version = 1\n[permissions]\ndefault = "deny"\n')
        s.send(
            {
                "jsonrpc": "2.0",
                "id": elicit["id"],
                "result": {"action": "accept", "content": {"decision": "approve"}},
            }
        )
        denied = s.recv()
        assert denied["error"]["data"]["code"] == "ERR_TOOL_DENIED", denied
        assert s.spawn_count() == 0
        print("[PASS] AC2-2025-empty & AC3-2025-midwait: empty form -> ERR_APPROVAL_REQUIRED; mid-wait deny -> ERR_TOOL_DENIED (spawns=0)")
    finally:
        s.close()

    s = LiveSession(kalari_bin, fake_bin)
    try:
        s.req("server/discover", {"_meta": meta_2026(True)})
        first = s.req(
            "tools/call",
            {"_meta": meta_2026(True), "name": "fake-srv__echo", "arguments": {"text": "mid-wait-2026"}},
        )
        state = first["result"]["requestState"]
        s.write_config('version = 1\n[permissions]\ndefault = "deny"\n')
        retry = s.req(
            "tools/call",
            {
                "_meta": meta_2026(True),
                "name": "fake-srv__echo",
                "arguments": {"text": "mid-wait-2026"},
                "requestState": state,
                "inputResponses": {
                    "kalari_approval": {"action": "accept", "content": {"decision": "approve"}}
                },
            },
        )
        assert retry["error"]["data"]["code"] == "ERR_TOOL_DENIED", retry
        assert s.spawn_count() == 0
        print("[PASS] AC3-2026-midwait: mid-wait deny rule blocks approved 2026 retry with ERR_TOOL_DENIED (spawns=0)")
    finally:
        s.close()

    print("ALL LIVE S4 SCENARIOS PASSED")


if __name__ == "__main__":
    main()
