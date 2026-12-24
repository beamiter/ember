"""Pure glass observation registration and paint negatives; no native/IME run."""
import importlib.util
import json
import os
from pathlib import Path
import re
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from PIL import Image, ImageDraw

spec = importlib.util.spec_from_file_location('glass_profile_test', Path(__file__).with_name('native_glass_profile.py'))
g = importlib.util.module_from_spec(spec); spec.loader.exec_module(g)

def module(name, file):
    spec=importlib.util.spec_from_file_location(name,Path(__file__).with_name(file))
    result=importlib.util.module_from_spec(spec);spec.loader.exec_module(result)
    return result

visual=module('glass_visual_test','native-ime-visual.py')
pilot=module('glass_search_test','native-block-search-observer-pilot.py')
recovery=module('glass_recovery_test','native-session-recovery.py')


class GlassProfileTests(unittest.TestCase):
    owned = dict(x=24, y=24, width=1612, height=976)

    def frame(self, mode='block'):
        image = Image.new('RGB', (1660, 1024), (17, 33, 71))
        r = g.mode_slot(self.owned, mode)
        draw=ImageDraw.Draw(image)
        draw.rounded_rectangle((r['x'],r['y'],r['x']+r['width']-1,r['y']+r['height']-1), radius=6, fill=(69,105,207))
        draw.text((r['x']+12,r['y']+10),mode.title(),fill=(239,245,255))
        return image

    def test_reference_domains_use_full_input_and_exclude_actual_control_row(self):
        p = g.layout(dict(x=0,y=0,width=1612,height=976))
        self.assertEqual(p['header'], dict(x=0,y=0,width=1612,height=42))
        self.assertEqual(p['center'], dict(x=328,y=91,width=994,height=875))
        self.assertEqual(p['terminal'], dict(x=338,y=101,width=974,height=821))
        self.assertEqual(p['native_body'], dict(x=338,y=101,width=974,height=834))
        self.assertEqual(p['native_body']['y']+p['native_body']['height'],935)

    def test_revision3_domains_register_native_rows_and_columns_at_the_same_cell_size(self):
        current = g.layout(dict(x=0,y=0,width=1612,height=976))['terminal']
        previous = dict(width=859,height=648)
        # Compare real observation space at unchanged 8px columns/18px rows.
        self.assertEqual((current['width']//8, current['height']//18), (121, 45))
        self.assertEqual(current['width']//8 - previous['width']//8, 14)
        self.assertEqual(current['height']//18 - previous['height']//18, 9)

    def test_compact_mode_slots_keep_touch_targets_inside_the_topbar(self):
        for width in (700, 959, 960, 1179, 1180, 1279, 1280, 1612):
            owned = dict(x=24,y=25,width=width,height=704)
            topbar = g.layout(owned)['header']
            slots = [g.mode_slot(owned, mode) for mode in ('shell', 'block', 'unified', 'chat')]
            for slot in slots:
                self.assertTrue(g.contained(slot, topbar))
                self.assertEqual((slot['width'], slot['height']), (67, 26))
            for left, right in zip(slots, slots[1:]):
                self.assertEqual(right['x'] - left['x'] - left['width'], 4)

    def test_default_eva_reserve_matches_independently_captured_mode_coordinates(self):
        owned = dict(x=0, y=25, width=1280, height=875)
        self.assertEqual(g.mode_slot(owned, 'block'), dict(x=947, y=33, width=67, height=26))
        # Literal bounds keep the expected paint independent of the locator.
        image = Image.new('RGB', (1280, 900), (15, 24, 38))
        draw = ImageDraw.Draw(image)
        draw.rounded_rectangle((948, 34, 1012, 57), radius=6, fill=(69,105,207))
        draw.text((960, 42), 'Block', fill=(239,245,255))
        self.assertEqual(g.header_paint(image, owned, 'block')['selected_mode'], 'block')
        # The previous observation domain (no Eva reserve) cannot stand in
        # for a real default-enabled frame, even though it partly overlaps.
        old = Image.new('RGB', (1280, 900), (15, 24, 38))
        ImageDraw.Draw(old).rounded_rectangle((985, 33, 1051, 58), radius=6, fill=(69,105,207))
        with self.assertRaises(RuntimeError):
            g.header_paint(old, owned, 'block')

    def test_offset_short_narrow_and_threshold_are_exact(self):
        for width,height in [(700,640),(1179,704),(1180,704),(1280,875)]:
            plain=g.layout(dict(x=0,y=0,width=width,height=height))
            offset=g.layout(dict(x=24,y=25,width=width,height=height))
            for name in ('header','center','native_body','terminal'):
                self.assertEqual(offset[name], dict(plain[name],x=plain[name]['x']+24,y=plain[name]['y']+25))
        self.assertEqual(g.layout(dict(x=0,y=0,width=1179,height=704))['center']['width'],851)
        self.assertEqual(g.layout(dict(x=0,y=0,width=1180,height=704))['center']['width'],562)
        for bad in [dict(x=0,y=0,width=699,height=640),dict(x=0,y=0,width=1280.5,height=900),dict(x=-1,y=0,width=1280,height=900)]:
            with self.assertRaises(RuntimeError):g.layout(bad)

    def test_selected_mode_is_real_paint_independent_of_background(self):
        for mode in ('shell','block','unified','chat'):
            image=self.frame(mode)
            self.assertEqual(g.header_paint(image,self.owned,mode)['selected_mode'],mode)
            self.assertEqual(g.header_paint(image,self.owned)['selected_mode'],mode)

    def test_wrong_mode_missing_duplicate_old_palette_and_one_pixel_cannot_witness(self):
        with self.assertRaises(RuntimeError):g.header_paint(self.frame('chat'),self.owned,'block')
        for case in ('missing','duplicate','old','one-pixel','foreign','partial'):
            image=self.frame()
            draw=ImageDraw.Draw(image)
            r=g.mode_slot(self.owned,'block')
            if case in ('missing','old','one-pixel','partial'):
                draw.rectangle((r['x'],r['y'],r['x']+r['width']-1,r['y']+r['height']-1),fill=(62,108,255) if case=='old' else (0,0,0))
            if case=='one-pixel':draw.point((r['x']+5,r['y']+5),fill=(69,105,207))
            if case=='partial':draw.rectangle((r['x'],r['y'],r['x']+20,r['y']+40),fill=(69,105,207))
            if case=='duplicate':
                c=g.mode_slot(self.owned,'chat');draw.rounded_rectangle((c['x'],c['y'],c['x']+c['width']-1,c['y']+c['height']-1),radius=6,fill=(69,105,207))
            if case=='foreign':
                draw.rectangle((r['x'],r['y'],r['x']+r['width']-1,r['y']+r['height']-1),fill=(0,0,0));draw.rectangle((2,2,100,50),fill=(69,105,207))
            with self.subTest(case=case),self.assertRaises(RuntimeError):g.header_paint(image,self.owned)

    def test_unknown_profile_and_offscreen_window_reject(self):
        class Smoke:native_ui_profile='unknown'
        with self.assertRaises(RuntimeError):g.selected(Smoke())
        with self.assertRaises(RuntimeError):g.header_paint(Image.new('RGB',(100,100)),self.owned)


class SyntheticSmoke:
    """Socket-free orchestration double, never native input/paint evidence."""
    native_ui_profile='glass-v1'
    backend='wayland'
    recovery_window=5

    def __init__(self,out):
        self.out=Path(out);self.config=self.out/'config.toml'
        self.config.write_text('terminal_mode="block"\nfont_size=14\nui_font_size=14\nline_spacing=1\n')
        self.app=SimpleNamespace(pid=os.getpid(),poll=lambda:None)
        self.transcript=self.out/'sentinels.txt'
        self.transcript.write_text(f'preedit-switch-ready:{os.getpid()}:/dev/pts/99\n')
        self.rect=dict(x=0,y=0,width=1280,height=900)
        self.present=False;self.partial=False;self.only_whole=False;self.shift_body=0;self.shift_chip=0
        self.tree_calls=0;self.mutate_after=None;self.focused=True;self.pid=self.app.pid
        self.captures=[]

    def screenshot(self,label):
        self.captures.append(label)
        image=Image.new('RGB',(1280,900),(21,34,61));draw=ImageDraw.Draw(image)
        r=g.mode_slot(self.rect,'block')
        draw.rounded_rectangle((r['x'],r['y'],r['x']+r['width']-1,r['y']+r['height']-1),radius=6,fill=(69,105,207))
        draw.text((r['x']+12,r['y']+10),'Block',fill=(239,245,255))
        if self.present:
            chip = self.chip_box()
            draw.rounded_rectangle((chip['x'],chip['y'],chip['x']+chip['width']-1,
                                    chip['y']+chip['height']-1),radius=3,fill=(231,237,253))
            caret = chip['x'] + chip['width'] - 14
            for x in range(chip['x']+10,caret-2,8):
                draw.rectangle((x,chip['y']+5,x+2,chip['y']+15),fill=(40,52,76))
            draw.line((caret,chip['y']+1,caret,chip['y']+chip['height']-2),fill=(40,52,76))
        image.save(self.out/(label+'.png'))

    def token_box(self):
        body = g.layout(self.rect)['native_body']
        return dict(x=380, y=body['y']+body['height']-20, width=180, height=10)

    def chip_box(self):
        token=self.token_box()
        return dict(x=token['x']-10,y=token['y']-4,width=204,height=18)

    def run(self,args,**kwargs):
        if args[:3]==['swaymsg','-t','get_tree']:
            self.tree_calls+=1;rect=dict(self.rect)
            if self.mutate_after and self.tree_calls%2==0:rect.update(self.mutate_after)
            node=dict(app_id='io.github.beamiter.ember',pid=self.pid,id=5,focused=self.focused,rect=rect)
            return SimpleNamespace(stdout=json.dumps(dict(nodes=[node])))
        if args[:3]==['swaymsg','-t','get_outputs']:
            return SimpleNamespace(stdout=json.dumps([dict(active=True,scale=1,transform='normal',rect=visual.OUTPUT_RECT)]))
        if args[0]=='identify':
            with Image.open(args[-1]) as image:return SimpleNamespace(stdout=f'{image.width} {image.height}')
        if args[0]=='convert':
            with Image.open(args[1]) as image:
                image=image.convert('RGB')
                if '-crop' in args:
                    w,h,x,y=map(int,re.fullmatch(r'(\d+)x(\d+)\+(\d+)\+(\d+)',args[args.index('-crop')+1]).groups())
                    image=image.crop((x,y,x+w,y+h))
                if args[-1]=='RGB:-':return SimpleNamespace(stdout=image.tobytes())
                image.save(args[-1]);return SimpleNamespace(stdout=b'')
        raise AssertionError(args)

    def words(self,label,**kwargs):
        domains=g.layout(self.rect)
        crop=self.chip_box() if '-painted-preedit-' in label else domains['native_body'] if '-native-body-' in label else domains['center'] if label.endswith('-native-canvas') else dict(x=0,y=0)
        def word(text,x,y,w=180,h=18):
            return dict(level='5',conf='95',text=text,left=str(x-crop['x']),top=str(y-crop['y']),width=str(w),height=str(h))
        rows=[] if '-painted-preedit-' in label else [word('status',400,300,w=45,h=14)]
        if self.present and not (self.only_whole and crop['x']):
            text='X'+visual.PREEDIT_TOKEN if self.partial else visual.PREEDIT_TOKEN
            token = self.token_box()
            shift=self.shift_chip if '-painted-preedit-' in label else self.shift_body if '-native-body-' in label else 0
            rows.append(word(text,token['x']+shift,token['y'],w=token['width'],h=token['height']))
        return rows


class GlassIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory();self.addCleanup(self.temp.cleanup)
        self.smoke=SyntheticSmoke(self.temp.name)
        for name in ('REFERENCE_SHELL_HEALTH','REFERENCE_INLINE_BODY'):
            p=patch.object(visual,name,True);p.start();self.addCleanup(p.stop)

    def test_recovery_startup_discards_configure_frame_then_requires_stable_paint(self):
        before = dict(id=5, pid=self.smoke.app.pid, rect=dict(self.smoke.rect))
        changed = dict(before, rect=dict(self.smoke.rect, height=875))
        def bounded_probe(probe, label, timeout):
            self.assertEqual(timeout, 30)
            self.assertFalse(probe(), 'a configure-spanning screenshot is not evidence')
            self.assertTrue(probe(), 'only a new stable owned screenshot can pass')
        with patch.object(recovery.glass_profile, 'owned_window', side_effect=[before, changed, before, before]), \
                patch.object(recovery.driver, 'wait_for', side_effect=bounded_probe):
            recovery.wait_startup_surface(self.smoke)
        observations = json.loads((self.smoke.out / 'startup-paint.json').read_text())['observations']
        self.assertEqual(len(observations), 2)
        self.assertIn('rejected', observations[0])
        self.assertNotIn('witness', observations[0])
        self.assertEqual(observations[1]['witness']['selected_mode'], 'block')
        self.assertEqual(self.smoke.captures, ['startup-paint-01', 'startup-paint-02'])

    def test_recovery_startup_never_adopts_replacement_identity_between_retries(self):
        before = dict(id=5, pid=self.smoke.app.pid, rect=dict(self.smoke.rect))
        configured = dict(before, rect=dict(self.smoke.rect, height=875))
        replacement = dict(before, id=6)
        def bounded_probe(probe, *args, **kwargs):
            self.assertFalse(probe())
            probe()
        with patch.object(recovery.glass_profile, 'owned_window', side_effect=[before, configured, replacement]), \
                patch.object(recovery.driver, 'wait_for', side_effect=bounded_probe):
            with self.assertRaisesRegex(RuntimeError, 'identity changed while awaiting'):
                recovery.wait_startup_surface(self.smoke)
        self.assertEqual(self.smoke.captures, ['startup-paint-01'])

    def test_recovery_startup_identity_change_still_fails_immediately(self):
        before = dict(id=5, pid=self.smoke.app.pid, rect=dict(self.smoke.rect))
        after = dict(before, id=6)
        with patch.object(recovery.glass_profile, 'owned_window', side_effect=[before, after]), \
                patch.object(recovery.driver, 'wait_for', side_effect=lambda probe, *args, **kwargs: probe()):
            with self.assertRaisesRegex(RuntimeError, 'identity changed'):
                recovery.wait_startup_surface(self.smoke)
        self.assertEqual(self.smoke.captures, ['startup-paint-01'])

    def capture(self,label,present,baseline=None):
        self.smoke.present=present
        return visual.snapshot(self.smoke,label,baseline,present,health_footer=True)

    def test_snapshot_lifecycle_keeps_authoritative_chip_coordinates_and_restore(self):
        before=self.capture('before',False)
        during=self.capture('during',True,before)
        after=self.capture('after',False,before)
        self.assertEqual([item['observed_token_count'] for item in (before,during,after)],[0,1,0])
        token = self.smoke.token_box()
        self.assertEqual(visual.box(during['matches'][0]),token)
        terminal = g.layout(self.smoke.rect)['terminal']
        self.assertGreater(token['y']+token['height'],terminal['y']+terminal['height'])
        self.assertTrue(g.contained(token, g.layout(self.smoke.rect)['native_body']))
        self.assertEqual(during['native_body_regions'][0]['rectangle'],g.layout(self.smoke.rect)['native_body'])
        self.assertEqual(during['token_observation_groups'][0]['source'],'during-painted-preedit-0')
        self.assertEqual(during['native_plane_geometry']['observations'][0]['ocr_psm'],7)
        self.assertEqual(during['token_ocr_psm'],7)
        self.assertEqual(during['token_observation_profile'],'production-preedit-chip-v1/end-caret/psm7')
        plane = during['native_plane_geometry']['planes'][0]
        self.assertEqual(plane['rectangle'],self.smoke.chip_box())
        self.assertEqual(plane['text_rectangle'],dict(self.smoke.chip_box(),width=190))
        with Image.open(during['native_plane_geometry']['observations'][0]['image']) as cropped:
            self.assertEqual(cropped.size,(190,18))
        self.assertTrue(visual.verify_restoration(self.smoke,before,during,after)['after_restored'])
        self.assertEqual(self.smoke.captures,['before','during','after'])

    def test_partial_word_whole_only_and_out_of_chip_observations_are_rejected(self):
        for field,value,reason in [('partial',True,'Expected 1'),('only_whole',True,'authoritative painted chip'),('shift_body',30,'authoritative painted chip'),('shift_chip',21,'crosses')]:
            with self.subTest(field=field):
                setattr(self.smoke,field,value)
                with self.assertRaisesRegex(RuntimeError,reason):self.capture(field,True)
                setattr(self.smoke,field,False)

    def test_one_pixel_diagnostic_segmentation_does_not_add_another_token(self):
        self.smoke.shift_body=1
        during=self.capture('segmented',True)
        self.assertEqual(during['observed_token_count'],1)
        self.assertEqual(visual.box(during['matches'][0]),self.smoke.token_box())

    def test_header_missing_and_wrong_configured_mode_cannot_satisfy_real_sentinel(self):
        self.smoke.screenshot('health');image=self.smoke.out/'health.png'
        self.smoke.config.write_text('terminal_mode="chat"\n')
        with self.assertRaisesRegex(RuntimeError,'wrong-mode'):
            visual.reference_header_health(self.smoke,'wrong',image,dict(rect=self.smoke.rect))
        self.smoke.config.write_text('terminal_mode="block"\n');Image.new('RGB',(1280,900)).save(image)
        with self.assertRaisesRegex(RuntimeError,'Absent'):
            visual.reference_header_health(self.smoke,'missing',image,dict(rect=self.smoke.rect))

    def test_owned_focus_pid_and_changed_geometry_are_not_replaced_by_paint(self):
        for field,value in [('focused',False),('pid',self.smoke.app.pid+1)]:
            old=getattr(self.smoke,field);setattr(self.smoke,field,value)
            with self.subTest(field=field),self.assertRaisesRegex(RuntimeError,'identity/focus'):g.owned_window(self.smoke)
            setattr(self.smoke,field,old)
        self.smoke.mutate_after=dict(width=1279)
        with self.assertRaisesRegex(RuntimeError,'geometry changed'):self.capture('moved',False)

    def test_search_domain_does_not_follow_target_words_or_alpha_palette(self):
        self.smoke.screenshot('search')
        with Image.open(self.smoke.out/'search.png') as image:
            r=g.layout(self.smoke.rect)['terminal']
            expected=(r['x'],r['y'],r['x']+r['width'],r['y']+r['height'])
            self.assertEqual(pilot.terminal_rectangle(image,(0,0,1280,900),profile='glass-v1'),expected)
            ImageDraw.Draw(image).text((500,500),'QUERY_NEIGHBOR_TARGET',fill=(255,255,255))
            self.assertEqual(pilot.terminal_rectangle(image,(0,0,1280,900),profile='glass-v1'),expected)

    def test_recovery_startup_requires_real_owned_selected_control_paint(self):
        with patch.object(recovery.driver,'wait_for',side_effect=lambda predicate,*a,**k:self.assertTrue(predicate())):
            recovery.wait_startup_surface(self.smoke)
        record=json.loads((self.smoke.out/'startup-paint.json').read_text())
        self.assertEqual(record['observations'][0]['witness']['selected_mode'],'block')
        self.smoke.tree_calls=0;self.smoke.mutate_after=dict(width=1279)
        def expire_without_stable_frame(predicate, *args, **kwargs):
            for _ in range(3):
                self.assertFalse(predicate())
            raise RuntimeError('Timed out: no stable startup geometry')
        with patch.object(recovery.driver, 'wait_for', side_effect=expire_without_stable_frame):
            with self.assertRaisesRegex(RuntimeError, 'Timed out'):
                recovery.wait_startup_surface(self.smoke)
        record = json.loads((self.smoke.out / 'startup-paint.json').read_text())
        self.assertEqual(len(record['observations']), 3)
        self.assertTrue(all('rejected' in row and 'witness' not in row for row in record['observations']))


if __name__=='__main__':unittest.main()
