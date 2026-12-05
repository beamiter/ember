#!/usr/bin/env python3
"""Review a durable jsh failure after its original Ember window closes."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import runpy
import shutil
import subprocess
import sys
import time
from types import SimpleNamespace
import uuid


def process_birth(pid):
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
        return int(fields[19])
    except (FileNotFoundError, ProcessLookupError):
        return None


def close_source_window(session, source):
    """Click the production titlebar control on the already proved source window."""
    window = session.windows["source"]
    xid = int(window, 0)
    owner = session.command("xprop", "-id", window, "_NET_WM_PID").stdout.strip()
    assert owner == f"_NET_WM_PID(CARDINAL) = {source.pid}", "source X11 window owner changed"
    session.focus("source")
    # The frozen native UI uses one logical pixel per Xvfb pixel. Its left
    # close control occupies x=8..36; hover text independently proves the target.
    x, y = 22, 21
    session.command("xdotool", "mousemove", "--window", window, str(x), str(y))
    source._locate("Close window", timeout=25)
    source._click_point((x, y), "click_source_titlebar_close")
    return {"route": "ember_titlebar_click", "xid": xid, "pid": source.pid}


CLOSE_EVENTS = {
    "grant", "presented", "withdraw", "withdraw_intent", "revoke", "retired",
    "retirement_accepted", "withdrawal_ready", "withdrawal_accepted",
}


def passive_relay(root, coordinator):
    sys.path.insert(0, str(coordinator / "tests"))
    from native_retirement_proxy import Relay

    class Observer(Relay):
        def classify(self, label, generation, direction, frame, packet):
            body = packet["body"] if direction == "client" else packet
            kind = body.get("type")
            if kind in CLOSE_EVENTS:
                safe = {key: body[key] for key in ("intent", "token", "previous_token",
                    "retired_token", "presentation_serial") if key in body}
                self.event(label=label, connection=generation, direction=direction,
                           kind=kind, action="forward", **safe)
            return False  # All original frames are forwarded, never injected or dropped.

    return Observer(root, ["source"], "unused-control").run()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("binary", "daemon", "wm", "jsh", "core-source", "coordinator-source", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--close-diagnostic", action="store_true")
    parser.add_argument("--unsupported-x11-control", action="store_true")
    args = parser.parse_args()
    if args.unsupported_x11_control and not args.close_diagnostic:
        parser.error("the unsupported control needs --close-diagnostic")
    args.output.mkdir(mode=0o700, parents=True, exist_ok=False)
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(args.coordinator_source / "tests"))
    from native_eva_attention import prepare_draft, workspace_call
    from native_eva_work_card import configure_provider
    from native_windows import NativeSession, edit_setting

    creation = args.core_source / "tests/terminal-family/eva-draft/creation"
    sys.path.insert(0, str(creation))
    from rust_ui import FAILURE_MARKER, RustCreationUI, configure_session, wait_for

    support = runpy.run_path(str(creation.parent / "native.py"))
    private_session = support["private_session_type"](NativeSession, edit_setting)

    class Session(private_session):
        def launch(self, name, argv, **kwargs):
            if name in ("source", "reviewer"):
                kwargs["cwd"] = self.repository
            return super().launch(name, argv, **kwargs)

    session = Session(SimpleNamespace(host=[("ember", args.binary)], daemon=args.daemon,
        wm=args.wm, shell=args.jsh, renderer="cairo", compositor="glx", screen="1600x1050",
        frame_sync=True, task_canvas=False, performance_run=True))
    report = dict(passed=False, binaries=session.binary_hashes)
    views = []
    try:
        configure_session(session, "ember")
        provider_log = configure_provider(session)
        profile = provider_log.parent
        journal = Path(session.env["XDG_STATE_HOME"]) / "jsh/executions.jsonl"
        session.env.update(JSH_EXECUTION_JOURNAL="1", JSH_EXECUTION_JOURNAL_PATH=str(journal),
                           OMP_THREAD_LIMIT="1")
        workspace = session.root / "workspace-state"
        session.launch("workspace", [str(session.binaries["ember"]), "--jterm-session-host"])
        wait_for("private workspace", (workspace / "run/host.sock").is_socket)
        _, command = prepare_draft(session, "ember")
        task = workspace_call(workspace, command)["Native"]["snapshot"]
        assert task["task"]["status"] == "created"
        session.repository = Path(task["task"]["worktree_path"]).resolve(strict=True)
        mission_id = f"mission:{uuid.uuid4()}"
        mission = dict(id=mission_id, revision=0, title="Ember archived failure fixture",
            goal="Review one durable diagnostic", required_environment="local", updated_at_ms=0,
            repositories=[dict(identity=dict(full_name="fixture/ember-archive"),
                path=str(session.repository), baseline=task["task"]["base_commit"], candidate=None,
                target_ref="refs/heads/master", required_core_pin=None,
                tasks=[dict(conversation=task["id"], task_id=task["task"]["id"],
                            run_id=task["incarnation"], source_sequence=0)])])
        saved = workspace_call(workspace, {"SaveMission": {"expected_revision": 0, "mission": mission}})["Mission"]["mission"]
        assert saved["id"] == mission_id and saved["revision"] == 1

        session.start_display()
        if args.close_diagnostic:
            report["wm_environment"] = support["wm_environment_receipt"](session, args.output)
        session.daemon = session.launch("daemon", [str(session.binaries["jcompaniond"]), str(profile)])
        wait_for("private coordinator", (session.root / "eva.sock").is_socket)
        if args.close_diagnostic:
            relay = session.launch("relay", [sys.executable, __file__, "--passive-relay",
                str(session.root), str(args.coordinator_source)])
            wait_for("private passive withdrawal observer", (session.root / "relay-ready").is_file)
            assert relay.poll() is None
            original_socket = session.env["EVA_COMPANION_SOCKET"]
            original_log = session.env.get("RUST_LOG")
            session.env.update(EVA_COMPANION_SOCKET=str(session.root / "relay-source.sock"),
                               EVA_EMBER_CLOSE_TRACE="1",
                               RUST_LOG="warn,eva_native_publication=debug")
            try:
                session.launch_host(0, instance="source")
            finally:
                session.env["EVA_COMPANION_SOCKET"] = original_socket
                session.env.pop("EVA_EMBER_CLOSE_TRACE")
                if original_log is None:
                    session.env.pop("RUST_LOG", None)
                else:
                    session.env["RUST_LOG"] = original_log
            window = session.windows["source"]
            props = session.command("xprop", "-id", window, "_NET_WM_PID",
                                    "_NET_WM_SYNC_REQUEST_COUNTER", "WM_PROTOCOLS").stdout
            (args.output / "source-frame-properties.txt").write_text(props)
        else:
            session.launch_host(0, instance="source")
        source = RustCreationUI(session, "ember", instance="source")
        views.append(source)
        source.run_failed_command(session.repository, profile=profile)

        def captured_failure():
            result = session.command(str(session.binaries["jsh"]), "context", "last-failed",
                "--cwd", str(session.repository), "--json", check=False)
            if result.returncode != 0:
                return None
            execution = json.loads(result.stdout)["execution"]
            if FAILURE_MARKER in (execution.get("output") or {}).get("text", ""):
                return execution
            return None

        old = wait_for("Jsh CLI can read the actual captured failure", captured_failure)
        assert old["exit_code"] == 7 and old["cwd"] == str(session.repository)
        found = session.command(str(session.binaries["jsh"]), "context", "search", "-n", "1",
            "--cwd", str(session.repository), "--json", f"eva-draft-source-{source.pid}")
        [match] = json.loads(found.stdout)["executions"]
        assert match["id"] == old["id"]
        reference = match["review_ref"]
        assert reference == "jsh-exec-v1/{session_id}/{id}/{seq}/{started_at_ms}".format(**old)
        shell = next(item for item in source.source["receipt"]["ancestors"]
                     if Path(item["executable"]) == session.binaries["jsh"])
        if args.unsupported_x11_control:
            try:
                source.open_work_card()
            except (AssertionError, TimeoutError, subprocess.TimeoutExpired) as error:
                report["native_work_card_opened"] = False
                report["work_card_error"] = repr(error)
            else:
                report["native_work_card_opened"] = True
                source._keys("Escape")
        close = close_source_window(session, source)
        report["source_close"] = close
        process = session.host_processes["source"]
        # OCR only distinguishes the optional terminal-work confirmation. It is
        # never a proxy for ordinary process exit or for the wire outcome.
        try:
            process.wait(timeout=1.5)
        except subprocess.TimeoutExpired:
            try:
                source._locate("Close Ember window", timeout=5)
            except (TimeoutError, subprocess.TimeoutExpired):
                pass
            except (AssertionError, subprocess.CalledProcessError):
                if process.poll() is None:
                    raise
            else:
                source._click_label("Close window", "confirm_normal_source_close")
                close["native_confirmation_clicked"] = True
        try:
            process.wait(timeout=18)
        except subprocess.TimeoutExpired:
            session.command("import", "-window", session.windows["source"],
                str(args.output / "pending-withdrawal-window.png"), check=False)
            close["exit_code"] = None
            raise TimeoutError("Normal close stayed pending; see wire and host frame events")
        wait_for("native source window owner exited", lambda: process.poll() is not None)
        close["exit_code"] = process.returncode
        assert close["exit_code"] == 0
        wait_for("original Jsh generation closed", lambda: process_birth(shell["pid"]) != shell["start_ticks"])
        close["shell_generation_closed"] = True
        if args.close_diagnostic:
            if args.unsupported_x11_control:
                source_log = (session.root / "source.log").read_text(errors="replace")
                assert "X11 initial producer capabilities: precise_present=false" in source_log
                assert "EVA_CLOSE_TRACE withdrawal_accepted" in source_log
                events = [json.loads(line) for line in
                          (session.root / "relay-events.jsonl").read_text().splitlines()]
                kinds = [event["kind"] for event in events]
                assert "withdraw_intent" in kinds and "withdrawal_ready" in kinds
                assert kinds.index("withdraw_intent") < kinds.index("withdrawal_ready")
                assert not {"grant", "presented", "revoke", "retired"}.intersection(kinds)
                report.update(unsupported_x11=True, grant_absent=True, normal_exit_without_retirement=True)
                assert report['native_work_card_opened'], 'native work card did not open'
            report.update(passed=True, close_diagnostic=True, source_closed=True)
            return
        digest = hashlib.sha256(journal.read_bytes()).hexdigest()
        reopened = session.command(str(session.binaries["jsh"]), "context", "show", old["id"], "--json")
        assert json.loads(reopened.stdout)["execution"] == old

        session.launch_host(0, instance="reviewer")
        reviewer = RustCreationUI(session, "ember", instance="reviewer")
        views.append(reviewer)
        assert reviewer.pid != source.pid
        reviewer._locate("Eva")
        reviewer.open_work_card()
        reviewer._click_label("Continue in another window", "open_project_scope", scroll=True)
        reviewer._click_label("Shared project ID", "focus_project_scope", scroll=True)
        reviewer._type(mission_id)
        assert reviewer._copied_text() == mission_id
        reviewer._click_label("Use project scope", "bind_saved_mission", scroll=True)
        reviewer._click_label("Continue in another window", "close_project_scope", scroll=True)
        reviewer._click_label("Review a captured failure", "open_archive_review", scroll=True)

        def review_reference(value, action):
            left, top, right, _ = reviewer._locate("Review archived failure", scroll=True)
            reviewer._click_point((round((left + right) / 2), round(top - 17)), "focus_archive_reference")
            reviewer._keys("ctrl+a")
            reviewer._type(value)
            assert reviewer._copied_text() == value
            reviewer._click_label("Review archived failure", action, scroll=True)

        stale_reference = reference.rsplit("/", 1)[0] + f"/{old['started_at_ms'] + 1}"
        review_reference(stale_reference, "try_wrong_execution_generation")
        reviewer._locate("no available", scroll=True)
        assert not provider_log.exists() or not provider_log.read_text().strip()
        review_reference(reference, "open_exact_failure")
        reviewer._locate("Archived failed command output", scroll=True)
        assert not provider_log.exists() or not provider_log.read_text().strip()
        assert hashlib.sha256(journal.read_bytes()).hexdigest() == digest
        reviewer.screenshot("review-before-send")
        reviewer._editor("Question about these materials", "focus_review_question")
        question = "Explain why the reviewed command failed."
        reviewer._type(question)
        assert reviewer._copied_text() == question
        assert not provider_log.exists() or not provider_log.read_text().strip()
        reviewer._click_label("Send reviewed materials", "explicitly_send_review", scroll=True)

        def requests():
            return [json.loads(line) for line in provider_log.read_text().splitlines()] if provider_log.exists() else []

        [request] = wait_for("explicit simulated provider request", requests)
        packets = []
        for item in request["input"]:
            contents = item.get("content")
            if not isinstance(contents, list):
                continue
            for content in contents:
                if not isinstance(content, dict):
                    continue
                try:
                    data = json.loads(content.get("text", ""))
                except (ValueError, TypeError):
                    continue
                if isinstance(data, dict) and "untrusted_workspace_context" in data:
                    packets.append(data["untrusted_workspace_context"]["packet"])
        [packet] = packets
        assert packet["project_id"] == mission_id
        [material] = packet["materials"]
        assert material["kind"] == "Log" and FAILURE_MARKER in material["text"]
        assert f"Command: {old['command']}" in material["text"]
        assert f"Directory: {session.repository}" in material["text"]
        assert "Exit status: 7" in material["text"]
        assert material["source"]["event_id"] == old["id"]
        assert material["source"]["conversation"] == packet["conversation"]
        assert re.fullmatch(r"[0-9a-f]{64}", material["source"]["revision"])
        reviewer._locate("Native keys received", scroll=True)
        assert len(requests()) == 1
        assert hashlib.sha256(journal.read_bytes()).hexdigest() == digest
        after = workspace_call(workspace, {"InspectNative": {"id": task["id"]}})["Native"]["snapshot"]
        assert after["task"]["status"] == "created"
        report.update(passed=True, source_closed=True, source_reference=reference, mission=mission_id,
            source_task_status="created", provider_requests=1, zero_provider_before_send=True,
            verified_material_source=material["source"], stale_reference_rejected=True,
            execution_journal_unchanged=True)
    except Exception as error:
        report["error"] = repr(error)
        raise
    finally:
        for view in views:
            shutil.copytree(view.directory, args.output / view.instance)
        for log in session.root.glob("*.log"):
            shutil.copyfile(log, args.output / log.name)
        events = session.root / "relay-events.jsonl"
        if args.close_diagnostic and events.is_file():
            shutil.copyfile(events, args.output / events.name)
        session.close()
        (args.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "--passive-relay":
        raise SystemExit(passive_relay(Path(sys.argv[2]), Path(sys.argv[3])))
    main()
