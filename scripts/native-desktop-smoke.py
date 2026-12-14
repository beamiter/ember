#!/usr/bin/env python3
"""Real compositor/PTY smoke. No synthetic application messages or guard bypasses.

Requires an installed Ember binary. Isolated HOME/XDG dirs and compositor ensure
clipboard contents are synthetic. Failure retains logs/screenshots/transcripts.
The Settings driver uses rendered labels and saved configuration as independent
oracles. This initial gate is not full E11/E05 completion.
"""
import argparse
import importlib.util
import csv
import io
import tomllib
import xml.etree.ElementTree as ET
import hashlib
import json
import os
from pathlib import Path
import shlex
import select
import subprocess
import tempfile
import time


def wait_for(test, label, timeout=30):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        value = test()
        if value:
            return value
        time.sleep(0.1)
    raise RuntimeError('Timed out: ' + label)


def sentinel_command(sentinel):
    # The displayed command must not depend on the artifact directory length:
    # an extra wrapped row moves the native pixel/OCR fixture's live baseline.
    # The destination is inherited by the real shell, not injected into the app.
    return "printf '%s:%s:%s\\n' " + shlex.quote(sentinel) + ' "$$" "$(tty)" >> "$EMBER_SMOKE_SENTINELS"'


def presentation_mode(value):
    """Current public presentation, including the persisted legacy alias."""
    value = {'normal': 'block', 'vte': 'shell'}.get(value, value)
    if value in ('shell', 'block', 'unified', 'chat'):
        return value
    raise RuntimeError('Unknown terminal presentation: ' + str(value))


def expected_sentinels(alternate_probe):
    expected = ['normal-typed', 'normal-paste', 'chat-switched', 'chat-switched-paste',
                'block-switched', 'block-switched-paste',
                'split-right', 'split-left-return', 'split-right-return']
    if alternate_probe:
        expected[1:1] = ['alternate-before-peer', 'alternate-returned-peer']
    return expected


SETTINGS_OCR_SCALE = 2

def settings_physical_word(row):
    """Map the single fixed 2x OCR observation back to covering native pixels."""
    x, y, width, height = (int(row[key]) for key in ('left', 'top', 'width', 'height'))
    if min(x, y) < 0 or min(width, height) <= 0:
        raise RuntimeError('Invalid scaled Settings OCR word')
    scale = SETTINGS_OCR_SCALE
    left, top = x // scale, y // scale
    right, bottom = (x + width + scale - 1) // scale, (y + height + scale - 1) // scale
    return dict(row, left=str(left), top=str(top), width=str(right-left), height=str(bottom-top))


def settings_advanced_tab(words, *, reference_shell_fixture):
    """Find Advanced only on its unique, independently anchored Settings tab row."""
    def shares_row(row, anchor):
        return max(int(row['top']), int(anchor['top'])) < min(
            int(row['top']) + int(row['height']),
            int(anchor['top']) + int(anchor['height']))
    framing = "‘’'\".,:;()[]"
    anchors = []
    if reference_shell_fixture:
        appearance = [r for r in words if r['text'] == 'Appearance']
        assert len(appearance) == 1, ('ambiguous Appearance tab anchor', appearance)
        # Rounded selected-tab framing can be captured as peripheral OCR
        # punctuation. Strip only the same framing allowed for Advanced;
        # spelling, case, same-row placement and uniqueness remain exact.
        font = [r for r in words if r['text'].strip(framing) == 'Font'
                and shares_row(r, appearance[0])]
        assert len(font) == 1, ('ambiguous Font tab-row anchor', font)
        anchors = [appearance[0], font[0]]
    else:
        for label in ('Appearance', 'Remote'):
            matches = [r for r in words if r['text'] == label]
            assert len(matches) == 1, ('ambiguous tab anchor', label, matches)
            anchors.append(matches[0])
    rows = [r for r in words if r['text'].strip(framing).casefold() == 'advanced'
            and all(shares_row(r, anchor) for anchor in anchors)]
    assert len(rows) == 1, ('ambiguous or absent Advanced tab', rows)
    return rows[0]


def settings_mode_selector(rows, current):
    """Exact mode value beside the Settings label, never the window title."""
    def bounds(row):
        x, y, w, h = (int(row[k]) for k in ('left', 'top', 'width', 'height'))
        if min(w, h) <= 0:
            raise RuntimeError('Invalid Settings OCR word bounds')
        return x, y, w, h
    def same_row(a, b):
        _, ay, _, ah = bounds(a)
        _, by, _, bh = bounds(b)
        return max(ay, by) < min(ay + ah, by + bh) and abs((2*ay + ah) - (2*by + bh)) <= 10
    # This observation is made after selecting Advanced. Its own section
    # heading scopes the mode field; unrelated tabs are not field anchors.
    headings = [(a, b) for a in rows for b in rows
                if a['text'] == 'Advanced' and b['text'] == 'Settings'
                and same_row(a, b)
                and 0 <= bounds(b)[0] - (bounds(a)[0] + bounds(a)[2]) <= min(bounds(a)[3], bounds(b)[3])]
    if len(headings) != 1:
        raise RuntimeError('Missing or ambiguous Advanced Settings section heading')
    heading, suffix = headings[0]
    hx, hy, _, hh = bounds(heading)
    heading_bottom = max(hy + hh, bounds(suffix)[1] + bounds(suffix)[3])
    labels = [(a, b) for a in rows for b in rows
              if (a['text'], b['text']) in (('Terminal', 'mode'), ('New', 'tab'))
              and heading_bottom < bounds(a)[1] <= heading_bottom + 32 * max(hh, bounds(suffix)[3])
              and abs(bounds(a)[0] - hx) <= max(hh, bounds(a)[3])
              and same_row(a, b)
              and 0 <= bounds(b)[0] - (bounds(a)[0] + bounds(a)[2]) <= min(bounds(a)[3], bounds(b)[3])]
    if len(labels) != 1:
        raise RuntimeError('Missing or ambiguous Settings new-tab mode label')
    label = labels[0][1]
    x, _, w, h = bounds(label)
    # The four-mode UI prints the shortcut between New tab and its value.
    # Match the two exact label words without using OCR of the key chord.
    minimum, maximum = (6, 14) if label['text'] == 'tab' else (0, 4)
    values = [r for r in rows if r['text'] == current and same_row(r, label)
              and minimum * h <= bounds(r)[0] - (x + w) <= maximum * h]
    if len(values) != 1:
        raise RuntimeError('Missing or ambiguous Settings mode value')
    return values[0]


def settings_mode_popup(rows, selector, mode):
    """Exact current presentation in the popup below its observed field."""
    name = presentation_mode(mode).title()
    x, y, width, height = (int(selector[k]) for k in ('left', 'top', 'width', 'height'))
    if min(width, height) <= 0:
        raise RuntimeError('Invalid native Settings selector bounds')
    matches = [r for r in rows if r['text'] == name
               and abs(int(r['left']) - x) <= 100
               and y + height <= int(r['top']) <= y + 14 * height]
    if len(matches) != 1:
        raise RuntimeError('Missing or ambiguous native mode popup item')
    return matches[0]


def settings_mode_popup_region(selector, owned, *, choices=2):
    """Crop the existing admissible popup area from its observed selector.

    The original target predicate remains authoritative. A symmetric100px
    horizontal allowance comes from that predicate, and two selector-word
    widths preserve full option words after their admissible left edge.
    """
    x, y, width, height = (int(selector[k]) for k in ('left', 'top', 'width', 'height'))
    if min(width, height) <= 0:
        raise RuntimeError('Invalid native Settings selector bounds')
    region = dict(x=x-100, y=y+height, width=200+2*width, height=(1 + 3 * choices) * height)
    if (region['x'] < owned['x'] or region['y'] < owned['y'] or
            region['x']+region['width'] > owned['x']+owned['width'] or
            region['y']+region['height'] > owned['y']+owned['height']):
        raise RuntimeError('Settings popup region outside owned surface')
    return region


def merge_settings_ocr_rows(primary, additional):
    """Legacy comparison: exact boxes only, never a production popup vote."""
    result = list(primary)
    seen = {(r['text'],) + tuple(int(r[k]) for k in ('left','top','width','height')) for r in primary}
    additional_seen = set()
    for row in additional:
        key = (row['text'],) + tuple(int(row[k]) for k in ('left','top','width','height'))
        if key in additional_seen:
            raise RuntimeError('Duplicate native Settings popup OCR row')
        additional_seen.add(key)
        if key not in seen:
            result.append(row)
            seen.add(key)
    return result


def registered_settings_popup_rows(rows, region):
    """One preselected native popup/PSM owns the action observation.

    Whole-image OCR remains a separate diagnostic. It must not duplicate a
    physical item merely because segmentation moves its word box. Every word
    from the one authoritative pass must remain inside its independently
    registered native border; duplicate rows are never silently collapsed.
    """
    if (region is None or any(type(region.get(key)) is not int for key in ('x', 'y', 'width', 'height'))
            or min(region['x'], region['y']) < 0 or min(region['width'], region['height']) <= 0):
        raise RuntimeError('Missing or invalid registered native Settings popup')
    result, seen = [], set()
    for row in rows:
        try:
            text = row['text']
            x, y, width, height = (int(row[key]) for key in ('left', 'top', 'width', 'height'))
            if (not isinstance(text, str) or not text.strip() or min(width, height) <= 0
                    or x < region['x'] or y < region['y']
                    or x + width > region['x'] + region['width']
                    or y + height > region['y'] + region['height']):
                raise ValueError('word crosses registered popup')
        except (KeyError, TypeError, ValueError) as error:
            raise RuntimeError('Settings popup OCR crosses registered crop or is malformed') from error
        key = (text, x, y, width, height)
        if key in seen:
            raise RuntimeError('Duplicate native Settings popup OCR row')
        seen.add(key)
        result.append(row)
    return result


# Current opaque Settings menu registration. This is the exact owned body,
# not a tolerant search for translucent strokes over changing background text.
SETTINGS_GLASS_POPUP_PROVENANCE = {
    'source_commit': '913207036767934bbd71594eea5eb8b3e1c49bd7',
    'source_run': 41957479521, 'source_artifact': 13384654682,
    'source_image': 'x11/chat-mode-menu.png',
    'source_image_sha256': '5cafe3ed3d82991668a4c90acc10901f334ccfc6577936b10aa8c05aab08866a',
    'source_binary_sha256': '4af96b57fc80e94380c8add3780ceef7827e541a6d12d8cfb1047808a6d61a93',
    'selector_source': 'x11/chat-mode-selector.png',
    'selector_source_sha256': '99736efe6863310b7c9051674185faf9a4f25f4aef5420ac1ee8cc1ee21a34a2',
    'cross_backend_image': 'wayland/chat-mode-menu.png',
    'cross_backend_image_sha256': '6e5b40097f7b028ec128e5683aa2be6b5ac1111ff739572959f1b17412d190b8',
    'selected_source_commit': '80920cf6ad9924b3283a44af3d1c4e4537663ee3',
    'selected_source_artifact': 13387780628,
    'selected_source_image': 'x11/block-mode-menu.png',
    'selected_source_sha256': '8e992efa4dfde01a8021e17230454ab35d8a4a983fa87ebf875e7576ca7f21b7',
    'selector_observer': 'strict native OCR selector',
    'measured_body': {'x': 475, 'y': 585, 'width': 98, 'height': 67},
    'scope': 'Exact opaque body in the selector-bound native menu domain; not its translucent border',
}


def settings_popup_profile_metadata(native_ui_profile):
    if native_ui_profile == 'legacy-reference':
        return {'profile': native_ui_profile, 'border_rgb': [60, 60, 60],
                'minimum_contiguous_rows': '2 * selector height'}
    if native_ui_profile == 'glass-v1':
        return {'profile': native_ui_profile, 'popup_revision': 'four-modes-v4',
                'body_rgb': [16, 24, 37], 'selected_rgb': [45, 63, 94], 'body_width': 98,
                'minimum_height': '2 * selector height', 'minimum_body_density': 0.8,
                'observed_four_mode_body': {'width': 98, 'height': 137},
                'legacy_calibration': SETTINGS_GLASS_POPUP_PROVENANCE.copy()}
    raise RuntimeError('Unknown native Settings popup observation profile')


def glass_settings_mode_popup_plane(pixels, region, selector):
    """Find one exact opaque menu body in the preregistered selector domain.

    The native body is 98 physical pixels wide at the fixture's default font
    and scale. Its connected exact-color surface must straddle the selector,
    start below it, and densely fill at least two selector heights. Translucent
    edge pixels, words, fuzzy colors and prior palettes cannot identify a menu.
    The selected row uses its exact production fill inside the connected body;
    it is not counted as a missing-body hole or selected by its text.
    """
    from PIL import Image, ImageChops, ImageDraw
    import re
    width, height = region['width'], region['height']
    if len(pixels) != width * height * 3:
        raise RuntimeError('Invalid Settings popup RGB size')
    minimum = 2 * int(selector['height'])
    if minimum <= 0:
        raise RuntimeError('Invalid native Settings selector height')
    center = int(selector['left']) + int(selector['width']) / 2
    selector_bottom = int(selector['top']) + int(selector['height'])
    surface = Image.frombytes('RGB', (width, height), pixels)
    channels = ImageChops.difference(surface, Image.new('RGB', surface.size, (16,24,37))).split()
    mask = ImageChops.lighter(ImageChops.lighter(channels[0], channels[1]), channels[2]).point([255] + [0] * 255)
    selected_channels = ImageChops.difference(surface, Image.new('RGB', surface.size, (45,63,94))).split()
    selected = ImageChops.lighter(ImageChops.lighter(selected_channels[0], selected_channels[1]), selected_channels[2]).point([255] + [0] * 255)
    painted = ImageChops.lighter(mask, selected)
    raw = mask.tobytes()
    planes = []
    for y in range(height):
        for run in re.finditer(b'\xff{24,}', raw[y*width:(y+1)*width]):
            seed = (run.start(), y)
            if mask.getpixel(seed) != 255:
                continue
            ImageDraw.floodfill(mask, seed, 128, thresh=0)
            component = mask.point([255 if value == 128 else 0 for value in range(256)])
            left, top, right, bottom = component.getbbox()
            area = (right-left) * (bottom-top)
            if (right-left == 98 and bottom-top >= minimum
                    and region['x']+left < center < region['x']+right
                    and region['y']+top >= selector_bottom
                    and painted.crop((left,top,right,bottom)).histogram()[255] >= area * 0.8):
                planes.append(dict(x=region['x']+left, y=region['y']+top,
                                   width=right-left, height=bottom-top))
            mask.paste(0, mask=component)
    if len(planes) > 1:
        raise RuntimeError('Ambiguous native Settings popup body plane')
    return planes[0] if planes else None


def settings_mode_popup_plane(pixels, region, selector, native_ui_profile='legacy-reference'):
    """Measure the registered profile's native border plane, never its words."""
    settings_popup_profile_metadata(native_ui_profile)  # Reject unknown profiles.
    if native_ui_profile == 'glass-v1':
        return glass_settings_mode_popup_plane(pixels, region, selector)
    width, height = region['width'], region['height']
    if len(pixels) != width*height*3:
        raise RuntimeError('Invalid Settings popup RGB size')
    minimum = 2*int(selector['height'])
    center = int(selector['left'])+int(selector['width'])/2
    runs=[]
    for x in range(width):
        start=None
        for y in range(height+1):
            border = y<height and pixels[(y*width+x)*3:(y*width+x)*3+3]==bytes((60,60,60))
            if border and start is None:start=y
            if not border and start is not None:
                if y-start>=minimum:runs.append((x,start,y))
                start=None
    planes=[]
    for left in runs:
        for right in runs:
            top=max(left[1],right[1]);bottom=min(left[2],right[2])
            if (region['x']+left[0]<center<region['x']+right[0] and
                    right[0]-left[0]+1>=int(selector['width']) and bottom-top>=minimum):
                planes.append(dict(x=region['x']+left[0],y=region['y']+top,
                                   width=right[0]-left[0]+1,height=bottom-top))
    if len(planes)>1:raise RuntimeError('Ambiguous native Settings popup border plane')
    return planes[0] if planes else None


class Smoke:
    def __init__(self, binary, backend, out):
        self.binary, self.backend, self.out = binary, backend, out
        self.processes = []
        self.logs = []
        (out / 'ocr-execution.json').write_text(json.dumps({
            'program': 'tesseract', 'environment': {'OMP_THREAD_LIMIT': '1'},
            'per_process_timeout_seconds': 30, 'timeout_retries': 0,
            'scope': 'OCR observer only; application and compositor environment unchanged'}, indent=2))
        # The unified native workspace is now the product UI, not an opt-in
        # screenshot fixture. Historical observer functions remain separately
        # testable, but real Settings input uses its owned current surface.
        self.reference_shell_fixture = True
        # Explicit current observation profile. Historical observer unit
        # fixtures keep their legacy default; no old palette is auto-admitted.
        self.native_ui_profile = 'glass-v1'
        self.env = os.environ.copy()
        for name in ('DISPLAY', 'WAYLAND_DISPLAY', 'SWAYSOCK', 'DBUS_SESSION_BUS_ADDRESS'):
            self.env.pop(name, None)
        home = out / 'home'
        # Artifact paths may exceed the Unix-domain socket limit. The actual
        # compositor/Vim transport stays short, private, and owned by this run.
        self._runtime = tempfile.TemporaryDirectory(prefix='ember-native-', dir='/tmp')
        runtime = Path(self._runtime.name)
        (out / 'native-runtime.json').write_text(json.dumps({
            'path': str(runtime), 'path_bytes': len(os.fsencode(runtime)),
            'removed_after_cleanup': False}, indent=2))
        home.mkdir()
        for key, suffix in [('HOME', ''), ('XDG_CONFIG_HOME', '.config'),
                            ('XDG_DATA_HOME', '.local/share'), ('XDG_STATE_HOME', '.local/state'),
                            ('XDG_CACHE_HOME', '.cache')]:
            self.env[key] = str(home / suffix)
        self.env.update(EMBER_SMOKE_SHELL_TRACE=str(out / 'synthetic-shell-trace.log'), XDG_RUNTIME_DIR=str(runtime), LIBGL_ALWAYS_SOFTWARE='1',
                        WGPU_BACKEND='vulkan', RUST_LOG='info,wgpu_core=warn,wgpu_hal=info,ember::clipboard_route=debug,egui_winit=trace',
                        EMBER_SMOKE_CAPTURE=str(Path(__file__).with_name('native-pty-capture.py').resolve()),
                        EMBER_SMOKE_RAW_ROOT=str(out / 'raw-pty'))
        config = home / '.config/ember'
        config.mkdir(parents=True)
        config.chmod(0o700)
        self.config = config / 'config.toml'
        (home / '.bash_profile').write_text(r"""export HISTFILE=/dev/null
exec 9>>"$EMBER_SMOKE_SHELL_TRACE"
BASH_XTRACEFD=9
set -x
# Public OSC 133 bash integration documented in Ember's README. No private
# authentication token or foreground guard is overridden by this fixture.
__ember_smoke_prompt() {
    local status=$?
    if [[ ${__ember_smoke_seen:-0} == 1 ]]; then printf '\e]133;D;%s\a' "$status"; fi
    __ember_smoke_seen=1
}
rawcheck() { EMBER_SMOKE_RAW_OUT="$EMBER_SMOKE_RAW_ROOT/$1" python3 "$EMBER_SMOKE_CAPTURE"; }
PROMPT_COMMAND=__ember_smoke_prompt
PS0=$'\e]133;C\a'
PS1='\[\e]133;A\a\]EMBER_SMOKE> \[\e]133;B\a\]'
""")
        self.transcript = out / 'shell-sentinels.txt'
        self.env['EMBER_SMOKE_SENTINELS'] = str(self.transcript)

    def run(self, args, *, timeout=30, **kwargs):
        # Pin OCR CPU concurrency on small hosted runners. OpenMP workers must
        # not compete with the real software-rendered application/compositor.
        # This changes no OCR input, PSM, output predicate or 30-second bound.
        env = dict(self.env)
        if args and Path(args[0]).name == 'tesseract':
            env['OMP_THREAD_LIMIT'] = '1'
        return subprocess.run(args, env=env, check=True, timeout=timeout, **kwargs)

    def spawn(self, args, label, **options):
        log = open(self.out / (label + '.log'), 'w')
        self.logs.append(log)
        proc = subprocess.Popen(args, env=self.env, stdout=log, stderr=log, **options)
        self.processes.append(proc)
        return proc

    def start_desktop(self):
        if self.backend == 'x11':
            spec = importlib.util.spec_from_file_location('native_x11', Path(__file__).with_name('native-x11-display.py'))
            display = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(display)
            display.start_xvfb(self.spawn, self.env, self.out,
                               getattr(self, 'x11_screen', '1280x900x24'))
            # Stock Openbox grabs Ctrl+Alt+Left/Right for desktop switching.
            # Keep the real Ember pane shortcuts; remove only those conflicting
            # test-WM bindings, with the original and effective config recorded.
            original = Path('/etc/xdg/openbox/rc.xml').read_bytes()
            (self.out / 'openbox-system-rc.xml').write_bytes(original)
            config = ET.fromstring(original)
            ns = {'ob': 'http://openbox.org/3.4/rc'}
            keyboard = config.find('ob:keyboard', ns)
            assert keyboard is not None, 'Openbox keyboard configuration absent'
            for chord in ('C-A-Left', 'C-A-Right'):
                matches = [node for node in keyboard.findall('ob:keybind', ns)
                           if node.get('key') == chord]
                assert len(matches) == 1, ('Openbox conflict absent or ambiguous', chord)
                actions = matches[0].findall('ob:action', ns)
                assert len(actions) == 1 and actions[0].get('name') == 'GoToDesktop'
                keyboard.remove(matches[0])
            wm_config = self.out / 'openbox-test-rc.xml'
            ET.ElementTree(config).write(wm_config, encoding='utf-8', xml_declaration=True)
            manager = self.spawn(['openbox', '--sm-disable', '--config-file', str(wm_config)], 'openbox')
            def wm_ready():
                assert manager.poll() is None, 'Openbox exited during startup; see openbox.log'
                reply = subprocess.run(['xprop', '-root', '_NET_SUPPORTING_WM_CHECK'],
                                       env=self.env, capture_output=True, text=True, timeout=3)
                (self.out / 'openbox-readiness.txt').write_text(reply.stdout + reply.stderr)
                return reply.returncode == 0 and 'window id # 0x' in reply.stdout
            wait_for(wm_ready, 'Openbox EWMH readiness')
        else:
            cfg = self.out / 'sway.conf'
            cfg.write_text('xwayland disable\noutput * resolution 1280x900\nseat seat0 fallback true\nfocus_follows_mouse no\n')
            self.env.update(WLR_BACKENDS='headless', WLR_RENDERER='pixman', WLR_LIBINPUT_NO_DEVICES='1', WLR_HEADLESS_OUTPUTS='1')
            # This is a disposable Pixman/headless compositor, independent of
            # any installed host GPU driver or the user's desktop session.
            server = self.spawn(['sway', '--unsupported-gpu', '-d', '-c', str(cfg)], 'sway')
            runtime = Path(self.env['XDG_RUNTIME_DIR'])
            sock = wait_for(lambda: next((p for p in runtime.glob('wayland-*') if p.is_socket()), None), 'Wayland socket')
            self.env['WAYLAND_DISPLAY'] = sock.name.removesuffix('.lock')
            ipc = wait_for(lambda: next(runtime.glob('sway-ipc.*.sock'), None), 'Sway IPC')
            self.env['SWAYSOCK'] = str(ipc)
            assert server.poll() is None
            helper = os.environ.get('EMBER_POINTER_HELPER')
            assert helper, 'Wayland requires the persistent protocol pointer helper'
            log = open(self.out / 'pointer.log', 'w')
            self.logs.append(log)
            self.pointer = subprocess.Popen([helper], env=self.env, stdin=subprocess.PIPE,
                                            stdout=subprocess.PIPE, stderr=log, text=True)
            self.processes.append(self.pointer)
            self.pointer_ack('ready')
        time.sleep(1)

    def key(self, key, modifiers=()):
        if self.backend == 'x11':
            self.run(['xdotool', 'key', '--clearmodifiers', '+'.join((*modifiers, key))])
        else:
            # Each wtype invocation hotplugs a new virtual keyboard. Allow
            # compositor capability/focus events to reach the app before input.
            args = ['wtype', '-s', '250']
            for mod in modifiers:
                args += ['-M', mod]
            args += ['-k', key]
            for mod in reversed(modifiers):
                args += ['-m', mod]
            args += ['-s', '50']
            self.run(args)
        time.sleep(0.15)

    def text(self, text):
        if self.backend == 'x11':
            self.run(['xdotool', 'type', '--clearmodifiers', '--delay', '8', '--', text])
        else:
            self.run(['wtype', '-s', '250', '-d', '8', '--', text])

    def screenshot(self, name):
        target = str(self.out / (name + '.png'))
        if self.backend == 'x11':
            self.run(['import', '-window', 'root', target])
        else:
            self.run(['grim', target])

    def command(self, sentinel, paste=False):
        command = sentinel_command(sentinel)
        if paste:
            self.own_clipboard(command, sentinel)
            self.key('v', ('ctrl', 'shift'))
        else:
            self.text(command)
        if paste:
            time.sleep(2.5)
        self.screenshot(sentinel + '-before-enter')
        self.key('Return')
        wait_for(lambda: self.transcript.exists() and any(line.startswith(sentinel + ':') for line in self.transcript.read_text().splitlines()),
                 'PTY sentinel ' + sentinel)
        # The command must execute exactly once; this does not simulate IME composition.
        time.sleep(0.3)
        matches = [line for line in self.transcript.read_text().splitlines() if line.startswith(sentinel + ':')]
        assert len(matches) == 1, matches
        return matches[0].split(':', 1)[1]

    def app_window(self):
        if self.backend == 'x11':
            result = subprocess.run(['xdotool', 'search', '--onlyvisible', '--pid', str(self.app.pid)],
                                    env=self.env, text=True, capture_output=True, timeout=3)
            if result.returncode == 0 and result.stdout.strip():
                windows = result.stdout.splitlines()
                assert len(windows) == 1, ('ambiguous app windows', windows)
                window = windows[0]
                metadata = self.run(['xprop', '-id', window, 'WM_CLASS', '_NET_WM_PID'], capture_output=True, text=True)
                (self.out / 'x11-window.txt').write_text(metadata.stdout)
                self.run(['xdotool', 'windowactivate', '--sync', window])
                return window
            return None
        result = subprocess.run(['swaymsg', '-t', 'get_tree', '-r'], env=self.env, text=True, capture_output=True, timeout=3)
        if result.returncode:
            return None
        tree = json.loads(result.stdout)
        (self.out / 'sway-tree.json').write_text(result.stdout)
        def find(node):
            if node.get('app_id') == 'io.github.beamiter.ember':
                return node['id']
            for child in node.get('nodes', []) + node.get('floating_nodes', []):
                hit = find(child)
                if hit:
                    return hit
        found = find(tree)
        if found:
            self.run(['swaymsg', '[con_id=' + str(found) + ']', 'focus'])
        return found

    def pointer_ack(self, expected):
        ready, _, _ = select.select([self.pointer.stdout], [], [], 5)
        assert ready, 'Pointer protocol helper response timed out'
        response = self.pointer.stdout.readline().strip()
        assert response == expected, ('Pointer helper failed', response)

    def park_pointer(self):
        """Move without clicking into the verified output's non-client corner."""
        if self.backend != 'wayland':
            raise RuntimeError('IME pointer parking requires its Wayland fixture')
        if self.app.poll() is not None:
            raise RuntimeError('Ember exited before pointer parking')
        spec = importlib.util.spec_from_file_location('pointer_visual', Path(__file__).with_name('native-ime-visual.py'))
        visual = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(visual)
        outputs = json.loads(self.run(['swaymsg', '-t', 'get_outputs', '-r'],
                                      capture_output=True, text=True).stdout)
        active = [item for item in outputs if item.get('active')]
        if (len(active) != 1 or active[0].get('rect') != visual.OUTPUT_RECT
                or active[0].get('scale') != 1 or active[0].get('transform') != 'normal'):
            raise RuntimeError('Pointer parking requires the verified scale-one output')
        tree = json.loads(self.run(['swaymsg', '-t', 'get_tree', '-r'],
                                   capture_output=True, text=True).stdout)
        owned = visual.owned_rectangle(tree, self.app.pid)
        output = active[0]['rect']; rect = owned['rect']
        x, y = output['x'], output['y']
        if rect['x'] <= x < rect['x'] + rect['width'] and rect['y'] <= y < rect['y'] + rect['height']:
            raise RuntimeError('No verified non-client pointer parking corner')
        self.pointer.stdin.write(f"move {x} {y} {output['width']} {output['height']}\n")
        self.pointer.stdin.flush()
        self.pointer_ack('done')
        (self.out / 'ime-pointer-park.json').write_text(json.dumps(
            {'position': {'x': x, 'y': y}, 'output': output, 'owned': owned,
             'motion_only': True, 'roundtrip_acknowledged': True}, indent=2))

    def click(self, x, y):
        if self.backend == 'x11':
            self.run(['xdotool', 'mousemove', '--sync', str(x), str(y), 'click', '1'])
        else:
            # Stage one has a single 1280x900 output at scale 1. Protocol
            # absolute coordinates have explicit extents, unlike IPC cursor
            # movement on a seat with no pointer capability.
            self.pointer.stdin.write(f'click {x} {y} 1280 900\n')
            self.pointer.stdin.flush()
            self.pointer_ack('done')
        time.sleep(0.3)

    def words(self, label, psm=11, capture=True):
        if capture:
            self.screenshot(label)
        result = self.run(['tesseract', str(self.out / (label + '.png')), 'stdout',
                           '--psm', str(psm), 'tsv'], capture_output=True, text=True)
        suffix = '' if psm == 11 else '-psm' + str(psm)
        (self.out / (label + suffix + '.tsv')).write_text(result.stdout)
        return [row for row in csv.DictReader(io.StringIO(result.stdout), delimiter='\t', quoting=csv.QUOTE_NONE)
                if row['text'].strip()]

    def click_word(self, word, label):
        matches = [row for row in self.words(label) if row['text'].strip() == word]
        if not matches:
            # A second layout analysis of the SAME captured pixels can recover
            # small buttons lost among dense terminal text. Never relax exact
            # spelling/uniqueness or retry an input action.
            matches = [row for row in self.words(label, psm=6, capture=False)
                       if row['text'].strip() == word]
        assert len(matches) == 1, (word, matches)
        row = matches[0]
        self.click(int(row['left']) + int(row['width']) // 2,
                   int(row['top']) + int(row['height']) // 2)

    def reference_settings_words(self, label, *, popup_selector=None):
        # Use the existing Settings Save oracle's deterministic grayscale
        # inversion for dark dialog text. Original native pixels stay immutable;
        # exact spelling, uniqueness, geometry and real input still gate actions.
        spec = importlib.util.spec_from_file_location('settings_geometry', Path(__file__).with_name('native-settings-save-ocr.py'))
        geometry = importlib.util.module_from_spec(spec); spec.loader.exec_module(geometry)
        def owned():
            if self.backend == 'x11':
                reply = self.run(['xdotool', 'search', '--onlyvisible', '--pid', str(self.app.pid)], capture_output=True, text=True)
                windows = reply.stdout.splitlines()
                if len(windows) != 1:
                    raise RuntimeError('Settings native window absent or ambiguous')
                window = windows[0]
                focus = self.run(['xdotool', 'getwindowfocus'], capture_output=True, text=True).stdout.strip()
                if focus != window:
                    raise RuntimeError('Settings native window lost focus')
                pid = self.run(['xdotool', 'getwindowpid', window], capture_output=True, text=True).stdout.strip()
                if pid != str(self.app.pid):
                    raise RuntimeError('Settings native window PID changed')
                reply = self.run(['xdotool', 'getwindowgeometry', '--shell', window], capture_output=True, text=True).stdout
                values = dict(line.split('=', 1) for line in reply.splitlines() if '=' in line)
                rect = {name: int(values[key]) for name, key in
                        [('x', 'X'), ('y', 'Y'), ('width', 'WIDTH'), ('height', 'HEIGHT')]}
                if min(rect['x'], rect['y']) < 0 or min(rect['width'], rect['height']) <= 0:
                    raise RuntimeError('Invalid Settings native rectangle')
                return {'id': window, 'pid': self.app.pid, 'rect': rect}
            return geometry.owned_rect(json.loads(self.run(['swaymsg','-t','get_tree','-r'],capture_output=True,text=True).stdout),self.app.pid)
        before = owned()
        self.screenshot(label)
        source = self.out / (label + '.png')
        digest = hashlib.sha256(source.read_bytes()).hexdigest()
        analysis = self.out / (label + '-settings-gray-inverted.png')
        self.run(['convert',str(source),'-colorspace','Gray','-negate',str(analysis)])
        # One registered 2x observation resolves the authored 14px tab labels.
        # Preserve the native analysis for the independently measured popup.
        observation = self.out / (label + '-settings-ocr-2x.png')
        self.run(['convert', str(analysis), '-resize', '200%', str(observation)])
        observation_hash = hashlib.sha256(observation.read_bytes()).hexdigest()
        reply=self.run(['tesseract',str(observation),'stdout','--psm','11','tsv'],capture_output=True,text=True)
        (self.out / (label + '-settings-gray-inverted.tsv')).write_text(reply.stdout)
        if owned()!=before or hashlib.sha256(source.read_bytes()).hexdigest()!=digest:
            raise RuntimeError('Settings ownership, geometry or source pixels changed')
        rows=[settings_physical_word(r) for r in csv.DictReader(io.StringIO(reply.stdout),delimiter='\t',quoting=csv.QUOTE_NONE) if r['text'].strip()]
        if hashlib.sha256(observation.read_bytes()).hexdigest() != observation_hash:
            raise RuntimeError('Scaled Settings OCR observation changed')
        r=before['rect']
        rows=[word for word in rows if int(word['left'])>=r['x'] and int(word['top'])>=r['y']
              and int(word['left'])+int(word['width'])<=r['x']+r['width']
              and int(word['top'])+int(word['height'])<=r['y']+r['height']]
        metadata={'owned':before,'source_sha256':digest,
            'analysis_sha256':hashlib.sha256(analysis.read_bytes()).hexdigest(),'algorithm':'ImageMagick -colorspace Gray -negate','ocr_psm':11,
            'native_ui_profile': self.native_ui_profile, 'ocr_scale': SETTINGS_OCR_SCALE,
            'ocr_image': str(observation), 'ocr_image_sha256': observation_hash,
            'ocr_algorithm': 'ImageMagick fixed 200% observation after grayscale inversion'}
        if popup_selector is not None:
            if not label.endswith('-mode-menu'):
                raise RuntimeError('Popup ROI is limited to an observed Settings mode menu')
            admissible = settings_mode_popup_region(popup_selector, r, choices=4)
            pixels = self.run(['convert',str(source),'-crop',
                       f"{admissible['width']}x{admissible['height']}+{admissible['x']}+{admissible['y']}",
                       '+repage','-colorspace','sRGB','-alpha','off','-depth','8','RGB:-'],capture_output=True).stdout
            profile_metadata = settings_popup_profile_metadata(self.native_ui_profile)
            region = settings_mode_popup_plane(pixels, admissible, popup_selector, self.native_ui_profile)
            # Geometry chooses the authoritative observation before reading
            # any popup words. An unregistered surface cannot justify a click.
            if region is None:
                metadata['popup']={'admissible':admissible,'registered':False,'observation_profile':profile_metadata}
                if (owned()!=before or hashlib.sha256(source.read_bytes()).hexdigest()!=digest or
                        hashlib.sha256(analysis.read_bytes()).hexdigest()!=metadata['analysis_sha256']):
                    raise RuntimeError('Settings popup ownership or immutable pixels changed')
                (self.out/(label+'-settings-analysis.json')).write_text(json.dumps(metadata,indent=2))
                raise RuntimeError('Missing registered native Settings popup')
            target = self.out / (label + '-settings-popup-gray-inverted.png')
            self.run(['convert', str(analysis), '-crop',
                      f"{region['width']}x{region['height']}+{region['x']}+{region['y']}", '+repage', str(target)])
            crop_digest = hashlib.sha256(target.read_bytes()).hexdigest()
            reply = self.run(['tesseract',str(target),'stdout','--psm','11','tsv'], capture_output=True,text=True)
            (self.out / (label + '-settings-popup-gray-inverted.tsv')).write_text(reply.stdout)
            additional=[]
            for word in csv.DictReader(io.StringIO(reply.stdout),delimiter='\t',quoting=csv.QUOTE_NONE):
                if not word['text'].strip():continue
                x,y,w,h=(int(word[k]) for k in ('left','top','width','height'))
                if min(w,h)<=0 or min(x,y)<0 or x+w>region['width'] or y+h>region['height']:
                    raise RuntimeError('Settings popup OCR crosses registered crop')
                additional.append(dict(word,left=str(x+region['x']),top=str(y+region['y'])))
            primary_word_count = len(rows)
            rows=registered_settings_popup_rows(additional,region)
            if (owned()!=before or hashlib.sha256(source.read_bytes()).hexdigest()!=digest or
                    hashlib.sha256(analysis.read_bytes()).hexdigest()!=metadata['analysis_sha256'] or
                    hashlib.sha256(target.read_bytes()).hexdigest()!=crop_digest):
                raise RuntimeError('Settings popup ownership or immutable pixels changed')
            metadata['popup']={'rectangle':region,'admissible':admissible,'selector':popup_selector,'image':str(target),
                               'observation_profile':profile_metadata,
                               'image_sha256':crop_digest,'ocr_psm':11,'source':'same Gray-inverted immutable full capture'}
            metadata['popup']['action_observer']='single fixed-PSM pass in independently registered native popup'
            metadata['popup']['whole_image_role']='retained diagnostic, not an additional action observation'
            metadata['popup']['whole_image_word_count']=primary_word_count
        (self.out / (label + '-settings-analysis.json')).write_text(json.dumps(metadata,indent=2))
        return rows

    def switch_mode(self, old, new):
        old, new = presentation_mode(old), presentation_mode(new)
        self.key('o', ('ctrl', 'shift'))
        time.sleep(0.4)
        # Disambiguate the Advanced tab from the Advanced Settings heading
        # using the actual tab-row anchors, never arbitrary first/top match.
        observe = self.reference_settings_words if getattr(self, 'reference_shell_fixture', False) else self.words
        words = observe(new + '-settings')
        row = settings_advanced_tab(
            words, reference_shell_fixture=getattr(self, 'reference_shell_fixture', False))
        self.click(int(row['left']) + int(row['width']) // 2,
                   int(row['top']) + int(row['height']) // 2)
        row = settings_mode_selector(observe(new + '-mode-selector'), old.title())
        self.click(int(row['left']) + int(row['width']) // 2,
                   int(row['top']) + int(row['height']) // 2)
        if getattr(self, 'reference_shell_fixture', False):
            # The same mode names also exist in the shared toolbar. Scope this
            # exact target to the popup immediately below its observed field.
            item = settings_mode_popup(self.reference_settings_words(new + '-mode-menu', popup_selector=row), row, new)
            self.click(int(item['left'])+int(item['width'])//2,int(item['top'])+int(item['height'])//2)
        else:
            self.click_word(new.title(), new + '-mode-menu')
        spec = importlib.util.spec_from_file_location('settings_save', Path(__file__).with_name('native-settings-save-ocr.py'))
        settings_save = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(settings_save)
        settings_save.click_save(self, new + '-mode-save')
        wait_for(lambda: tomllib.loads(self.config.read_text()).get('terminal_mode') == new,
                 'Settings persisted mode ' + new)
        self.key('o', ('ctrl', 'shift'))
        time.sleep(0.5)
        # Settings controls new tabs. Verify that the original PTY kept its
        # presentation, then use the toolbar to change the live projection.
        from PIL import Image
        import native_glass_profile as glass
        if self.backend == 'x11':
            self.recovery_window = self.app_window()
        owned = glass.owned_window(self)
        def check_mode(label, expected):
            self.screenshot(label)
            with Image.open(self.out / (label + '.png')) as frame:
                result = glass.header_paint(frame, owned['rect'], expected)
            if glass.owned_window(self) != owned:
                raise RuntimeError('Mode selection changed the owned terminal window')
            (self.out / (label + '.json')).write_text(json.dumps(result, indent=2))
        check_mode(new + '-default-saved', old)
        if old != new:
            slot = glass.mode_slot(owned['rect'], new)
            self.click(slot['x'] + slot['width']//2, slot['y'] + slot['height']//2)
        check_mode(new + '-live-switch', new)

    def wait_for_wayland_clipboard(self, owner, expected, deadline):
        observed = b''
        missing = None
        while owner.poll() is None:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            try:
                observed = self.read_clipboard(timeout=min(remaining, 1.0))
            except subprocess.CalledProcessError as error:
                # wl-paste can run before the compositor sees the new selection.
                # Other failures describe a broken reader rather than readiness.
                if (error.returncode != 1 or error.stdout or
                        (error.stderr or b'').rstrip(b'\r\n') not in (b'No selection', b'Nothing is copied')):
                    raise
                missing = error
            else:
                missing = None
                if observed == expected:
                    return observed
            remaining = deadline - time.monotonic()
            if remaining > 0:
                time.sleep(min(remaining, 0.05))
        if missing is not None:
            raise missing
        return observed

    def own_clipboard(self, payload, case):
        log = open(self.out / ('clipboard-' + case + '.log'), 'w')
        self.logs.append(log)
        args = ['xclip', '-selection', 'clipboard', '-quiet'] if self.backend == 'x11' else ['wl-copy', '--foreground']
        owner = subprocess.Popen(args, env=self.env, stdin=subprocess.PIPE, stdout=log, stderr=log)
        self.processes.append(owner)
        expected = payload.encode()
        owner.stdin.write(expected)
        owner.stdin.close()
        deadline = time.monotonic() + 3
        time.sleep(0.5)
        try:
            observed = (self.wait_for_wayland_clipboard(owner, expected, deadline)
                        if self.backend == 'wayland' else self.read_clipboard())
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            self.record_clipboard_readback_failure(owner, error=error)
            raise
        owner_closed = self.backend == 'wayland' and owner.poll() is not None
        if observed != expected or owner_closed:
            self.record_clipboard_readback_failure(owner, observed=observed)
        assert not owner_closed, 'Clipboard owner exited before exact readback'
        assert observed == expected, 'Clipboard owner readback mismatch'

    def record_clipboard_readback_failure(self, owner, error=None, observed=None):
        # Record bounded metadata. Clipboard bytes, arguments, stderr and
        # environment stay private, and diagnostic failure cannot hide the gate.
        evidence = {
            'phase': 'fixture-clipboard-owner-readback',
            'backend': self.backend,
            'owner_returncode': owner.poll(),
            'reader_returncode': getattr(error, 'returncode', None),
            'reader_timeout': isinstance(error, subprocess.TimeoutExpired),
            'reader_stdout_bytes': len(observed if observed is not None else (getattr(error, 'stdout', None) or b'')),
            'reader_stderr_bytes': len(getattr(error, 'stderr', None) or b''),
            'payload_matched': False,
        }
        try:
            (self.out / 'clipboard-readback-failure.json').write_text(json.dumps(evidence, indent=2) + '\n')
        except OSError:
            pass

    def read_clipboard(self, *, timeout=30):
        reader = ['xclip', '-selection', 'clipboard', '-o'] if self.backend == 'x11' else ['wl-paste', '--no-newline']
        return self.run(reader, capture_output=True, timeout=timeout).stdout

    def raw_start(self, case):
        self.text('rawcheck ' + case)
        self.key('Return')
        out = self.out / 'raw-pty' / case
        def ready():
            status = self.app.poll()
            if status is not None:
                raise RuntimeError(f'Ember exited {status} before raw PTY readiness: {case}; see ember.log')
            return (out / 'ready').exists()
        wait_for(ready, 'real raw PTY collector ' + case)
        return out

    def raw_finish(self, out, identity, expected):
        (out / 'expected.bin').write_bytes(expected)
        (out / 'finish').touch()
        wait_for((out / 'result.json').exists, 'raw capture completed ' + out.name)
        result = json.loads((out / 'result.json').read_text())
        assert result['status'] == 'pass', result
        assert str(result['shell_pid']) + ':' + result['tty'] == identity, result
        actual = (out / 'bytes.bin').read_bytes()
        assert actual == expected, ('wrong raw PTY bytes', out.name, actual.hex(), expected.hex())
        time.sleep(0.3)

    def find_clipboard_ownership(self, identity, case):
        payload = 'EMBERUI' + case.replace('-', '').upper()
        # A zero-byte result is meaningful only with a same-mode positive control.
        out = self.raw_start(case + '-clipboard-positive')
        self.own_clipboard(payload, case + '-positive')
        self.key('v', ('ctrl', 'shift'))
        time.sleep(0.5)
        self.raw_finish(out, identity, payload.encode())
        for suffix, modifiers in [('ctrlv', ('ctrl',)), ('ctrlshiftv', ('ctrl', 'shift'))]:
            label = case + '-find-' + suffix
            payload = 'EMBERUI' + label.replace('-', '').upper()
            out = self.raw_start(label)
            self.key('f', ('ctrl', 'shift'))
            time.sleep(0.3)
            self.key('a', ('ctrl',))
            self.key('BackSpace')
            self.own_clipboard(payload, label)
            self.key('v', modifiers)
            self.screenshot(label + '-pasted')
            self.key('a', ('ctrl',))
            # Replace the source clipboard before Copy, so a stale source value
            # cannot masquerade as successful UI paste/selection/copy.
            self.own_clipboard('DECOY' + label, label + '-decoy')
            self.key('c', ('ctrl',))
            wait_for(lambda: self.read_clipboard() == payload.encode(), 'Find clipboard roundtrip ' + label)
            (out / 'ui-readback.txt').write_bytes(self.read_clipboard())
            self.key('Escape')
            time.sleep(0.3)
            self.raw_finish(out, identity, b'')

    def raw_punctuation_oracle(self, identity, case):
        self.text('rawcheck ' + case)
        self.key('Return')
        out = self.out / 'raw-pty' / case
        wait_for((out / 'ready').exists, 'real raw PTY collector')
        # Keep the original failing virtual-keyboard redirection sequence.
        # It must arrive as text only, with no CR/Enter inserted before `>`.
        payload = "printf '%s:%s:%s\\n' block-switched \"$$\" \"$(tty)\" >> /tmp/synthetic"
        (out / 'expected.bin').write_bytes(payload.encode())
        self.text(payload)
        self.screenshot(case + '-raw-punctuation-before-finish')
        (out / 'finish').touch()
        wait_for((out / 'result.json').exists, 'raw byte capture completed')
        result = json.loads((out / 'result.json').read_text())
        assert result['status'] == 'pass', result
        assert str(result['shell_pid']) + ':' + result['tty'] == identity, result
        actual = (out / 'bytes.bin').read_bytes()
        assert actual == payload.encode(), ('wrong raw PTY bytes', actual.hex(), payload.encode().hex())
        time.sleep(0.3)

    def run_alternate_probe(self, probe):
        report = self.out / 'alternate-screen.json'
        status = self.out / 'alternate-screen.exit'
        wrapper = Path(self.env['HOME']) / '.family-alt'
        peer = self.command('alternate-before-peer')
        state = self.out / 'alternate-receiver'
        checksum = hashlib.sha256(probe.read_bytes()).hexdigest()
        receiver = Path(__file__).with_name('native-alternate-receiver-ready.py').resolve()
        command = shlex.join(['python3', str(receiver), '--probe', str(probe), '--sha256', checksum,
                              '--state', str(state), '--output', str(report)])
        wrapper.write_text(command + '\nprintf "%s\\n" "$?" > ' + shlex.quote(str(status)) + '\n')
        self.text('bash ~/.family-alt')
        self.key('Return')
        ready = wait_for(lambda: json.loads((state / 'ready.json').read_text())
                        if (state / 'ready.json').exists() else None, 'alternate receiver setup')
        assert ready['probe_sha256'] == checksum
        assert ready['owner']['group'] == ready['owner']['foreground']
        assert ready['owner']['tty'] == peer.split(':', 1)[1]
        spec = importlib.util.spec_from_file_location('alternate_receiver_ready', receiver)
        readiness = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(readiness)
        paint_attempt = 0
        def painted():
            nonlocal paint_attempt
            paint_attempt += 1
            return readiness.painted_marker(self, f'alternate-receiver-ready-{paint_attempt:03d}')
        wait_for(painted, 'native alternate receiver paint')
        (state / 'release').touch()
        code = wait_for(lambda: status.read_text().strip() if status.exists() else '',
                        'alternate-screen real applications', timeout=240)
        restored = json.loads((state / 'restored.json').read_text())
        assert restored == {'termios_restored': True, 'receiver_identity_unchanged': True,
                            'probe_sha256_unchanged': True}, restored
        assert self.command('alternate-returned-peer') == peer
        if code != '0':
            raise RuntimeError(f'alternate-screen probe exit {code}; see {report}')
        result = json.loads(report.read_text())
        expected = {'vim', 'nvim', 'less', 'less-X', 'htop', 'tmux'}
        cases = result['cases']
        if (result['host'] != 'ember' or len(cases) != len(expected)
                or {case['app'] for case in cases} != expected
                or any(case['status'] != 'passed' for case in cases)):
            raise RuntimeError(f'incomplete alternate-screen probe report: {report}')

    def exercise(self, alternate_probe=None):
        config = ('shell = "/bin/bash"\nterminal_mode = "normal"\n'
                  'initial_width = 1100\ninitial_height = 800\nrestore_session = false\n')
        if getattr(self, 'renderer', None) is not None:
            config += f'app_renderer = "{self.renderer}"\n'
        self.config.write_text(config)
        # Match the production persistence boundary even on group-writable
        # developer workspaces, where the inherited umask can produce 0664.
        self.config.chmod(0o600)
        app = self.app = self.spawn([str(self.binary)], 'ember')
        wait_for(self.app_window, 'Ember window')
        time.sleep(2)
        assert app.poll() is None
        self.screenshot('normal-startup')
        identity = self.command('normal-typed')
        if alternate_probe:
            self.run_alternate_probe(alternate_probe)
        self.raw_punctuation_oracle(identity, 'normal')
        self.find_clipboard_ownership(identity, 'initial-normal')
        assert self.command('normal-paste', paste=True) == identity
        # Legacy Normal is still a startup configuration positive control; its
        # visible presentation is Block. Exercise both the saved new-tab
        # preference and live mode selection on the same shell.
        old = presentation_mode('normal')
        for mode in ('chat', 'block'):
            self.switch_mode(old, mode)
            self.raw_punctuation_oracle(identity, mode + 'switch')
            self.find_clipboard_ownership(identity, 'switched-' + mode)
            assert self.command(mode + '-switched') == identity, 'Mode switch replaced shell'
            assert self.command(mode + '-switched-paste', paste=True) == identity
            old = mode
        self.key('e', ('ctrl', 'shift'))
        time.sleep(1)
        second = self.command('split-right')
        assert second != identity, 'Split must own a different shell'
        self.key('Left', ('ctrl', 'alt'))
        assert self.command('split-left-return') == identity
        self.key('Right', ('ctrl', 'alt'))
        assert self.command('split-right-return') == second
        self.screenshot('panes-completed')
        lines = self.transcript.read_text().splitlines()
        expected = expected_sentinels(alternate_probe)
        assert len(lines) == len(expected), lines
        assert [line.split(':', 1)[0] for line in lines] == expected
        assert app.poll() is None, 'Application exited unexpectedly'
        return {'sentinels': len(lines), 'primary_identity': identity, 'split_identity': second,
                'initial_config_mode': 'normal', 'initial_presentation': 'block',
                'live_modes': ['block', 'chat', 'block'],
                'find_clipboard_zero_byte_cases': 6, 'clipboard_positive_controls': 3}

    def close(self):
        for proc in reversed(self.processes):
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
        for log in self.logs:
            log.close()
        runtime = Path(self._runtime.name)
        self._runtime.cleanup()
        (self.out / 'native-runtime.json').write_text(json.dumps({
            'path': str(runtime), 'path_bytes': len(os.fsencode(runtime)),
            'removed_after_cleanup': not runtime.exists()}, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', required=True, type=Path)
    parser.add_argument('--backend', required=True, choices=['x11', 'wayland'])
    parser.add_argument('--alternate-probe', type=Path, help='Run the pinned core in_window.py inside the normal pane')
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--renderer', choices=['wgpu', 'glow'],
                        help='Select a supported native renderer; default uses the product default')
    args = parser.parse_args()
    if args.alternate_probe:
        args.alternate_probe = args.alternate_probe.resolve(strict=True)
    args.binary = args.binary.resolve(strict=True)
    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=False)
    result = {'backend': args.backend, 'renderer': args.renderer or 'product-default',
              'binary_sha256': hashlib.sha256(args.binary.read_bytes()).hexdigest(),
              'excluded': ['IME composition', 'physical GPU', 'fractional scale and narrow window',
              'selection/copy geometry', 'task/settings UI clipboard ownership and adversarial clipboard scenarios', 'clipboard latency']}
    smoke = Smoke(args.binary, args.backend, args.output)
    smoke.renderer = args.renderer
    try:
        smoke.start_desktop()
        result.update(smoke.exercise(args.alternate_probe))
        result['status'] = 'pass'
    except Exception as error:
        result.update(status='fail', error=str(error))
        try:
            smoke.screenshot('failure')
        except Exception:
            pass
        raise
    finally:
        result_path = args.output / 'result.json'
        result_path.write_text(json.dumps(result, indent=2))
        try:
            smoke.close()
        except Exception as cleanup_error:
            result.update(status='fail', cleanup_error=str(cleanup_error))
            result_path.write_text(json.dumps(result, indent=2))
            raise


if __name__ == '__main__':
    main()

