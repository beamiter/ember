"""Fail-closed rendered-preedit evidence in a stable owned scale-one surface."""
import hashlib
from collections import deque
import json
import math
import os
import re
import native_glass_profile as glass_profile

PREEDIT_TOKEN = 'EMBERPREEDITMARKER'
HEALTH_ANCHOR = 'master'
REFERENCE_SHELL_HEALTH = False
# Opted into only by registered scale-one14/16pt reference fixtures.
# The original132f private geometry probe measured a23px native caret line.
# sync_font_metrics takes the maximum of native-atlas metrics and the control
# galley+4px inset. A separate locked-egui16pt measurement gives18+4=22px;
# the actual native23px line, not that smaller control minimum, is this bound.
REFERENCE_INLINE_BODY = False
INLINE_FIXTURE_FONT_SIZE = 16.0
INLINE_FIXTURE_LINE_HEIGHT = 23
INLINE_FIXTURE_REGISTRATIONS = {
    16.0: (16, 23, 'native132f actual caret height23 at configured16pt/line_spacing1/scale1; locked-egui control18+4=22 is a lower bound'),
    14.0: (14, 20, 'native d6 fourteen-point active-switch frame:20px outer input row,18px exact dark plane after rounded border; source sync_font_metrics reserves control galley plus4'),
}
OUTPUT_RECT = {'x': 0, 'y': 0, 'width': 1280, 'height': 900}
FOOTER_RECT = {'x': 0, 'y': 876, 'width': 1280, 'height': 24}


def box(row):
    return {key: int(row[field]) for key, field in
            [('x', 'left'), ('y', 'top'), ('width', 'width'), ('height', 'height')]}


def contained(inner, outer):
    return (inner['width'] > 0 and inner['height'] > 0 and
            inner['x'] >= outer['x'] and inner['y'] >= outer['y'] and
            inner['x'] + inner['width'] <= outer['x'] + outer['width'] and
            inner['y'] + inner['height'] <= outer['y'] + outer['height'])


def owned_rectangle(tree, pid):
    matches = []
    def visit(node):
        if node.get('app_id') == 'io.github.beamiter.ember':
            matches.append(node)
        for child in node.get('nodes', []) + node.get('floating_nodes', []):
            visit(child)
    visit(tree)
    if len(matches) != 1:
        raise RuntimeError('Absent or ambiguous Ember surface')
    node = matches[0]
    if node.get('pid') != pid or node.get('focused') is not True:
        raise RuntimeError('Preedit surface ownership/focus mismatch')
    rect = node['rect']
    if (any(type(rect[key]) is not int for key in OUTPUT_RECT) or
            not contained(rect, OUTPUT_RECT)):
        raise RuntimeError('Invalid or off-output app rectangle')
    return {'id': node['id'], 'pid': pid, 'rect': rect}


def validate_rows(rows):
    if not rows:
        raise RuntimeError('Empty OCR cannot establish absence')
    for row in rows:
        try:
            confidence = float(row['conf'])
            if (row['level'] != '5' or not isinstance(row['text'], str) or
                    not row['text'].strip() or not math.isfinite(confidence) or
                    not 0 <= confidence <= 100 or not contained(box(row), OUTPUT_RECT)):
                raise ValueError('invalid OCR word')
        except (KeyError, TypeError, ValueError) as error:
            raise RuntimeError('Malformed OCR word evidence') from error


def exact_matches(rows, rectangle, token=PREEDIT_TOKEN):
    matches = []
    for row in rows:
        if row['text'] != token:
            continue
        if not contained(box(row), rectangle['rect']):
            raise RuntimeError('Exact token crosses or lies outside owned rectangle')
        matches.append(row)
    return matches


def footer_health(smoke, label, image, rectangle):
    # Fixed geometry, selected before OCR; this is a pixel-preserving crop of
    # the same immutable capture, never a retry, resize, mask or text repair.
    if not contained(FOOTER_RECT, rectangle['rect']):
        raise RuntimeError('Health footer lies outside owned surface')
    footer_label = label + '-health-footer'
    footer = smoke.out / (footer_label + '.png')
    crop = f"{FOOTER_RECT['width']}x{FOOTER_RECT['height']}+{FOOTER_RECT['x']}+{FOOTER_RECT['y']}"
    smoke.run(['convert', str(image), '-crop', crop, '+repage', str(footer)])
    dimensions = smoke.run(['identify', '-format', '%w %h', str(footer)],
                           capture_output=True, text=True).stdout
    if dimensions != '1280 24':
        raise RuntimeError('Unexpected health footer dimensions or image count')
    footer_sha256 = hashlib.sha256(footer.read_bytes()).hexdigest()
    rows = smoke.words(footer_label, psm=7, capture=False)
    validate_rows(rows)
    local_rectangle = dict(FOOTER_RECT, x=0, y=0)
    mapped = []
    for row in rows:
        # Validate every local word before translating into original image
        # coordinates; even an unrelated out-of-crop word invalidates evidence.
        if not contained(box(row), local_rectangle):
            raise RuntimeError('OCR word crosses health footer crop bounds')
        mapped.append(dict(row, left=str(int(row['left']) + FOOTER_RECT['x']),
                           top=str(int(row['top']) + FOOTER_RECT['y'])))
    if hashlib.sha256(footer.read_bytes()).hexdigest() != footer_sha256:
        raise RuntimeError('Health footer changed during OCR analysis')
    return mapped, {'rectangle': dict(FOOTER_RECT), 'image': str(footer),
                    'image_sha256': footer_sha256,
                    'tsv': str(smoke.out / (footer_label + '-psm7.tsv')), 'ocr_psm': 7}


def reference_header_health(smoke, label, image, rectangle):
    """Native-shell readiness without depending on a removed footer word.

    The PID-owned/focused surface is verified before and after capture. Require
    the explicitly registered toolbar's actual paint and a real PTY sentinel
    from this same live shell. Preedit still uses exact OCR, pixel restoration and
    byte assertions; no OCR rows are manufactured from the native proof.
    """
    owned = rectangle['rect']
    region = (glass_profile.layout(owned)['header'] if glass_profile.selected(smoke)
              else dict(x=owned['x'], y=owned['y'], width=owned['width'], height=42))
    if not contained(region, owned) or smoke.app.poll() is not None:
        raise RuntimeError('Reference header lies outside live owned surface')
    transcript = smoke.transcript.read_bytes()
    marker = getattr(smoke, 'reference_readiness_marker', 'preedit-switch-ready')
    if marker not in ('preedit-switch-ready', 'ime-ready', 'live-ime-ready'):
        raise RuntimeError('Unregistered reference readiness marker')
    matches = re.findall(rb'^' + re.escape(marker.encode('ascii')) + rb':([0-9]+):(/dev/pts/[0-9]+)$', transcript, re.M)
    if len(matches) != 1:
        raise RuntimeError('Missing exact real-PTY readiness identity')
    shell_pid, terminal = matches[0]
    os.kill(int(shell_pid), 0)
    if glass_profile.selected(smoke):
        from PIL import Image
        digest = hashlib.sha256(image.read_bytes()).hexdigest()
        with Image.open(image) as pixels:
            witness = glass_profile.header_paint(pixels, owned, glass_profile.fixture_mode(smoke))
            r = witness['rectangle']
            target = smoke.out / (label + '-health-header.png')
            pixels.crop((r['x'],r['y'],r['x']+r['width'],r['y']+r['height'])).save(target)
        if hashlib.sha256(image.read_bytes()).hexdigest() != digest:
            raise RuntimeError('Reference header changed during analysis')
        return dict(witness, image=str(target),
                    image_sha256=hashlib.sha256(target.read_bytes()).hexdigest(),
                    shell_pid=int(shell_pid), tty=terminal.decode(),
                    sentinel_transcript_sha256=hashlib.sha256(transcript).hexdigest())
    name = label + '-health-header'
    target = smoke.out / (name + '.png')
    crop = f"{region['width']}x{region['height']}+{region['x']}+{region['y']}"
    smoke.run(['convert', str(image), '-crop', crop, '+repage', str(target)])
    dimensions = smoke.run(['identify', '-format', '%w %h', str(target)], capture_output=True, text=True).stdout
    if dimensions != f"{region['width']} {region['height']}":
        raise RuntimeError('Unexpected reference header dimensions')
    digest = hashlib.sha256(target.read_bytes()).hexdigest()
    pixels = smoke.run(['convert', str(target), '-colorspace', 'sRGB', '-alpha', 'off', '-depth', '8', 'RGB:-'], capture_output=True).stdout
    expected = region['width'] * region['height']
    if len(pixels) != expected * 3:
        raise RuntimeError('Unexpected native toolbar pixel count')
    background = sum(pixels[i:i+3] == bytes((15,23,38)) for i in range(0,len(pixels),3))
    # This positive visual signature is registered from reference_shell's
    # exact titlebar palette, rather than inferred from OCR token failure.
    if not expected * 0.5 <= background <= expected * 0.95:
        raise RuntimeError('Native toolbar background/content signature absent')
    if hashlib.sha256(target.read_bytes()).hexdigest() != digest:
        raise RuntimeError('Reference header changed during analysis')
    return {'rectangle': region, 'image': str(target), 'image_sha256': digest,
            'scope': 'PID-owned native toolbar pixels and real PTY identity',
            'background_rgb': [15,23,38], 'background_pixel_count': background,
            'total_pixel_count': expected, 'shell_pid': int(shell_pid),
            'tty': terminal.decode(), 'sentinel_transcript_sha256': hashlib.sha256(transcript).hexdigest()}


def record_empty_native_canvas(smoke, label, image, rectangle, canvas, crop_digest, psm):
    """Failure-only evidence from the original pixels; never an absence oracle."""
    result = dict(status='failed-ocr', acceptance=False, ocr_psm=psm,
                  canvas=canvas, canvas_crop_sha256=crop_digest,
                  image_sha256=hashlib.sha256(image.read_bytes()).hexdigest())
    try:
        from PIL import Image
        with Image.open(image) as pixels:
            result['header_paint'] = glass_profile.header_paint(
                pixels, rectangle['rect'], glass_profile.fixture_mode(smoke))
        result['header_status'] = 'observed'
    except Exception as error:
        result['header_status'] = 'unavailable'
        result['header_error_type'] = type(error).__name__
    try:
        contract = inline_body_fixture_contract(smoke.config)
        native_canvas, planes, digest = reference_native_plane_witnesses(
            smoke, image, rectangle, contract)
        if native_canvas != canvas:
            raise RuntimeError('Diagnostic canvas changed')
        result['planes_status'] = 'observed'
        result['plane_count'] = len(planes)
        result['planes'] = planes[:4]
        result['canvas_rgb_sha256'] = digest
    except Exception as error:
        result['planes_status'] = 'unavailable'
        result['planes_error_type'] = type(error).__name__
    result['image_unchanged'] = (hashlib.sha256(image.read_bytes()).hexdigest() ==
                                  result['image_sha256'])
    (smoke.out / (label + '-empty-native-canvas.json')).write_text(json.dumps(result, indent=2))


def reference_token_rows(smoke, label, image, rectangle, psm):
    """Exact token OCR in the entire native center, with unchanged pixels.

    Reference geometry scopes the surface before analysis; token content never
    selects the region. It excludes navigation/inspector text that otherwise
    interferes with OCR segmentation of light/dark native message surfaces.
    """
    owned=rectangle['rect']
    region={'x':owned['x']+292,'y':owned['y']+91,
            'width':owned['width']-292-306,'height':owned['height']-91}
    if glass_profile.selected(smoke):
        region = glass_profile.layout(owned)['center']
    if not contained(region,owned):raise RuntimeError('Invalid reference native canvas crop')
    name=label+'-native-canvas'
    target=smoke.out/(name+'.png')
    smoke.run(['convert',str(image),'-crop',f"{region['width']}x{region['height']}+{region['x']}+{region['y']}",'+repage',str(target)])
    digest=hashlib.sha256(target.read_bytes()).hexdigest()
    rows=smoke.words(name,psm=psm,capture=False)
    if not rows and REFERENCE_INLINE_BODY and glass_profile.selected(smoke):
        # Observe independently registered header and chip geometry on this
        # same failed PNG. Keep the original nonempty OCR gate: recording
        # zero painted chips cannot turn the failure into a passing absence.
        try:
            record_empty_native_canvas(smoke,label,image,rectangle,region,digest,psm)
        except Exception:
            # A diagnostic exception must not replace the original failure.
            pass
    validate_rows(rows)
    local=dict(region,x=0,y=0)
    mapped=[]
    for row in rows:
        if not contained(box(row),local):raise RuntimeError('Token OCR crosses native canvas bounds')
        mapped.append(dict(row,left=str(int(row['left'])+region['x']),top=str(int(row['top'])+region['y'])))
    if hashlib.sha256(target.read_bytes()).hexdigest()!=digest:raise RuntimeError('Token canvas crop changed during OCR')
    return mapped,{'rectangle':region,'image':str(target),'image_sha256':digest,'ocr_psm':psm}


def native_body_registration(pixels, width, height, *, single_line=True,
                             min_height=16, max_height=23):
    """Register every substantial single-line dark plane without reading text.

    The reference terminal surface is RGB9,12,23. Connected components are
    measured before OCR; no target word, cursor position or token count selects
    a component. Partial glyphs/small icons cannot establish a terminal body.
    """
    if len(pixels) != width * height * 3:
        raise RuntimeError('Wrong native canvas RGB byte count')
    if (type(min_height) is not int or type(max_height) is not int or
            min_height <= 0 or max_height < min_height):
        raise RuntimeError('Unregistered native body height contract')
    mask = bytearray(pixels[i:i+3] == bytes((9, 12, 23))
                     for i in range(0, len(pixels), 3))
    groups = {}
    for seed in range(len(mask)):
        if not mask[seed]:
            continue
        mask[seed] = 0
        pending = deque([seed])
        x0 = x1 = seed % width
        y0 = y1 = seed // width
        count = 0
        while pending:
            current = pending.popleft()
            count += 1
            x, y = current % width, current // width
            x0, x1, y0, y1 = min(x0, x), max(x1, x), min(y0, y), max(y1, y)
            neighbors = []
            if x: neighbors.append(current - 1)
            if x + 1 < width: neighbors.append(current + 1)
            if y: neighbors.append(current - width)
            if y + 1 < height: neighbors.append(current + width)
            for neighbor in neighbors:
                if mask[neighbor]:
                    mask[neighbor] = 0
                    pending.append(neighbor)
        component = dict(x=x0, y=y0, width=x1-x0+1, height=y1-y0+1, dark_pixels=count)
        # A real caret or pale composition can split a native dark plane into
        # disconnected fragments. Reunite only exactly collinear fragments,
        # before any width filter. No vertical tolerance or word targeting.
        groups.setdefault((component['y'], component['height']), []).append(component)
    registration = []
    for (y, h), components in groups.items():
        x = min(c['x'] for c in components)
        w = max(c['x']+c['width'] for c in components)-x
        if (w >= 250 and min_height <= h and
                (not single_line or h <= max_height)):
            registration.append(dict(rectangle=dict(x=x, y=y, width=w, height=h),
                                     components=sorted(components, key=lambda c: c['x'])))
    return sorted(registration, key=lambda r: (r['rectangle']['y'], r['rectangle']['x']))


def native_body_rectangles(pixels, width, height, **bounds):
    return [record['rectangle'] for record in native_body_registration(pixels, width, height, **bounds)]


def reference_body_observations(smoke, label, image, rectangle, contract):
    """Additional OCR passes over all registered bodies in the same PNG.

    Whole-canvas passes remain in use. This resolves their segmentation loss
    when a one-line body is surrounded by a light conversation and composer.
    Empty tight-body OCR is allowed only because whole-canvas/health evidence
    has independently been validated by snapshot().
    """
    owned = rectangle['rect']
    canvas = dict(x=owned['x']+292, y=owned['y']+91,
                  width=owned['width']-292-306, height=owned['height']-91)
    glass = glass_profile.layout(owned) if glass_profile.selected(smoke) else None
    if glass is not None:
        canvas = glass['center']
    if not contained(canvas, owned):
        raise RuntimeError('Native body canvas outside owned surface')
    raw = smoke.run(['convert', str(image), '-crop',
                     f"{canvas['width']}x{canvas['height']}+{canvas['x']}+{canvas['y']}",
                     '+repage', '-colorspace', 'sRGB', '-alpha', 'off', '-depth', '8', 'RGB:-'],
                    capture_output=True).stdout
    if glass is None:
        regions = native_body_registration(raw, canvas['width'], canvas['height'],
            min_height=contract['min_height'], max_height=contract['line_height'])
    else:
        if len(raw) != canvas['width'] * canvas['height'] * 3:
            raise RuntimeError('Unexpected glass canvas RGB byte count')
        # A declared complete native output+bounded-input observation domain,
        # not an inferred dark plane or a target-selected thin crop. The old
        # exact cross-view token geometry and counts remain authoritative.
        body = glass['native_body']
        regions = [dict(rectangle=dict(body, x=body['x']-canvas['x'],
                                      y=body['y']-canvas['y']), components=[])]
    observations, evidence = [], []
    for index, registration in enumerate(regions):
        local = registration['rectangle']
        region = dict(local, x=local['x']+canvas['x'], y=local['y']+canvas['y'])
        if not contained(region, canvas):
            raise RuntimeError('Registered body crosses native canvas')
        name = f'{label}-native-body-{index}'
        target = smoke.out / (name+'.png')
        smoke.run(['convert', str(image), '-crop',
                   f"{region['width']}x{region['height']}+{region['x']}+{region['y']}",
                   '+repage', str(target)])
        digest = hashlib.sha256(target.read_bytes()).hexdigest()
        rows = smoke.words(name, psm=6, capture=False)
        if rows: validate_rows(rows)
        mapped = []
        for row in rows:
            if not contained(box(row), dict(local, x=0, y=0)):
                raise RuntimeError('OCR word crosses registered native body')
            mapped.append(dict(row, left=str(int(row['left'])+region['x']),
                               top=str(int(row['top'])+region['y'])))
        if hashlib.sha256(target.read_bytes()).hexdigest() != digest:
            raise RuntimeError('Native body changed during OCR')
        observations.append((name, mapped))
        evidence.append(dict(rectangle=region, image=str(target), image_sha256=digest,
                             ocr_psm=6, tsv=str(smoke.out/(name+'-psm6.tsv')),
                             registration=glass['metadata'] if glass else 'legacy exact dark plane',
                             components=[dict(c, x=c['x']+canvas['x'], y=c['y']+canvas['y'])
                                         for c in registration['components']]))
    return observations, evidence


def require_legacy_token_geometry(primary, selected, rectangle, body_observations):
    """Preserve legacy cross-layout geometry except a proved missing thin row.

    A missing selected pass is covered only by the exact same physical word
    measured in an independently registered one-line body. No exemption applies
    to a word outside that body, a duplicate or two disagreeing nonempty boxes.
    """
    if len(primary) > 1:
        raise RuntimeError('Token layouts disagree on exact token geometry')
    if primary and [box(r) for r in primary] != [box(r) for r in selected]:
        covered = (not selected and len(primary) == 1 and any(
            box(word) == box(primary[0])
            for _, rows in body_observations for word in exact_matches(rows, rectangle)))
        if not covered:
            raise RuntimeError('Token layouts disagree on exact token geometry')


def require_native_plane_witness(word, rectangle, canvas, planes):
    """A full-image-only word must belong to exactly one native dark plane."""
    bounds = box(word)
    if not contained(bounds, rectangle['rect']) or not contained(bounds, canvas):
        raise RuntimeError('Exact token outside owned native canvas')
    matches = [plane for plane in planes if contained(bounds, plane['rectangle'])]
    if len(matches) != 1:
        raise RuntimeError('Missing or ambiguous native plane for whole-image exact token')
    return matches[0]


def preedit_chip_planes(pixels, width, height, body, contract):
    """Independent exact-paint witness from production PreeditPaint, not OCR.

    Register every connected pale chip in the complete native body before any
    token lookup. No text-selected crop, added OCR pass or character repair.
    """
    from PIL import Image, ImageChops, ImageDraw
    if len(pixels) != width * height * 3:
        raise RuntimeError('Invalid native chip RGB byte count')
    image = Image.frombytes('RGB', (width, height), pixels)
    diff = ImageChops.difference(image, Image.new('RGB', image.size, (231, 237, 253)))
    channels = diff.split()
    distance = ImageChops.lighter(ImageChops.lighter(channels[0], channels[1]), channels[2])
    mask = distance.point([255] + [0] * 255)
    planes = []
    while mask.getbbox() is not None:
        bounds = mask.getbbox()
        # The first nonzero row has a seed; skip all blank rows in one step.
        top = bounds[1]
        seed_x = mask.crop((0, top, width, top + 1)).tobytes().index(255)
        ImageDraw.floodfill(mask, (seed_x, top), 128, thresh=0)
        component = mask.point([255 if value == 128 else 0 for value in range(256)])
        left, top, right, bottom = component.getbbox()
        region = dict(x=left, y=top, width=right-left, height=bottom-top)
        area = region['width'] * region['height']
        pale = component.histogram()[255]
        ink = sum(color == (40, 52, 76) for color in image.crop((left, top, right, bottom)).getdata())
        if (contained(region, body) and contract['min_height'] <= region['height'] <= contract['line_height']
                and region['width'] >= 2 * region['height'] and pale >= area * 0.55
                and area * 0.03 <= ink <= area * 0.4):
            planes.append(dict(rectangle=region, pale_pixels=pale, ink_pixels=ink,
                               profile='production-preedit-chip-v1',
                               fill_rgb=[231, 237, 253], ink_rgb=[40, 52, 76]))
        mask.paste(0, mask=component)
    return planes


def preedit_text_rectangle(pixels, width, region):
    """Verify the scale-one end caret before taking the fixed text crop.

    ui.rs adds 16px to the galley width, offsets its origin by 2px and
    paints a separate 1px candidate caret. These fixtures place that caret
    at the end. OCR of the whole chip reads the caret as a literal '|'.
    Require the painted column and empty trailing inset independently of
    the token, keeping all glyph pixels (including any actual punctuation).
    """
    left, top = region['x'], region['y']
    right, bottom = left + region['width'], top + region['height']
    caret = right - (16 - 2)
    ink, fill = bytes((40, 52, 76)), bytes((231, 237, 253))
    # One vertical inset pixel on each side; fractional galley baselines
    # can also paint an edge pixel. Rounded corners have a 3px radius.
    for y in range(top + 1, bottom - 1):
        offset = (y * width + caret) * 3
        if pixels[offset:offset + 3] != ink:
            raise RuntimeError('Missing end caret on painted preedit chip')
        if top + 3 <= y < bottom - 3:
            trailing = pixels[offset + 3:(y * width + right) * 3]
            if trailing != fill * (right - caret - 1):
                raise RuntimeError('Unexpected paint after preedit caret')
    return dict(region, width=caret - left)


def reference_native_plane_witnesses(smoke, image, rectangle, contract):
    """Geometry only for multi-line planes; do not add a tighter OCR pass."""
    owned = rectangle['rect']
    canvas = dict(x=owned['x']+292, y=owned['y']+91,
                  width=owned['width']-292-306, height=owned['height']-91)
    if glass_profile.selected(smoke):
        canvas = glass_profile.layout(owned)['center']
    if not contained(canvas, owned):
        raise RuntimeError('Native witness canvas outside owned surface')
    raw = smoke.run(['convert',str(image),'-crop',
                    f"{canvas['width']}x{canvas['height']}+{canvas['x']}+{canvas['y']}",
                    '+repage','-colorspace','sRGB','-alpha','off','-depth','8','RGB:-'],
                    capture_output=True).stdout
    planes=[]
    if glass_profile.selected(smoke):
        if len(raw) != canvas['width'] * canvas['height'] * 3:
            raise RuntimeError('Unexpected glass canvas RGB byte count')
        # The actual painted preedit chip is independent of OCR and of token
        # position. A declared canvas/body rectangle alone still cannot pass.
        body = glass_profile.layout(owned)['native_body']
        local_body = dict(body, x=body['x']-canvas['x'], y=body['y']-canvas['y'])
        for plane in preedit_chip_planes(raw, canvas['width'], canvas['height'], local_body, contract):
            local = plane['rectangle']
            text = preedit_text_rectangle(raw, canvas['width'], local)
            region = dict(local, x=local['x']+canvas['x'], y=local['y']+canvas['y'])
            planes.append(dict(plane, rectangle=region, text_rectangle=dict(region, width=text['width'])))
        return canvas, planes, hashlib.sha256(raw).hexdigest()
    for registration in native_body_registration(raw, canvas['width'], canvas['height'], single_line=False,
            min_height=contract['min_height'], max_height=contract['line_height']):
        local = registration['rectangle']
        planes.append(dict(rectangle=dict(local,x=local['x']+canvas['x'],y=local['y']+canvas['y']),
                           components=[dict(c,x=c['x']+canvas['x'],y=c['y']+canvas['y'])
                                       for c in registration['components']]))
    return canvas, planes, hashlib.sha256(raw).hexdigest()


def require_chip_observation_agreement(authoritative, other_observations, rectangle, planes):
    """One fixed chip pass owns glyph boxes; other passes can only contradict it.

    Cropping changes OCR segmentation by a pixel, so full-image boxes are not
    unioned as extra tokens. Every exact outside observation must still map to
    the same uniquely painted chip, with no duplicate inside any one pass.
    """
    matches = [word for _, rows in authoritative for word in exact_matches(rows, rectangle)]
    per_plane = [[] for _ in planes]
    for word in matches:
        selected = [i for i,p in enumerate(planes) if contained(box(word),p['rectangle'])]
        if len(selected) != 1:
            raise RuntimeError('Authoritative preedit word outside one painted chip')
        per_plane[selected[0]].append(word)
    if any(len(words) > 1 for words in per_plane):
        raise RuntimeError('Duplicate exact tokens inside one painted chip')
    for _, rows in other_observations:
        counts = [0] * len(planes)
        for word in exact_matches(rows, rectangle):
            selected = [i for i,p in enumerate(planes) if contained(box(word),p['rectangle'])]
            if len(selected) != 1 or len(per_plane[selected[0]]) != 1:
                raise RuntimeError('Full-image exact token lacks its authoritative painted chip')
            counts[selected[0]] += 1
        if any(count > 1 for count in counts):
            raise RuntimeError('Duplicate exact tokens in one diagnostic observation')
    return matches


def painted_preedit_observations(smoke, label, image, rectangle, contract):
    """Always observe all independently registered chips with one fixed PSM7.

    Registration uses paint only, before any token lookup. There is no fallback
    pass, text repair, resampling, or crop chosen from an OCR word's location.
    """
    canvas, planes, pixels_digest = reference_native_plane_witnesses(smoke,image,rectangle,contract)
    observations, evidence = [], []
    for index, plane in enumerate(planes):
        region = plane['text_rectangle']
        name = f'{label}-painted-preedit-{index}'
        target = smoke.out / (name+'.png')
        smoke.run(['convert',str(image),'-crop',
                   f"{region['width']}x{region['height']}+{region['x']}+{region['y']}",
                   '+repage',str(target)])
        digest = hashlib.sha256(target.read_bytes()).hexdigest()
        rows = smoke.words(name,psm=7,capture=False)
        if rows: validate_rows(rows)
        mapped = []
        for row in rows:
            if not contained(box(row),dict(region,x=0,y=0)):
                raise RuntimeError('Preedit OCR crosses its independently painted chip')
            mapped.append(dict(row,left=str(int(row['left'])+region['x']),top=str(int(row['top'])+region['y'])))
        if hashlib.sha256(target.read_bytes()).hexdigest() != digest:
            raise RuntimeError('Painted preedit chip changed during OCR')
        observations.append((name,mapped))
        evidence.append(dict(plane,image=str(target),image_sha256=digest,ocr_psm=7,
                             tsv=str(smoke.out/(name+'-psm7.tsv'))))
    return observations, dict(canvas=canvas,planes=planes,canvas_rgb_sha256=pixels_digest,
                              observations=evidence,scope='fixed single-line OCR before each independently verified end caret')


def inline_body_fixture_contract(config_path):
    import tomllib
    config_bytes = config_path.read_bytes()
    config = tomllib.loads(config_bytes.decode('utf-8'))
    font = config.get('font_size')
    if (type(font) not in (int, float) or font not in INLINE_FIXTURE_REGISTRATIONS or config.get('ui_font_size') != font or
            type(config.get('line_spacing')) not in (int, float) or config.get('line_spacing') != 1.0):
        raise RuntimeError('Unregistered font/line spacing for inline-body fixture')
    minimum, maximum, source = INLINE_FIXTURE_REGISTRATIONS[font]
    return dict(config=str(config_path), config_sha256=hashlib.sha256(config_bytes).hexdigest(),
                font_size=font, ui_font_size=font, line_height=maximum,
                min_height=minimum, scale=1, line_spacing=1.0, line_source=source)


def merge_exact_token_observations(observations, rectangle):
    """Union exact occurrences; merge only the same overlapping physical word.

    A missing OCR pass cannot erase another pass's occurrence. Two words from
    one pass are never deduplicated, even if their boxes are identical. Across
    passes only identical boxes deduplicate. Overlapping unequal boxes remain
    a geometry error, including one-pixel shifts. Distinct native bodies/words
    remain separate occurrences, not a maximum count.
    """
    groups = []
    for source, rows in observations:
        for row in exact_matches(rows, rectangle):
            b = box(row)
            def overlaps_word(other):
                a = box(other)
                return (max(a['x'], b['x']) < min(a['x']+a['width'], b['x']+b['width']) and
                        max(a['y'], b['y']) < min(a['y']+a['height'], b['y']+b['height']))
            overlaps = [group for group in groups if overlaps_word(group['row'])]
            if len(overlaps) > 1:
                raise RuntimeError('Ambiguous overlapping exact-token evidence')
            if overlaps:
                if box(overlaps[0]['row']) != b:
                    raise RuntimeError('Token layouts disagree on exact token geometry')
                if source in overlaps[0]['sources']:
                    raise RuntimeError('Duplicate exact-token rows in one OCR pass')
                overlaps[0]['sources'].append(source)
            else:
                groups.append(dict(row=row, sources=[source]))
    return [group['row'] for group in groups], groups


def snapshot(smoke, label, baseline, present, *, health_fallback=False, token_psm=6,
             health_psm=6, health_footer=False, after_capture=None):
    if after_capture is not None and (not callable(after_capture) or present or baseline is None):
        raise RuntimeError('Input finalization requires a final absence capture')
    if health_psm not in (6, 11):
        raise RuntimeError('Unsupported health anchor layout')
    if token_psm not in (6,11) or (token_psm==11 and (not present or baseline is None)):
        raise RuntimeError('Alternate token layout requires a current-cycle presence baseline')
    def geometry(suffix):
        result = smoke.run(['swaymsg', '-t', 'get_tree', '-r'], capture_output=True, text=True)
        (smoke.out / (label + suffix + '-tree.json')).write_text(result.stdout)
        return owned_rectangle(json.loads(result.stdout), smoke.app.pid)
    rectangle = geometry('-before')
    if baseline is not None and rectangle != baseline['rectangle']:
        raise RuntimeError('App rectangle or identity changed during visual oracle')
    outputs = smoke.run(['swaymsg', '-t', 'get_outputs', '-r'], capture_output=True, text=True)
    (smoke.out / (label + '-outputs.json')).write_text(outputs.stdout)
    active = [item for item in json.loads(outputs.stdout) if item.get('active')]
    if (len(active) != 1 or active[0].get('scale') != 1 or
            active[0].get('transform') != 'normal' or active[0].get('rect') != OUTPUT_RECT):
        raise RuntimeError('Visual preedit fixture requires its verified scale-one output')
    smoke.screenshot(label)
    if geometry('-after') != rectangle:
        raise RuntimeError('App geometry changed across screenshot')
    image = smoke.out / (label + '.png')
    dimensions = smoke.run(['identify', '-format', '%w %h', str(image)],
                           capture_output=True, text=True).stdout
    if dimensions != '1280 900':
        raise RuntimeError('Unexpected screenshot dimensions or image count')
    image_sha256 = hashlib.sha256(image.read_bytes()).hexdigest()
    # All input is complete and the final image is now captured with
    # owned geometry and immutable provenance. End/drain the input collector
    # before passive OCR; no later input is allowed until analysis succeeds.
    if after_capture is not None:
        after_capture()
        if hashlib.sha256(image.read_bytes()).hexdigest() != image_sha256:
            raise RuntimeError('Screenshot changed while finalizing input')
    rows = smoke.words(label, psm=6, capture=False)
    validate_rows(rows)
    # Layout is chosen by the caller before capture, never as a response to OCR
    # content. Primary rows remain validated; only rendered presence may use 11.
    token_rows = rows
    token_region = None
    token_observations = [('whole-image-psm6', rows)]
    legacy_token_pair = None
    if REFERENCE_SHELL_HEALTH:
        token_rows, token_region = reference_token_rows(smoke,label,image,rectangle,token_psm)
        token_observations.append((f'whole-native-canvas-psm{token_psm}', token_rows))
    if token_psm == 11:
        if not REFERENCE_SHELL_HEALTH:
            token_rows = smoke.words(label, psm=11, capture=False)
        validate_rows(token_rows)
        primary = reference_token_rows(smoke,label,image,rectangle,6)[0] if REFERENCE_SHELL_HEALTH else rows
        primary_tokens = exact_matches(primary, rectangle)
        selected_tokens = exact_matches(token_rows, rectangle)
        if not (REFERENCE_SHELL_HEALTH and REFERENCE_INLINE_BODY) and (len(primary_tokens) > 1 or (primary_tokens and
                [box(r) for r in primary_tokens] != [box(r) for r in selected_tokens])):
            raise RuntimeError('Token layouts disagree on exact token geometry')
        if REFERENCE_SHELL_HEALTH and REFERENCE_INLINE_BODY:
            legacy_token_pair = primary_tokens, selected_tokens
            token_observations.append(('whole-native-canvas-psm6', primary))
    # The footer is sparse text regardless of the terminal's content layout.
    # Callers may select that layout before capture, for the entire lifecycle.
    health_rows = rows
    if health_psm == 11:
        health_rows = token_rows if token_psm == 11 else smoke.words(label, psm=11, capture=False)
        validate_rows(health_rows)
        if not present and exact_matches(health_rows, rectangle):
            raise RuntimeError('Sparse health layout still observes preedit token')
    footer_evidence = None
    health_ocr_psm = health_psm
    if health_footer:
        if REFERENCE_SHELL_HEALTH:
            footer_evidence = reference_header_health(smoke, label, image, rectangle)
            health_ocr_psm = None
        else:
            health_rows, footer_evidence = footer_health(smoke, label, image, rectangle)
            health_ocr_psm = 7
    native_anchor = footer_evidence['rectangle'] if REFERENCE_SHELL_HEALTH and health_footer else None
    anchors = [] if native_anchor is not None else exact_matches(health_rows, rectangle, HEALTH_ANCHOR)
    if (not health_footer and not anchors and health_fallback
            and health_psm == 6 and baseline is not None):
        # One alternate layout of the SAME immutable PNG, never a recapture or
        # an input retry. A known exact baseline box is required. Ambiguous or
        # displaced primary anchors cannot fall through to another analysis.
        alternate = smoke.words(label, psm=11, capture=False)
        validate_rows(alternate)
        anchors = exact_matches(alternate, rectangle, HEALTH_ANCHOR)
        if len(exact_matches(alternate, rectangle)) != int(present):
            raise RuntimeError('Alternate layout disagrees with preedit token count')
        health_ocr_psm = 11
    if hashlib.sha256(image.read_bytes()).hexdigest() != image_sha256:
        raise RuntimeError('Screenshot changed during OCR analysis')
    if native_anchor is None and len(anchors) != 1:
        raise RuntimeError('Missing or ambiguous exact OCR health anchor')
    anchor_box = native_anchor if native_anchor is not None else box(anchors[0])
    if baseline is not None and anchor_box != baseline['anchor_box']:
        raise RuntimeError('Native/OCR health anchor moved')
    body_evidence = token_groups = None
    body_contract = None
    spatial_witnesses = []
    native_plane_evidence = None
    if REFERENCE_SHELL_HEALTH and REFERENCE_INLINE_BODY:
        body_contract = inline_body_fixture_contract(smoke.config)
        body_observations, body_evidence = reference_body_observations(smoke, label, image, rectangle, body_contract)
        token_observations.extend(body_observations)
        if glass_profile.selected(smoke):
            authoritative, native_plane_evidence = painted_preedit_observations(smoke,label,image,rectangle,body_contract)
            matches = require_chip_observation_agreement(authoritative,token_observations,rectangle,
                                                        native_plane_evidence['planes'])
            token_groups = [dict(source=name,words=[box(w) for w in exact_matches(words,rectangle)])
                            for name,words in authoritative]
        else:
            if legacy_token_pair is not None:
                require_legacy_token_geometry(*legacy_token_pair, rectangle, body_observations)
            matches, token_groups = merge_exact_token_observations(token_observations, rectangle)
            registered = [word for _, body_rows in token_observations[1:]
                          for word in exact_matches(body_rows, rectangle)]
            for match in matches:
                if not any(box(word) == box(match) for word in registered):
                    if native_plane_evidence is None:
                        canvas, planes, pixels_digest = reference_native_plane_witnesses(smoke, image, rectangle, body_contract)
                        native_plane_evidence = dict(canvas=canvas, planes=planes, canvas_rgb_sha256=pixels_digest,
                                                     scope='independent geometry witness only; no extra multi-line OCR')
                    plane = require_native_plane_witness(match, rectangle, native_plane_evidence['canvas'],
                                                         native_plane_evidence['planes'])
                    spatial_witnesses.append(dict(word=box(match), plane=plane))
    else:
        matches = exact_matches(token_rows, rectangle)
    if hashlib.sha256(image.read_bytes()).hexdigest() != image_sha256:
        raise RuntimeError('Screenshot changed during native-body analysis')
    if len(matches) != int(present):
        raise RuntimeError(f'Expected {int(present)} exact preedit token, observed {len(matches)}')
    result = {'rectangle': rectangle, 'anchor_box': anchor_box, 'image': str(image),
              'expected_token_count': int(present), 'observed_token_count': len(matches),
              'matches': matches, 'image_sha256': image_sha256, 'health_ocr_psm': health_ocr_psm,
              'token_ocr_psm': token_psm}
    if token_region is not None:
        result['token_region'] = token_region
    if body_evidence is not None:
        result['native_body_regions'] = body_evidence
        result['token_observation_groups'] = token_groups
        result['native_body_contract'] = body_contract
        result['whole_image_native_plane_witnesses'] = spatial_witnesses
        result['native_plane_geometry'] = native_plane_evidence
        if glass_profile.selected(smoke):
            result['whole_image_token_ocr_psm'] = token_psm
            result['token_ocr_psm'] = 7
            result['token_observation_profile'] = 'production-preedit-chip-v1/end-caret/psm7'
    if footer_evidence is not None:
        result['health_header' if REFERENCE_SHELL_HEALTH else 'health_footer'] = footer_evidence
    (smoke.out / (label + '-visual.json')).write_text(json.dumps(result, indent=2))
    return result


def verify_restoration(smoke, before, during, after):
    """Compare pixel bytes, never PNG metadata; no cursor masks or tolerances."""
    if (before['observed_token_count'] != 0 or during['observed_token_count'] != 1 or
            after['observed_token_count'] != 0 or len(during['matches']) != 1):
        raise RuntimeError('Invalid preedit lifecycle for pixel comparison')
    if any(item['rectangle'] != before['rectangle'] or item['anchor_box'] != before['anchor_box']
           for item in (during, after)):
        raise RuntimeError('Pixel comparison requires stable ownership and anchor')
    region = box(during['matches'][0])
    if not contained(region, before['rectangle']['rect']):
        raise RuntimeError('Pixel comparison region outside owned surface')
    crop = f"{region['width']}x{region['height']}+{region['x']}+{region['y']}"
    pixels = []
    for label, item in [('before', before), ('during', during), ('after', after)]:
        raw = smoke.run(['convert', item['image'], '-crop', crop, '+repage',
                         '-colorspace', 'sRGB', '-alpha', 'off', '-depth', '8', 'RGB:-'],
                        capture_output=True).stdout
        if len(raw) != region['width'] * region['height'] * 3:
            raise RuntimeError('Wrong raw RGB crop byte count')
        (smoke.out / ('preedit-region-' + label + '.rgb')).write_bytes(raw)
        pixels.append(raw)
    result = {'region': region, 'format': 'sRGB RGB 8-bit, row-major, no alpha',
              'sha256': dict(zip(('before', 'during', 'after'),
                                [hashlib.sha256(raw).hexdigest() for raw in pixels])),
              'during_differs': pixels[1] != pixels[0], 'after_restored': pixels[2] == pixels[0]}
    (smoke.out / 'preedit-region-comparison.json').write_text(json.dumps(result, indent=2))
    if not result['during_differs'] or not result['after_restored']:
        raise RuntimeError('Preedit region did not change and restore exact baseline pixels')
    return result
