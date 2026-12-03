#!/usr/bin/env python3
"""Pause a fixture-owned raw receiver, then execute the unchanged pinned probe."""
import argparse
import csv
import io
import hashlib
import json
import os
from pathlib import Path
import runpy
import sys
import termios
import time
import tty

MARKER = b'\r\nEMBER RECEIVER READY\r\n'


def marker_observed(rows):
    groups = {}
    for word in rows:
        key = tuple(word[k] for k in ('page_num', 'block_num', 'par_num', 'line_num'))
        groups.setdefault(key, []).append(word)
    matches = 0
    for words in groups.values():
        text = [w['text'] for w in sorted(words, key=lambda w: int(w['left']))]
        matches += sum(text[i:i+3] == ['EMBER', 'RECEIVER', 'READY'] for i in range(len(text)-2))
    if matches > 1:
        raise RuntimeError('Ambiguous native receiver paint marker')
    return matches == 1


def painted_marker(smoke, label):
    window = smoke.app_window()
    if smoke.app.poll() is not None or not window:
        raise RuntimeError('Owned Ember window exited before receiver paint')
    smoke.screenshot(label)
    original = smoke.out / (label + '.png')
    analysis = smoke.out / (label + '-gray-negate-2x.png')
    digest = hashlib.sha256(original.read_bytes()).hexdigest()
    # One fixed analysis of the same immutable native pixels; no OCR retries,
    # character repair, substring matching, or alternate parameter search.
    smoke.run(['convert', str(original), '-colorspace', 'Gray', '-negate', '-resize', '200%', str(analysis)])
    reply = smoke.run(['tesseract', str(analysis), 'stdout', '--psm', '11', 'tsv'],
                      capture_output=True, text=True)
    (smoke.out / (label + '.tsv')).write_text(reply.stdout)
    if (hashlib.sha256(original.read_bytes()).hexdigest() != digest
            or smoke.app.poll() is not None or smoke.app_window() != window):
        raise RuntimeError('Owned receiver pixels changed during analysis')
    return marker_observed(list(csv.DictReader(io.StringIO(reply.stdout), delimiter='\t', quoting=csv.QUOTE_NONE)))


def identity(fd):
    executable = os.stat('/proc/self/exe')
    return {'pid': os.getpid(), 'group': os.getpgrp(), 'foreground': os.tcgetpgrp(fd),
            'tty': os.ttyname(0), 'executable': [executable.st_dev, executable.st_ino]}


def publish(root, name, value):
    temporary = root / (name + '.tmp')
    temporary.write_text(json.dumps(value))
    temporary.replace(root / (name + '.json'))


def run(probe, expected_sha256, root, report):
    digest = lambda: hashlib.sha256(probe.read_bytes()).hexdigest()
    if digest() != expected_sha256:
        raise RuntimeError('Pinned alternate probe digest differs')
    root.mkdir(mode=0o700)
    with open('/dev/tty', 'r+b', buffering=0) as terminal:
        fd = terminal.fileno()
        saved = termios.tcgetattr(fd)
        owner = identity(fd)
        if owner['group'] != owner['foreground']:
            raise RuntimeError('Alternate fixture is not the foreground receiver')
        try:
            tty.setraw(fd)
            raw = termios.tcgetattr(fd)
            # No CPR is sent by this wrapper. A tiny paused output batch lets
            # the normal reader observe WouldBlock after the mode transition.
            terminal.write(MARKER)
            publish(root, 'ready', dict(owner=owner, probe_sha256=expected_sha256))
            deadline = time.monotonic() + 30
            while not (root / 'release').exists():
                if time.monotonic() >= deadline:
                    raise RuntimeError('Native receiver paint readiness deadline exhausted')
                time.sleep(.02)
            if identity(fd) != owner or termios.tcgetattr(fd) != raw or digest() != expected_sha256:
                raise RuntimeError('Pinned receiver changed before alternate probe')
            # Keep the same process/executable and idempotent raw mode. The
            # exact probe retains every original CPR, TUI and restoration check.
            sys.path.insert(0, str(probe.parent))
            sys.argv = [str(probe), '--host', 'ember', '--output', str(report)]
            runpy.run_path(str(probe), run_name='__main__')
        finally:
            termios.tcsetattr(fd, termios.TCSANOW, saved)
            publish(root, 'restored', {'termios_restored': termios.tcgetattr(fd) == saved,
                                       'receiver_identity_unchanged': identity(fd) == owner,
                                       'probe_sha256_unchanged': digest() == expected_sha256})


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--probe', type=Path, required=True)
    parser.add_argument('--sha256', required=True)
    parser.add_argument('--state', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    run(args.probe.resolve(strict=True), args.sha256, args.state, args.output)
