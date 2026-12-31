"""Failure-only diagnostic contracts; no real display input."""
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('visual', Path(__file__).with_name('native-ime-visual.py'))
visual = importlib.util.module_from_spec(spec)
spec.loader.exec_module(visual)


class EmptyCanvasTests(unittest.TestCase):
    def fixture(self, out):
        from PIL import Image
        image = out/'original.png'
        Image.new('RGB', (1280,900), (0,0,0)).save(image)
        config = out/'config.toml'
        config.write_text('font_size=14.0\nui_font_size=14.0\nline_spacing=1.0\nterminal_mode="chat"\n')
        rect = dict(id=5,pid=42,rect=dict(x=0,y=25,width=1280,height=875))
        canvas = visual.glass_profile.layout(rect['rect'])['center']
        smoke = SimpleNamespace(out=out, config=config, native_ui_profile='glass-v1',
            run=lambda args,**kw: subprocess.run(args,check=True,**kw), words=lambda *a,**kw: [])
        return smoke,image,rect,canvas

    def test_empty_remains_failure_with_zero_or_one_painted_chip(self):
        with tempfile.TemporaryDirectory() as d:
            smoke,image,rect,canvas = self.fixture(Path(d))
            original = hashlib.sha256(image.read_bytes()).hexdigest()
            for planes in ([],[{'rectangle':dict(x=362,y=238,width=185,height=18)}]):
                with patch.object(visual,'REFERENCE_INLINE_BODY',True), \
                     patch.object(visual.glass_profile,'header_paint',return_value={'selected_mode':'chat'}), \
                     patch.object(visual,'reference_native_plane_witnesses',return_value=(canvas,planes,'a'*64)):
                    with self.assertRaisesRegex(RuntimeError,'Empty OCR cannot establish absence'):
                        visual.reference_token_rows(smoke,'check',image,rect,6)
                    record=json.loads((smoke.out/'check-empty-native-canvas.json').read_text())
                    self.assertIs(record['acceptance'],False)
                    self.assertEqual(record['header_status'],'observed')
                    self.assertEqual(record['plane_count'],len(planes))
                    self.assertEqual(record['image_sha256'],original)
                    self.assertTrue(record['image_unchanged'])
                    self.assertEqual(record['canvas_crop_sha256'],
                        hashlib.sha256((smoke.out/'check-native-canvas.png').read_bytes()).hexdigest())
                    self.assertEqual(hashlib.sha256(image.read_bytes()).hexdigest(),original)

    def test_independent_diagnostic_failures_never_hide_ocr_failure(self):
        with tempfile.TemporaryDirectory() as d:
            smoke,image,rect,canvas = self.fixture(Path(d))
            with patch.object(visual,'REFERENCE_INLINE_BODY',True), \
                 patch.object(visual.glass_profile,'header_paint',side_effect=RuntimeError('fixture')), \
                 patch.object(visual,'reference_native_plane_witnesses',side_effect=RuntimeError('fixture')):
                with self.assertRaisesRegex(RuntimeError,'Empty OCR cannot establish absence'):
                    visual.reference_token_rows(smoke,'check',image,rect,6)
            record=json.loads((smoke.out/'check-empty-native-canvas.json').read_text())
            self.assertEqual(record['header_status'],'unavailable')
            self.assertEqual(record['planes_status'],'unavailable')
            self.assertIs(record['acceptance'],False)
            with patch.object(visual,'REFERENCE_INLINE_BODY',True), \
                 patch.object(visual,'record_empty_native_canvas',side_effect=OSError('fixture')):
                with self.assertRaisesRegex(RuntimeError,'Empty OCR cannot establish absence'):
                    visual.reference_token_rows(smoke,'check',image,rect,6)

    def test_nonempty_primary_and_legacy_do_not_call_diagnostic(self):
        with tempfile.TemporaryDirectory() as d:
            smoke,image,rect,canvas = self.fixture(Path(d))
            smoke.words=lambda *a,**kw:[dict(level='5',conf='90',text='healthy',
                                              left='1',top='1',width='20',height='10')]
            with patch.object(visual,'REFERENCE_INLINE_BODY',True), \
                 patch.object(visual,'record_empty_native_canvas') as diagnostic:
                words,_=visual.reference_token_rows(smoke,'check',image,rect,6)
                self.assertEqual(len(words),1)
                diagnostic.assert_not_called()
            smoke.words=lambda *a,**kw:[]
            with patch.object(visual,'REFERENCE_INLINE_BODY',False), \
                 patch.object(visual,'record_empty_native_canvas') as diagnostic:
                with self.assertRaisesRegex(RuntimeError,'Empty OCR cannot establish absence'):
                    visual.reference_token_rows(smoke,'check',image,rect,6)
                diagnostic.assert_not_called()


if __name__=='__main__':
    unittest.main()
