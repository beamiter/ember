#!/usr/bin/env python3
"""Real private Ember egui plan authoring/review/retirement through native input."""
import argparse
import csv
import hashlib
import io
import json
import os
from pathlib import Path
import sys
import time
from types import SimpleNamespace

p = argparse.ArgumentParser(description=__doc__)
for name in ("binary", "daemon", "wm", "coordinator-source", "output"):
    p.add_argument("--" + name, type=Path, required=True)
p.add_argument("--ocr", type=Path, default=Path("/usr/bin/tesseract"))
a = p.parse_args()
a.output.mkdir(mode=0o700, parents=True, exist_ok=False)
sys.dont_write_bytecode = True
sys.path.insert(0, str(a.coordinator_source / "tests"))
from native_windows import NativeSession
from native_eva_task_restart import match_words
from native_eva_graphical_api import wire_frames
from PIL import Image, ImageOps

session = NativeSession(SimpleNamespace(host=[("ember", a.binary)], daemon=a.daemon, wm=a.wm,
    shell=None, renderer="cairo", compositor="glx", screen="1600x1050", frame_sync=True,
    task_canvas=False, performance_run=True))
report = dict(passed=False, scope=__doc__, binaries=session.binary_hashes,
    driver_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest(), root=str(session.root))
wire = a.output / "coordinator-ipc.strace"
window = None
scroll_point = None


def wait(label, read, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = read()
        if value:
            return value
        time.sleep(.1)
    raise RuntimeError("Timed out waiting for " + label)


def capture(name="current"):
    image = a.output / (name + ".png")
    session.command("import", "-window", window, str(image))
    return image


def words():
    image = capture()
    pixels = a.output / "ocr.png"
    with Image.open(image) as source:
        gray = ImageOps.autocontrast(ImageOps.invert(ImageOps.grayscale(source)))
        gray.resize((source.width * 2, source.height * 2)).save(pixels)
    result = session.command(str(a.ocr), str(pixels), "stdout", "--psm", "11", "-c", "tessedit_create_tsv=1", timeout=10)
    return list(csv.DictReader(io.StringIO(result.stdout), delimiter="\t"))


def control_point(rows, label):
    exact = match_words(rows, label, False)
    if exact:
        return exact
    target = "".join(character.casefold() for character in label if character.isalnum())
    lines = {}
    for row in rows:
        if row["level"] == "5" and row["text"].strip():
            lines.setdefault((row["block_num"], row["par_num"], row["line_num"]), []).append(row)
    for line in lines.values():
        for start in range(len(line)):
            text = ""
            for end in range(start, min(len(line), start + len(label.split()) + 1)):
                text += "".join(character.casefold() for character in line[end]["text"] if character.isalnum())
                if text == target:
                    span = line[start:end + 1]
                    left = min(int(row["left"]) for row in span)
                    top = min(int(row["top"]) for row in span)
                    right = max(int(row["left"]) + int(row["width"]) for row in span)
                    bottom = max(int(row["top"]) + int(row["height"]) for row in span)
                    return (left + right) // 2, (top + bottom) // 2
    return None


def locate(label, scroll=True):
    for attempt in range(20 if scroll else 1):
        point = control_point(words(), label)
        if point:
            return point[0] // 2, point[1] // 2
        if not scroll or scroll_point is None:
            break
        session.command("xdotool", "mousemove", "--window", window, *map(str, scroll_point), "click", "--repeat", "4", "5")
        if attempt == 9:
            session.command("xdotool", "click", "--repeat", "40", "4")
        time.sleep(.05)
    raise RuntimeError("Visible native control missing: " + label)


def click(label):
    x, y = locate(label)
    session.command("xdotool", "mousemove", "--window", window, str(x), str(y), "click", "1")
    time.sleep(.12)
    return x, y


def field(label, value):
    x, y = locate(label)
    session.command("xdotool", "mousemove", "--window", window, str(x), str(y + 25), "click", "1")
    session.command("xdotool", "key", "--clearmodifiers", "ctrl+a")
    session.command("xdotool", "type", "--clearmodifiers", "--delay", "1", value)
    time.sleep(.1)


def frames():
    if not wire.exists():
        return []
    return [frame for _, _, frame in wire_frames(wire.read_text(errors="replace").splitlines())]


try:
    session.start_display()
    profile = session.root / "profile"
    session.daemon = session.launch("daemon", ["/usr/bin/strace", "-f", "-yy", "-s", "65536",
        "-e", "trace=recvfrom,sendto,read,write", "-o", str(wire), str(session.binaries["jcompaniond"]), str(profile)])
    wait("coordinator socket", (session.root / "eva.sock").is_socket)
    session.launch_host(0, instance="ember")
    session.focus("ember")
    window = session.windows["ember"]
    time.sleep(1)
    wait("native Eva toggle", lambda: match_words(words(), "Eva", False))
    click("Eva")
    header = wait("native Eva card", lambda: match_words(words(), "Settings", False))
    scroll_point = (header[0] // 2, header[1] // 2 + 120)
    click("Continue in another window")
    # The existing project-scope input is immediately below its explanatory
    # label and above its explicit native action.
    x, y = locate("Use project scope")
    session.command("xdotool", "mousemove", "--window", window, str(x), str(y - 25), "click", "1")
    session.command("xdotool", "type", "--clearmodifiers", "--delay", "1", "ember-plan-native-fixture")
    click("Use project scope")
    click("Continue in another window")
    click("Project plans")
    click("Refresh plans")
    click("Author a plan")
    field("Plan task ID", "build")
    field("Plan task goal", "Build the reviewed fixture")
    click("Add task")
    field("Plan task ID", "verify")
    field("Plan task goal", "Verify the reviewed fixture")
    field("Plan dependencies", "build")
    click("Add task")
    capture("authored-plan")
    click("Save plan")
    wait("saved native plan", lambda: any(frame.get("type") == "plan_result" and frame.get("status") == "plan_saved" for frame in frames()))
    click("Review plan")
    wait("bounded execution proof", lambda: any(frame.get("type") == "plan_proof_page" for frame in frames()))
    capture("reviewed-plan")
    creates = [frame for frame in frames() if frame.get("type") == "plan_create"]
    assert len(creates) == 1
    graph = json.loads(creates[0]["plan_json"])
    assert [node["id"] for node in graph["tasks"]] == ["build", "verify"]
    assert graph["tasks"][1]["dependencies"] == ["build"]
    assert creates[0]["context"]["project_id"] == "ember-plan-native-fixture"
    assert not any(frame.get("type") in ("dialogue_start", "cognition_proposal_approve", "plan_approve_selected") for frame in frames())

    click("Confirm retirement of reviewed plan")
    click("Retire plan")
    wait("exact reviewed retirement", lambda: any(frame.get("type") == "plan_result" and frame.get("status") == "plan_retired" for frame in frames()))
    assert json.loads((profile / "plans.json").read_text())["plans"] == {}
    operations = profile / "operations.json"
    assert not operations.exists() or not json.loads(operations.read_text())["records"]
    capture("retired-plan")
    report.update(passed=True, graph=graph, context=creates[0]["context"], provider_requests=0,
        checks=["native project scope", "native authoring and dependency", "saved catalog and detailed proof review", "explicit exact retirement", "no task dispatch"])
except Exception as error:
    report["error"] = repr(error)
    if window:
        capture("failure")
    raise
finally:
    session.close()
    (a.output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
