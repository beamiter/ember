#!/usr/bin/env python3
"""Positive control for ordinary Eva withdrawal on a real private Wayland surface."""
import argparse
from html import escape
import json
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import time
from types import SimpleNamespace


def await_value(label, probe, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if value := probe():
            return value
        time.sleep(.08)
    raise TimeoutError(label)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "daemon", "jsh", "coordinator-source", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(args.coordinator_source / "tests"))
    from native_windows import NativeSession

    helper = Path(__file__).with_name("test-eva-archived-failure-native.py")
    session = NativeSession(SimpleNamespace(host=[("ember", args.binary)], daemon=args.daemon,
        wm=None, shell=args.jsh, renderer="cairo", compositor="pixman", screen="1600x1000",
        frame_sync=False, task_canvas=False, desktop_shell=False, performance_run=True))
    report = {"scope": "private headless Sway native close only; no archive or provider call",
              "passed": False, "binaries": session.binary_hashes}
    events_path = session.root / "relay-events.jsonl"

    def events():
        if not events_path.is_file():
            return []
        return [json.loads(line) for line in events_path.read_text().splitlines(keepends=True)
                if line.endswith("\n")]

    try:
        for key in ("DISPLAY", "XAUTHORITY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
            session.env.pop(key, None)
        session.env.update(XDG_SESSION_TYPE="wayland", GDK_BACKEND="wayland",
            LIBGL_ALWAYS_SOFTWARE="1", LP_NUM_THREADS="2")
        bus = session.root / "private-bus.sock"
        bus_config = session.root / "bus.conf"
        bus_config.write_text('<busconfig><type>session</type><listen>unix:path='
            + escape(str(bus)) + '</listen><auth>EXTERNAL</auth><policy context="default">'
            '<allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>'
            '</policy></busconfig>')
        session.launch("private-bus", ["dbus-daemon", "--nofork", "--config-file=" + str(bus_config)])
        await_value("private D-Bus did not open", bus.is_socket)
        session.env["DBUS_SESSION_BUS_ADDRESS"] = "unix:path=" + str(bus)
        config = session.root / "sway.conf"
        config.write_text("xwayland disable\noutput HEADLESS-1 resolution 1600x1000 scale 1\n"
                          "seat seat0 fallback true\ndefault_border none\n")
        sway_env = dict(session.env, WLR_BACKENDS="headless", WLR_HEADLESS_OUTPUTS="1",
                        WLR_RENDERER="pixman", WLR_LIBINPUT_NO_DEVICES="1")
        with (session.root / "sway.log").open("wb") as log:
            compositor = subprocess.Popen(["sway", "--unsupported-gpu", "-c", str(config)],
                env=sway_env, stdout=log, stderr=log, start_new_session=True)
        session.processes.append(compositor)

        def discover_socket(pattern):
            if compositor.poll() is not None:
                raise RuntimeError("private Sway exited; see sway.log")
            return next((p for p in session.root.glob(pattern) if p.is_socket()), None)

        ipc = await_value("no private Sway IPC", lambda: discover_socket("sway-ipc.*.sock"))
        display = await_value("no native Wayland display", lambda: discover_socket("wayland-*"))
        assert ipc.name.endswith(f".{compositor.pid}.sock")
        session.env["WAYLAND_DISPLAY"] = display.name

        def wm(*argv):
            return json.loads(session.command("swaymsg", "-s", str(ipc), *argv, timeout=8).stdout)

        def find(node, pid):
            result = []
            if node.get("pid") == pid and node.get("shell") == "xdg_shell":
                result.append(node)
            for child in node.get("nodes", []) + node.get("floating_nodes", []):
                result.extend(find(child, pid))
            return result

        profile = session.root / "profile"
        profile.mkdir(mode=0o700)
        session.daemon = session.launch("daemon", [str(session.binaries["jcompaniond"]), str(profile)])
        await_value("private Eva daemon did not open", (session.root / "eva.sock").is_socket)
        relay = session.launch("relay", [sys.executable, str(helper), "--passive-relay",
            str(session.root), str(args.coordinator_source)])
        await_value("passive observer did not start", (session.root / "relay-ready").is_file)
        assert relay.poll() is None
        session.env.update(EVA_COMPANION_SOCKET=str(session.root / "relay-source.sock"),
            EVA_EMBER_CLOSE_TRACE="1", RUST_LOG="warn,eva_native_publication=debug",
            WAYLAND_DEBUG="client")
        host = session.launch("ember", [str(session.binaries["ember"])], cwd=session.root / "user")
        [window] = await_value("no real Ember Wayland toplevel", lambda: find(wm("-t", "get_tree"), host.pid))
        report["window"] = {"pid": host.pid, "id": window["id"], "shell": window["shell"]}
        report["compositor"] = {"pid": compositor.pid, "display": display.name,
                               "outputs": [o["name"] for o in wm("-t", "get_outputs") if o["active"]]}
        # The no-input control had zero keyboard capability and no enter.
        # Attach a private virtual keyboard without typing or switching focus elsewhere.
        keyboard = session.launch("wayland-keyboard", ["wtype", "-s", "45000"])
        def private_keyboard():
            assert keyboard.poll() is None, "virtual keyboard exited before measurement"
            return next((row for row in wm("-t", "get_inputs")
                         if row.get("type") == "keyboard"), None)
        keyboard_row = await_value("private virtual keyboard not registered", private_keyboard)
        report["keyboard"] = keyboard_row["identifier"]
        [focused] = wm(f'[con_id={window["id"]}] focus')
        assert focused["success"]
        await_value("owned Ember container did not become focused", lambda: any(
            row["id"] == window["id"] and row.get("focused")
            for row in find(wm("-t", "get_tree"), host.pid)))
        report["owned_container_focused"] = True

        def observed(predicate):
            return next((event for event in events() if predicate(event)), None)

        focused_event = await_value("no client Focus true on the wire", lambda: observed(
            lambda e: e["kind"] == "focus" and e.get("direction") == "client"
            and e.get("focused") is True))
        report["focus_true_index"] = focused_event["index"]
        grant = await_value("no body grant after verified focus", lambda: observed(
            lambda e: e["kind"] == "grant" and e.get("direction") == "server"))
        report["grant_index"] = grant["index"]
        present = await_value("no actual initial presented Eva body", lambda: observed(
            lambda e: e["kind"] == "presented" and e.get("direction") == "client"
            and e["index"] > grant["index"]), timeout=22)
        report["presentation_index"] = present["index"]
        before = events()
        report["initial_grant_presented"] = True
        # Sway 'kill' here is an ordinary xdg_toplevel.close request to the
        # owned view, not a Unix signal or permission to bypass an app guard.
        [status] = wm(f'[con_id={window["id"]}] kill')
        assert status["success"]
        report["native_close_requested"] = True
        report["exit_code"] = host.wait(timeout=20)
        assert report["exit_code"] == 0 and not find(wm("-t", "get_tree"), host.pid)
        result = events()
        expected = ("withdraw_intent", "revoke", "retired", "retirement_accepted", "withdrawal_ready")
        all_kinds = [e["kind"] for e in result]
        cursor = len(before)
        for kind in expected:
            cursor = all_kinds.index(kind, cursor) + 1
        host_log = (session.root / "ember.log").read_text(errors="replace")
        assert "EVA_CLOSE_TRACE clear_frame_presented" in host_log
        assert "EVA_CLOSE_TRACE withdrawal_accepted" in host_log
        assert ".presented(" in host_log and "wp_presentation_feedback" in host_log
        report.update(passed=True, verified_chain=list(expected))
    except Exception as error:
        report["error"] = repr(error)
        if "host" in locals():
            report["remaining_process_exit_before_cleanup"] = host.poll()
        raise
    finally:
        session.close()
        for name in ("ember.log", "daemon.log", "relay.log", "sway.log", "wayland-keyboard.log", "relay-events.jsonl"):
            src = session.root / name
            if src.is_file():
                shutil.copyfile(src, args.output / name)
        (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
