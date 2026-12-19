"""Exact Settings Save OCR on unchanged captured pixels of one owned surface."""
import csv
import io
import json
from pathlib import Path


def owned_rect(tree, pid):
    matches=[]
    def visit(node):
        if node.get('app_id') == 'io.github.beamiter.ember':matches.append(node)
        for child in node.get('nodes', []) + node.get('floating_nodes', []):visit(child)
    visit(tree)
    if len(matches)!=1 or matches[0].get('pid')!=pid or matches[0].get('focused') is not True:
        raise RuntimeError('Settings screenshot ownership/focus mismatch')
    node=matches[0];rect=node['rect']
    if (any(type(rect.get(k)) is not int for k in ('x','y','width','height')) or
            min(rect['width'],rect['height'])<=0 or min(rect['x'],rect['y'])<0 or
            rect['x']+rect['width']>1280 or rect['y']+rect['height']>900):
        raise RuntimeError('Invalid Settings owned rectangle')
    return {'id':node['id'],'pid':pid,'rect':rect}


def exact_save(rows, owned, dimensions):
    matches=[r for r in rows if r['text'].strip()=='Save']
    if len(matches)>1:raise RuntimeError('Ambiguous exact Settings Save')
    if not matches:return None
    row=matches[0];x,y,w,h=(int(row[k]) for k in ('left','top','width','height'));r=owned['rect']
    if (w<=0 or h<=0 or x<0 or y<0 or x+w>dimensions[0] or y+h>dimensions[1] or
            x<r['x'] or y<r['y'] or x+w>r['x']+r['width'] or y+h>r['y']+r['height']):
        raise RuntimeError('Settings Save outside owned screenshot')
    return row


def click_save(smoke, label):
    if smoke.backend not in ('x11', 'wayland') or not label.endswith('-mode-save'):
        raise RuntimeError('Save fallback is limited to native Settings mode save')
    def geometry(suffix):
        if smoke.backend == 'x11':
            window = smoke.app_window()
            if window is None:
                raise RuntimeError('Settings native window is unavailable')
            pid = smoke.run(['xdotool', 'getwindowpid', str(window)], capture_output=True, text=True).stdout.strip()
            focus = smoke.run(['xdotool', 'getwindowfocus'], capture_output=True, text=True).stdout.strip()
            reply = smoke.run(['xdotool', 'getwindowgeometry', '--shell', str(window)], capture_output=True, text=True)
            values = dict(line.split('=', 1) for line in reply.stdout.splitlines() if '=' in line)
            rect = {key: int(values[field]) for key, field in (
                ('x', 'X'), ('y', 'Y'), ('width', 'WIDTH'), ('height', 'HEIGHT'))}
            if pid != str(smoke.app.pid) or focus != str(window):
                raise RuntimeError('Settings screenshot ownership/focus mismatch')
            if (min(rect['x'], rect['y']) < 0 or min(rect['width'], rect['height']) <= 0
                    or rect['x'] + rect['width'] > 1280 or rect['y'] + rect['height'] > 900):
                raise RuntimeError('Invalid Settings owned rectangle')
            owned = {'id': str(window), 'pid': smoke.app.pid, 'rect': rect}
            (smoke.out / (label + suffix + '-tree.json')).write_text(json.dumps(owned, indent=2))
            return owned
        reply=smoke.run(['swaymsg','-t','get_tree','-r'],capture_output=True,text=True)
        (smoke.out/(label+suffix+'-tree.json')).write_text(reply.stdout)
        return owned_rect(json.loads(reply.stdout),smoke.app.pid)
    def dimensions(path, scale=1):
        result=smoke.run(['identify','-format','%w %h',str(path)],capture_output=True,text=True).stdout
        expected=(1280*scale,900*scale)
        if result!=f'{expected[0]} {expected[1]}':raise RuntimeError('Settings Save image dimensions changed')
        return expected
    owned=geometry('-before')
    rows=smoke.words(label)
    original=smoke.out/(label+'.png');size=dimensions(original)
    if geometry('-after')!=owned:raise RuntimeError('Settings geometry changed across screenshot')
    row=exact_save(rows,owned,size)
    if row is None:
        row=exact_save(smoke.words(label,psm=6,capture=False),owned,size)
    if row is None:
        transformed=smoke.out/(label+'-gray-inverted.png')
        # Remove the glass-v1 blue fill's chroma before OCR. White glyph
        # pixels remain unchanged; no text, case or character is repaired.
        command=['convert',str(original),'-fx',
                 '(u.b-u.r>60/255 && u.b-u.g>40/255)?0.08:u',
                 '-colorspace','Gray','-negate','-resize','200%',str(transformed)]
        smoke.run(command)
        dimensions(transformed,scale=2)
        # Sparse-text segmentation can merge the button with a terminal
        # line behind the dialog. Reuse the same 2x pixels and page modes
        # as the original observation. Only zero matches allow another pass.
        observations = []
        for mode, suffix in [(11, ''), (6, '-psm6')]:
            reply = smoke.run(['tesseract', str(transformed), 'stdout', '--psm', str(mode), 'tsv'],
                              capture_output=True, text=True)
            tsv = smoke.out / (label + '-gray-inverted' + suffix + '.tsv')
            tsv.write_text(reply.stdout)
            observations.append({'psm': mode, 'tsv': tsv.name})
            rows = []
            for word in csv.DictReader(io.StringIO(reply.stdout), delimiter='\t', quoting=csv.QUOTE_NONE):
                if not word['text'].strip():
                    continue
                x, y, w, h = (int(word[k]) for k in ('left', 'top', 'width', 'height'))
                if min(x, y) < 0 or min(w, h) <= 0 or x+w > size[0]*2 or y+h > size[1]*2:
                    raise RuntimeError('Scaled Settings Save OCR outside observation')
                left, top = x//2, y//2
                rows.append(dict(word, left=str(left), top=str(top),
                                 width=str((x+w+1)//2-left), height=str((y+h+1)//2-top)))
            (smoke.out / (label + '-transform.json')).write_text(json.dumps({
                'algorithm': 'Fixed glass-v1 blue chroma suppression, grayscale inversion, fixed 2x observation',
                'blue_minus_red_threshold': 60, 'blue_minus_green_threshold': 40, 'neutral_channel': 0.08,
                'ocr_scale': 2, 'command': command, 'dimensions': size, 'owned': owned,
                'observations': observations,
            }, indent=2))
            row = exact_save(rows, owned, size)
            if row is not None:
                break
    if row is None:raise RuntimeError('Absent exact Settings Save')
    if geometry('-preclick')!=owned:raise RuntimeError('Settings geometry changed before click')
    smoke.click(int(row['left'])+int(row['width'])//2,int(row['top'])+int(row['height'])//2)
