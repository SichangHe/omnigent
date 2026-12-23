"""The Rust MCP server must answer like the Python one it replaces."""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import threading
import time
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

from omnigent.harnesses.claude_native import bridge

_RELAYED = [
    {"name": "list_comments", "description": "List.", "parameters": {"type": "object"}},
    {"name": "bare"},
    {"description": "nameless"},
    {"name": "memory_get", "annotations": {"readOnlyHint": True}},
    {"name": "not_memory", "annotations": {"readOnlyHint": True}},
]


class _Relay(BaseHTTPRequestHandler):
    def log_message(self, *args: object) -> None:
        pass

    def do_POST(self) -> None:
        body = self.rfile.read(int(self.headers["Content-Length"]))
        call = json.loads(body)
        authorized = self.headers["Authorization"] == "Bearer relay-token"
        if self.path != "/tool" or not authorized or call["arguments"].get("fail"):
            self.send_error(500)
            return
        if "heartbeats" in call["arguments"]:
            self._answer_after_heartbeats(call["arguments"]["heartbeats"])
            return
        text = json.dumps(call)
        raw = json.dumps({"content": [{"type": "text", "text": text}]}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


    def _answer_after_heartbeats(self, n_heartbeats: int) -> None:
        self.send_response(200)
        self.send_header("X-Omnigent-Relay-Heartbeat", "1")
        self.end_headers()
        for _ in range(n_heartbeats):
            try:
                self.wfile.write(b"\n")
            except OSError:  # The cancelled caller left.
                return
            time.sleep(0.1)
        if n_heartbeats:
            self.wfile.write(b'{"content": []}\n')


class _Mcp:
    """One running server, driven over its real stdio."""

    def __init__(self, bridge_dir: Path, sockets: Path, *, rust: bool) -> None:
        script = (
            "import sys; from pathlib import Path\n"
            "from omnigent.harnesses.claude_native import bridge\n"
            + ("" if rust else "bridge._RUST_MCP_BINARY = Path('/nonexistent')\n")
            + "bridge.main(['serve-mcp', '--bridge-dir', sys.argv[1]])\n"
        )
        # Bridge directories must lie in this user's directory below ``TMPDIR``.
        env = {
            **os.environ,
            "OMNIGENT_HARNESS_TMP_PARENT": str(sockets),
            "TMPDIR": str(bridge_dir.parents[2]),
        }
        self.process = subprocess.Popen(
            [sys.executable, "-c", script, str(bridge_dir)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=env,
        )

    def send(self, message: str) -> None:
        assert self.process.stdin is not None
        self.process.stdin.write(message.encode() + b"\n")
        self.process.stdin.flush()

    def receive(self) -> dict[str, Any]:
        assert self.process.stdout is not None
        return json.loads(self.process.stdout.readline())

    def request(self, method: str, params: object) -> dict[str, Any]:
        self.send(json.dumps({"jsonrpc": "2.0", "id": "x", "method": method, "params": params}))
        return self.receive()

    def close(self) -> None:
        assert self.process.stdin is not None
        self.process.stdin.close()
        assert self.process.wait(timeout=20) == 0


def _bridge_dir(tmp_path: Path, kind: str) -> Path:
    return tmp_path / f"omnigent-{os.getuid()}" / "claude-native" / kind


@pytest.fixture
def relay_url() -> Iterator[str]:
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Relay)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_address[1]}"
    server.shutdown()
    server.server_close()


@pytest.fixture
def servers(tmp_path: Path, relay_url: str) -> Iterator[list[_Mcp]]:
    if not os.access(bridge._RUST_MCP_BINARY, os.X_OK):
        pytest.skip("run scripts/build_rust_mcp.sh first")
    running = []
    for kind in ["python", "rust"]:
        directory = _bridge_dir(tmp_path, kind)
        directory.mkdir(mode=0o700, parents=True)
        (directory / "bridge.json").write_text(
            json.dumps({"token": "t", "workspace": str(tmp_path)})
        )
        (directory / "tool_relay.json").write_text(
            json.dumps({"url": relay_url, "token": "relay-token", "tools": _RELAYED})
        )
        sockets = Path(f"/tmp/mcp-test-{os.getpid()}-{kind}")
        running.append(_Mcp(directory, sockets, rust=kind == "rust"))
    yield running
    for server in running:
        server.close()


def test_same_answers_as_python(servers: list[_Mcp]) -> None:
    python, rust = servers
    for method, params in [
        ("initialize", {}),
        ("ping", None),
        ("unknown/method", {}),
        ("tools/list", {}),
        ("tools/call", {"name": "list_comments", "arguments": {"a": [1.50, "é\n"]}}),
        ("tools/call", {"name": "bare", "arguments": "not an object"}),
        ("tools/call", {"name": "bare", "arguments": {"fail": True}}),
        ("tools/call", {"name": "missing"}),
        ("tools/call", []),
        ("tools/call", {"name": "bare", "arguments": {"heartbeats": 3}}),
        ("tools/call", {"name": "bare", "arguments": {"heartbeats": 0}}),
    ]:
        assert rust.request(method, params) == python.request(method, params), (method, params)


def test_missing_relay_reads_as_lost_connection(servers: list[_Mcp], tmp_path: Path) -> None:
    for kind in ["python", "rust"]:
        (_bridge_dir(tmp_path, kind) / "tool_relay.json").unlink()
    python, rust = servers
    for method, params in [("tools/list", {}), ("tools/call", {"name": "bare"})]:
        assert rust.request(method, params) == python.request(method, params)


def test_cancelled_call_stops_waiting(servers: list[_Mcp]) -> None:
    for server in servers:
        server.request("ping", {})
        params = {"name": "bare", "arguments": {"heartbeats": 300}}
        server.send(json.dumps({"id": "slow", "method": "tools/call", "params": params}))
        time.sleep(0.5)
        cancel = {"method": "notifications/cancelled", "params": {"requestId": "slow"}}
        server.send(json.dumps(cancel))
        started = time.monotonic()
        text = server.receive()["result"]["content"][0]["text"]
        assert "Tool call cancelled; completion is unknown" in text
        assert time.monotonic() - started < 10


def test_lone_surrogate_reaches_the_relay(servers: list[_Mcp]) -> None:
    for server in servers:
        server.send(
            r'{"id":1,"method":"tools/call","params":{"name":"bare","arguments":{"s":"\ud800"}}}'
        )
        text = server.receive()["result"]["content"][0]["text"]
        assert json.loads(text)["arguments"] == {"s": "\ud800"}


def test_progress_precedes_the_result(servers: list[_Mcp]) -> None:
    for server in servers:
        params = {"name": "bare", "arguments": {}, "_meta": {"progressToken": 7}}
        assert server.request("tools/call", params)["params"] == {
            "progressToken": 7,
            "progress": 1,
        }
        assert server.receive()["id"] == "x"


def test_tools_changed_notifies_and_socket_is_removed(servers: list[_Mcp], tmp_path: Path) -> None:
    for server, kind in zip(servers, ["python", "rust"], strict=True):
        server.request("ping", {})
        info = json.loads((_bridge_dir(tmp_path, kind) / "server.json").read_text())
        assert info["pid"] == server.process.pid
        for token, status in [("wrong", b"401"), ("t", b"200")]:
            with socket.socket(socket.AF_UNIX) as client:
                client.connect(info["socket"])
                client.sendall(
                    b"POST /tools-changed HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer "
                    + token.encode()
                    + b"\r\nContent-Length: 2\r\n\r\n{}"
                )
                assert client.recv(4096).split()[1] == status
        assert server.receive()["method"] == "notifications/tools/list_changed"
        assert Path(info["socket"]).stat().st_mode & 0o777 == 0o600
