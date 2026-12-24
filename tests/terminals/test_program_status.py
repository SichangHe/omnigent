"""Wire parsing for program status; real launch coverage lives with the runner."""

from __future__ import annotations

import base64
import contextlib
import fcntl
import json
import os
import select
import signal
import struct
import subprocess
import sys
import termios
import time
import tty
from collections.abc import Iterator
from pathlib import Path

import pytest

from omnigent.terminals.program_status import (
    _REPLY,
    _RUST_RELAY,
    _UNSENT_INPUT_LIMIT,
    ProgramStatus,
    ProgramStatusParser,
    ProgramStatusReader,
    parse_report,
)

_PYTHON_RELAY = (
    "from pathlib import Path; from omnigent.terminals import program_status as p; "
    "p._RUST_RELAY = Path('/nonexistent'); p.main()"
)
_NO_RUST = pytest.mark.skipif(
    not os.access(_RUST_RELAY, os.X_OK), reason="run scripts/build_rust_mcp.sh first"
)


@pytest.fixture(
    params=[
        pytest.param([sys.executable, "-c", _PYTHON_RELAY], id="python"),
        pytest.param([str(_RUST_RELAY)], id="rust", marks=_NO_RUST),
    ]
)
def relay_command(request: pytest.FixtureRequest) -> list[str]:
    return request.param


@pytest.mark.parametrize("ending", [b"\x07", b"\x1b\\"])
def test_fragmented_reports_queries_and_resets(ending: bytes) -> None:
    events = []
    parser = ProgramStatusParser(
        on_report=events.append,
        on_query=lambda: events.append("query"),
        on_reset=lambda full: events.append(("reset", full)),
    )
    stream = (
        b"screen\x1b]7501;?"
        + ending
        + b"\x1b]7501;state=blocked:app=claude-code:kind=question:msg=QW5zd2VyPw"
        + ending
        + b"\x1b]7501;state=working:app=claude-code"
        + ending
        + b"\x1b]133;A;redraw=0"
        + ending
        + b"\x1bc"
    )
    output = b"".join(parser.feed(bytes([byte])) for byte in stream)
    assert output == stream.replace(b"\x1b]7501;?" + ending, b"")
    assert events == [
        "query",
        ProgramStatus("blocked", app="claude-code", kind="question", message="Answer?"),
        ProgramStatus("working", app="claude-code"),
        ("reset", False),
        ("reset", True),
    ]


@pytest.mark.parametrize(
    "body",
    [
        b"app=claude-code",
        b"state=future",
        b"state=working:id=",
        b"state=working:id=a//b",
        b"state=working:id=bad!",
        b"state=working:id=" + b"a/" * 8 + b"a",
        b"state=working:app=" + b"a" * 33,
        b"state=working:" + b"k" * 17 + b"=value",
        b"state=working:msg=a",
        b"state=working:msg=a:msg=QQ",
        b"state=working:app=" + b"a" * 33 + b":app=claude-code",
        b"state=working:title=/w==",
        b"state=working:msg=" + base64.b64encode(b"line\nbreak"),
        b"state=working:msg=" + base64.b64encode("\u0085".encode()),
        b"state=working:title=" + base64.b64encode(b"a" * 193),
        b"state=working:msg=" + base64.b64encode(b"a" * 2049),
    ],
)
def test_invalid_reports_are_discarded_whole(body: bytes) -> None:
    assert parse_report(body) is None


def test_unknown_keys_and_malformed_pairs_do_not_discard_valid_state() -> None:
    assert parse_report(
        b" broken : state=idle : future=x : state=working : msg=invalid! : kind=auth"
    ) == ProgramStatus("working")


def test_other_control_strings_and_oversized_reports_cannot_change_status() -> None:
    events = []
    parser = ProgramStatusParser(
        on_report=events.append, on_query=lambda: None, on_reset=lambda _: None
    )
    parser.feed(b"\x1bPignored\x1b]7501;state=error\x07\x1b\\")
    parser.feed(b"\x1b]0;title\x1b]7501;state=error\x07")
    parser.feed(b"\x1b]7501;state=error:unknown=" + b"x" * 4096 + b"\x1b\\")
    parser.feed(b"\x1b]7501;state=error\x18")
    parser.feed(b"\x1b]7501;state=idle\x07")
    assert events == [ProgramStatus("idle")]


@pytest.mark.parametrize("chunk_size", [1, 7, 65536])
def test_output_is_preserved_except_capability_query(chunk_size: int) -> None:
    stream = (
        b"text\x1b[?1049h\x1b[31mred\x1b[0m\n"
        b"\x1b]7501;?\x07\x1b[c"
        b"\x1bPnested\x1b]7501;?\x07\x1b\\"
        b"\x1b]7501;state=working:msg=" + b"a" * 5000 + b"\x1b\\"
        b"\x1b]7501;cancelled\x18\x1b]0;title\x07\x1b\x1bXignored\x1b\\"
        b"\x1b]unfinished"
    )
    queries = []
    parser = ProgramStatusParser(
        on_report=lambda _: None, on_query=lambda: queries.append(True), on_reset=lambda _: None
    )
    output = (
        b"".join(
            parser.feed(stream[i : i + chunk_size]) for i in range(0, len(stream), chunk_size)
        )
        + parser.finish()
    )
    assert output == stream.replace(b"\x1b]7501;?\x07\x1b[c", b"\x1b[c")
    assert queries == [True]


@pytest.mark.parametrize(
    "failure", ["missing", "not-executable", "stdin-eof", "stdin-eio", "stdin-closed"]
)
def test_relay_process_failure_cleanup(
    tmp_path: Path, failure: str, relay_command: list[str]
) -> None:
    """Exercise exec errors and input loss with a real child and PTY."""
    state_file = tmp_path / "status.json"
    ready = tmp_path / "ready"
    command = [str(tmp_path / "command")]
    if failure in {"stdin-eof", "stdin-eio"} and relay_command == [str(_RUST_RELAY)]:
        pytest.skip("patches os.read; stdin-closed covers the Rust relay")
    if failure == "not-executable":
        Path(command[0]).write_text("#!/bin/sh\nexit 0\n")
    if failure.startswith("stdin-"):
        command = [
            sys.executable,
            "-c",
            "import os,signal,time; from pathlib import Path; "
            "signal.signal(signal.SIGHUP, lambda *_: "
            "(time.sleep(0.05), print('graceful-exit-tail', flush=True), exit(23))); "
            # Publish readiness only after the PID file is fully written and closed.
            f"ready = Path({str(ready)!r}); pending = ready.with_suffix('.tmp'); "
            "pending.write_text(str(os.getpid())); pending.replace(ready); "
            "time.sleep(30)",
        ]
    if failure in {"stdin-eof", "stdin-eio"}:
        # Inject only the outer input failure; fork, inner PTY and child are real.
        wrapper = (
            "import errno,os\n"
            "from pathlib import Path\n"
            "from omnigent.terminals import program_status as p\n"
            "p._RUST_RELAY = Path('/nonexistent')\n"
            "read = os.read\n"
            "def disconnected_read(fd, size):\n"
            " if fd == 0:\n"
            + (
                "  raise OSError(errno.EIO, 'terminal disconnected')\n"
                if failure == "stdin-eio"
                else "  return b''\n"
            )
            + " return read(fd, size)\n"
            "os.read = disconnected_read\n"
            "p.main()\n"
        )
        relay_command = [sys.executable, "-c", wrapper]
    master, slave = os.openpty()
    try:
        with subprocess.Popen(
            [
                *relay_command,
                "--state-file",
                str(state_file),
                "--app",
                "claude-code",
                "--",
                *command,
            ],
            stdin=slave,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        ) as process:
            if failure.startswith("stdin-"):
                deadline = time.monotonic() + 5
                while not ready.exists() and time.monotonic() < deadline:
                    assert process.poll() is None
                    time.sleep(0.01)
                assert ready.exists(), "child never became ready"
                if failure == "stdin-closed":
                    os.close(master)
                    master = -1
                else:
                    os.write(master, b"x")
            output, _ = process.communicate(timeout=10)
            assert b"Traceback" not in output, output
            if failure.startswith("stdin-"):
                assert process.returncode == 23, output
                assert b"graceful-exit-tail" in output
                with pytest.raises(ProcessLookupError):
                    os.kill(int(ready.read_text()), 0)
            else:
                assert process.returncode == (127 if failure == "missing" else 126), output
                assert b"cannot exec" in output
            assert not state_file.exists()
    finally:
        if master >= 0:
            os.close(master)
        os.close(slave)


@contextlib.contextmanager
def _start_relay(
    relay_command: list[str], state_file: Path, command: list[str], stdin: int
) -> Iterator[subprocess.Popen[bytes]]:
    with subprocess.Popen(
        [
            *relay_command,
            "--state-file",
            str(state_file),
            "--app",
            "claude-code",
            "--",
            *command,
        ],
        stdin=stdin,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    ) as process:
        try:
            yield process
        finally:
            # A failed assertion must not leave Popen's exit waiting on a stuck relay.
            if process.poll() is None:
                process.kill()


def _wait_for_file(path: Path, process: subprocess.Popen[bytes]) -> None:
    deadline = time.monotonic() + 5
    while not path.exists() and time.monotonic() < deadline:
        assert process.poll() is None
        time.sleep(0.01)
    assert path.exists(), "child never became ready"


def _write_until_stalled(master: int, data: bytes) -> int:
    """Write until the relay stops draining its input for 0.5 s; return the bytes written."""
    written = 0
    stalled_since = time.monotonic()
    fill_deadline = stalled_since + 10
    while written < len(data) and time.monotonic() - stalled_since < 0.5:
        assert time.monotonic() < fill_deadline, "relay kept accepting input"
        try:
            written += os.write(master, data[written : written + 4096])
            stalled_since = time.monotonic()
        except BlockingIOError:
            time.sleep(0.05)
    return written


@pytest.mark.parametrize("child_on_stop", ["ignores", "exits"])
def test_stop_signal_releases_relay_blocked_on_unread_input(
    tmp_path: Path, child_on_stop: str, relay_command: list[str]
) -> None:
    """A raw-mode child that stops reading input cannot keep the relay and its PTY alive."""
    state_file = tmp_path / "status.json"
    ready = tmp_path / "ready"
    ignore = ""
    if child_on_stop == "ignores":
        ignore = "signal.signal(signal.SIGTERM, signal.SIG_IGN); "
    command = [
        sys.executable,
        "-c",
        "import os,signal,time,tty; from pathlib import Path; "
        f"{ignore}tty.setraw(0); "
        f"ready = Path({str(ready)!r}); pending = ready.with_suffix('.tmp'); "
        "pending.write_text(str(os.getpid())); pending.replace(ready); "
        "time.sleep(30)",
    ]
    master, slave = os.openpty()
    tty.setraw(slave)
    os.set_blocking(master, False)
    try:
        with _start_relay(relay_command, state_file, command, slave) as process:
            _wait_for_file(ready, process)
            child = int(ready.read_text())
            flood = b"x" * (1 << 20)
            assert _write_until_stalled(master, flood) < len(flood), "input never backed up"
            process.send_signal(signal.SIGTERM)
            try:
                output, _ = process.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                with contextlib.suppress(ProcessLookupError):
                    os.kill(child, signal.SIGKILL)
                pytest.fail("relay stayed blocked after SIGTERM")
            assert b"Traceback" not in output, output
            # The relay mirrors the reaped child's status: SIGKILL after the grace period.
            expected = signal.SIGKILL if child_on_stop == "ignores" else signal.SIGTERM
            assert process.returncode == -expected, output
            with pytest.raises(ProcessLookupError):
                os.kill(child, 0)
            assert not state_file.exists()
    finally:
        os.close(master)
        os.close(slave)


def test_backed_up_input_reaches_the_child_intact(
    tmp_path: Path, relay_command: list[str]
) -> None:
    """Input and a query reply queued while the child is not reading arrive once, in order."""
    ready = tmp_path / "ready"
    resume = tmp_path / "resume"
    received = tmp_path / "received"
    payload = bytes(range(256)) * 1024
    child_script = (
        "import os, time, tty\n"
        "from pathlib import Path\n"
        "tty.setraw(0)\n"
        f"Path({str(ready)!r}).touch()\n"
        f"while not Path({str(resume)!r}).exists():\n"
        "    time.sleep(0.01)\n"
        "os.write(1, b'\\x1b]7501;?\\x1b\\\\')\n"
        "data = b''\n"
        f"while len(data) < {len(payload) + len(_REPLY)}:\n"
        "    data += os.read(0, 65536)\n"
        f"Path({str(received)!r}).write_bytes(data)\n"
    )
    master, slave = os.openpty()
    tty.setraw(slave)
    os.set_blocking(master, False)
    try:
        with _start_relay(
            relay_command, tmp_path / "status.json", [sys.executable, "-c", child_script], slave
        ) as process:
            _wait_for_file(ready, process)
            written = _write_until_stalled(master, payload)
            assert written < len(payload), "input never backed up"
            # The child queries while the relay still holds unsent input, then reads it all.
            resume.touch()
            deadline = time.monotonic() + 10
            while written < len(payload):
                assert time.monotonic() < deadline, "relay stopped forwarding input"
                try:
                    written += os.write(master, payload[written:])
                except BlockingIOError:
                    time.sleep(0.01)
            output, _ = process.communicate(timeout=10)
            assert process.returncode == 0, output
        data = received.read_bytes()
        assert data.count(_REPLY) == 1
        assert data.replace(_REPLY, b"") == payload
    finally:
        os.close(master)
        os.close(slave)


def test_query_replies_stop_queueing_at_the_limit_and_resume(
    tmp_path: Path, relay_command: list[str]
) -> None:
    """Replies to a child that is not reading stop queueing at the limit, then resume."""
    resume = tmp_path / "resume"
    backlog = tmp_path / "backlog"
    after = tmp_path / "after"
    queries = 2 * _UNSENT_INPUT_LIMIT // len(_REPLY)
    child_script = (
        "import os, select, time, tty\n"
        "from pathlib import Path\n"
        "tty.setraw(0)\n"
        f"flood = b'\\x1b]7501;?\\x1b\\\\' * {queries} + b'flooded'\n"
        "while flood:\n"
        "    flood = flood[os.write(1, flood) :]\n"
        f"while not Path({str(resume)!r}).exists():\n"
        "    time.sleep(0.01)\n"
        "data = b''\n"
        "while select.select([0], [], [], 1)[0]:\n"
        "    data += os.read(0, 65536)\n"
        f"Path({str(backlog)!r}).write_bytes(data)\n"
        "os.write(1, b'\\x1b]7501;?\\x1b\\\\')\n"
        "data = b''\n"
        f"while len(data) < {len(_REPLY)}:\n"
        f"    data += os.read(0, {len(_REPLY)} - len(data))\n"
        f"Path({str(after)!r}).write_bytes(data)\n"
    )
    master, slave = os.openpty()
    tty.setraw(slave)
    try:
        with _start_relay(
            relay_command, tmp_path / "status.json", [sys.executable, "-c", child_script], slave
        ) as process:
            assert process.stdout is not None
            # The relay forwards this marker only after handling every earlier query.
            output = b""
            deadline = time.monotonic() + 10
            while b"flooded" not in output:
                assert time.monotonic() < deadline, output
                if select.select([process.stdout], [], [], 0.1)[0]:
                    output += os.read(process.stdout.fileno(), 65536)
            resume.touch()
            rest, _ = process.communicate(timeout=15)
            assert process.returncode == 0, output + rest
        drained = backlog.read_bytes()
        replies = len(drained) // len(_REPLY)
        assert drained == _REPLY * replies
        assert _UNSENT_INPUT_LIMIT // len(_REPLY) <= replies < queries
        assert after.read_bytes() == _REPLY
    finally:
        os.close(master)
        os.close(slave)


def test_relay_records_status_and_runs_the_command_in_place(
    tmp_path: Path, relay_command: list[str]
) -> None:
    """Status, window size, a hidden query and the exit code survive the relay."""
    state_file = tmp_path / "status.json"
    message = base64.b64encode('Say "é😀"'.encode()).decode()
    report = f"state=blocked:app=claude-code:kind=question:msg={message}"
    child_script = (
        "import os, signal, tty\n"
        "tty.setraw(0)\n"
        f"os.write(1, b'\\x1b]7501;?\\x07\\x1b]7501;state=error:app=other\\x07"
        f"\\x1b]7501;{report}\\x07')\n"
        f"reply = os.read(0, {len(_REPLY)})\n"
        f"assert reply == {_REPLY!r}\n"
        "resized = []\n"
        "signal.signal(signal.SIGWINCH, lambda *_: resized.append(os.get_terminal_size(0)))\n"
        "print(tuple(os.get_terminal_size(0)), 'started', end='', flush=True)\n"
        "os.read(0, 1)\n"
        "print(tuple(resized[-1]), end='', flush=True)\n"
        "os._exit(7)\n"
    )
    master, slave = os.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("4H", 33, 101, 0, 0))
        with _start_relay(
            relay_command, state_file, [sys.executable, "-c", child_script], slave
        ) as process:
            assert process.stdout is not None
            output = b""
            deadline = time.monotonic() + 10
            while b"started" not in output:
                assert time.monotonic() < deadline, output
                if select.select([process.stdout], [], [], 0.1)[0]:
                    output += os.read(process.stdout.fileno(), 65536)
            reader = ProgramStatusReader(state_file)
            assert reader.status == ProgramStatus(
                "blocked", app="claude-code", kind="question", message='Say "é😀"'
            )
            record = json.loads(state_file.read_text())
            assert record["relay_pid"] == process.pid
            assert reader.child_pid == record["pid"] != process.pid
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("4H", 40, 120, 0, 0))
            process.send_signal(signal.SIGWINCH)
            time.sleep(0.3)
            os.write(master, b"x")
            rest, _ = process.communicate(timeout=10)
        output += rest
        assert process.returncode == 7, output
        assert b"7501;?" not in output
        assert b"(101, 33) started(120, 40)" in output
        assert not state_file.exists()
    finally:
        os.close(master)
        os.close(slave)


@_NO_RUST
def test_python_entry_point_becomes_the_rust_relay(tmp_path: Path) -> None:
    """The launch command stays Python; the process then is the Rust relay, with the same pid."""
    state_file = tmp_path / "status.json"
    main = [sys.executable, "-c", "from omnigent.terminals.program_status import main; main()"]
    master, slave = os.openpty()
    try:
        with _start_relay(main, state_file, ["sleep", "30"], slave) as process:
            _wait_for_file(state_file, process)
            command = subprocess.check_output(["ps", "-o", "args=", "-p", str(process.pid)])
            assert command.startswith(str(_RUST_RELAY).encode())
            process.terminate()
            assert process.wait(timeout=10) == -signal.SIGTERM
    finally:
        os.close(master)
        os.close(slave)


def test_relay_ends_quietly_when_its_terminal_closes(
    tmp_path: Path, relay_command: list[str]
) -> None:
    """A closed pane loses input, output and errors at once, while the child still writes."""
    state_file = tmp_path / "status.json"
    master, slave = os.openpty()
    command = ["--state-file", str(state_file), "--app", "claude-code", "--", "yes"]
    with subprocess.Popen(
        [*relay_command, *command], stdin=slave, stdout=slave, stderr=slave
    ) as process:
        os.close(slave)
        try:
            _wait_for_file(state_file, process)
            child = json.loads(state_file.read_text())["pid"]
            os.close(master)
            # Python: 1, or 120 when it cannot flush its own error message.
            assert process.wait(timeout=10) in {1, 120}
        finally:
            if process.poll() is None:
                process.kill()
    with pytest.raises(ProcessLookupError):
        os.kill(child, 0)
    assert not state_file.exists()


@pytest.mark.parametrize("inherited", ["ignored", "blocked"])
def test_rust_relay_sees_its_child_exit_whatever_it_inherits(
    tmp_path: Path, inherited: str, relay_command: list[str]
) -> None:
    """The grandchild keeps the PTY open, so only the child's exit can end the relay."""
    if relay_command != [str(_RUST_RELAY)]:
        pytest.skip("the Python relay polls instead")
    setup = {
        "ignored": "signal.signal(signal.SIGCHLD, signal.SIG_IGN)",
        "blocked": "signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGCHLD])",
    }[inherited]
    launcher = f"import os, signal, sys; {setup}; os.execv(sys.argv[1], sys.argv[1:])"
    master, slave = os.openpty()
    try:
        with _start_relay(
            [sys.executable, "-c", launcher, *relay_command],
            tmp_path / "status.json",
            ["sh", "-c", "trap '' HUP; sleep 6 & exit 5"],
            slave,
        ) as process:
            assert process.wait(timeout=5) == 5
    finally:
        os.close(master)
        os.close(slave)


_REPORTS = [
    b"state=working:app=claude-code",
    b"state=blocked:app=claude-code:kind=auth",
    b"state=blocked:app=claude-code:kind=future:msg=" + base64.b64encode(b'a "quoted" \\ line'),
    b" app = claude-code :broken: state=idle : kind=auth",
    b"state=working:app=claude-code:id=a/b",
    b"state=working:app=other",
    b"state=clear:app=other",
    b"state=error:app=claude-code:msg=QQ",
    b"state=error:app=claude-code:msg=QQ=",
    b"state=error:app=claude-code:msg=QQ===",
    b"state=error:app=claude-code:msg=QUI=QQ",
    b"state=error:app=claude-code:msg=/w==",
    b"state=error:app=claude-code:msg=" + base64.b64encode(b"a" * 2048),
    b"state=error:app=claude-code:msg=" + base64.b64encode(b"a" * 2049),
    b"state=error:app=claude-code:msg=" + base64.b64encode("\u0085".encode()),
    b"state=error:app=claude-code:title=" + base64.b64encode(b"a" * 193),
    b"state=error:app=claude-code:" + b"k" * 17 + b"=value",
    b"state=error:app=claude-code:id=",
    b"state=error:app=claude-code:unknown=" + b"x" * 4096,
    b"state=clear",
]


def test_relay_records_what_the_parser_accepts(tmp_path: Path, relay_command: list[str]) -> None:
    """Each report follows a fixed one; whether it replaces that must match `parse_report`."""
    state_file = tmp_path / "status.json"
    baseline = b"\x1b]7501;state=done:app=claude-code\x07"
    endings = [b"\x07", b"\x1b\\", b"\x18"]
    steps = [(body, ending) for body in _REPORTS for ending in endings]
    resets = [b"\x1b]133;A\x07", b"\x1b]133;A;x=1\x1b\\", b"\x1b]133;B\x07", b"\x1bc"]
    stream = [b"\x1b]7501;" + body + ending for body, ending in steps] + resets
    script = tmp_path / "child.py"
    script.write_text(
        "import os, tty\ntty.setraw(0)\n"
        f"for part in {stream!r}:\n"
        f"    for data in ({baseline!r} + part[:9], part[9:] + b'<next>'):\n"
        "        while data:\n            data = data[os.write(1, data):]\n"
        "    os.read(0, 1)\n"
        "os.write(1, b'\\x1b]unfinished')\n"
    )
    master, slave = os.openpty()
    try:
        with _start_relay(
            relay_command, state_file, [sys.executable, str(script)], slave
        ) as process:
            assert process.stdout is not None
            reader = ProgramStatusReader(state_file)
            for i, part in enumerate(stream):
                expected_output = baseline + part + b"<next>"
                output = b""
                deadline = time.monotonic() + 10
                while len(output) < len(expected_output):
                    assert time.monotonic() < deadline, output
                    if select.select([process.stdout], [], [], 0.1)[0]:
                        output += os.read(process.stdout.fileno(), 65536)
                assert output == expected_output
                expected: ProgramStatus | None = ProgramStatus("done", app="claude-code")
                if i >= len(steps):
                    # "done" outlives a prompt, but not a full reset.
                    expected = None if part == b"\x1bc" else expected
                elif steps[i][1] != b"\x18" and len(part) <= 4096:
                    report = parse_report(steps[i][0])
                    if report is not None and report.id is None:
                        if report.state == "clear" and report.app in {None, "claude-code"}:
                            expected = None
                        elif report.state != "clear" and report.app == "claude-code":
                            expected = report
                assert reader.status == expected, part
                os.write(master, b"x")
            rest, _ = process.communicate(timeout=10)
            assert rest == b"\x1b]unfinished"
            assert process.returncode == 0
    finally:
        os.close(master)
        os.close(slave)
