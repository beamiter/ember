#!/usr/bin/env python3
"""Isolated production-method contracts; not native clipboard acceptance."""
import ast
import json
from pathlib import Path
import subprocess
import tempfile
import types
import unittest
from unittest import mock


source = Path(__file__).with_name('native-desktop-smoke.py').read_text()
tree = ast.parse(source)
methods = [node for cls in tree.body if isinstance(cls, ast.ClassDef)
           for node in cls.body if isinstance(node, ast.FunctionDef)
           and node.name in {'own_clipboard', 'wait_for_wayland_clipboard', 'record_clipboard_readback_failure'}]
namespace = {'json': json, 'subprocess': subprocess}
exec(compile(ast.Module(body=methods, type_ignores=[]), '<production-methods>', 'exec'), namespace)


class Clock:
    def __init__(self):
        self.now = 0.0
        self.sleeps = []

    def monotonic(self):
        return self.now

    def sleep(self, duration):
        self.sleeps.append(duration)
        self.now += duration


class ReadbackTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.owner = mock.Mock()
        self.owner.poll.return_value = None
        self.clock = Clock()
        self.driver = types.SimpleNamespace(out=Path(self.temp.name), backend='wayland', env={}, logs=[], processes=[])
        for name in ('own_clipboard', 'wait_for_wayland_clipboard', 'record_clipboard_readback_failure'):
            setattr(self.driver, name, types.MethodType(namespace[name], self.driver))
        self.addCleanup(lambda: [log.close() for log in self.driver.logs])

    def exercise(self, result=None, error=None, observations=None):
        self.driver.read_clipboard = mock.Mock(
            return_value=result, side_effect=observations if observations is not None else error)
        with (
            mock.patch.object(subprocess, 'Popen', return_value=self.owner) as spawn,
            mock.patch.dict(namespace, {'time': self.clock}),
        ):
            try:
                self.driver.own_clipboard('private-payload', 'synthetic-case')
            finally:
                spawn.assert_called_once()
                self.owner.stdin.write.assert_called_once_with(b'private-payload')
                self.owner.stdin.close.assert_called_once_with()
                self.assertEqual(self.clock.sleeps[0], 0.5)
                if self.driver.backend == 'wayland':
                    self.assertTrue(all(0 < call.kwargs['timeout'] <= 1.0
                                        for call in self.driver.read_clipboard.call_args_list))

    def evidence(self):
        text = (self.driver.out / 'clipboard-readback-failure.json').read_text()
        self.assertNotIn('private-payload', text)
        self.assertNotIn('private-stderr', text)
        self.assertNotIn('private-args', text)
        return json.loads(text)

    def test_success_has_no_failure_evidence(self):
        self.exercise(b'private-payload')
        self.assertEqual(self.driver.read_clipboard.call_count, 1)
        self.assertFalse((self.driver.out / 'clipboard-readback-failure.json').exists())

    def test_delayed_wayland_selection_passes_only_after_exact_readback(self):
        missing = subprocess.CalledProcessError(1, ['wl-paste'], output=b'', stderr=b'Nothing is copied\n')
        self.exercise(observations=[missing, b'old-selection', b'private-payload'])
        self.assertEqual(self.driver.read_clipboard.call_count, 3)
        self.assertLess(self.clock.now, 3)
        self.assertFalse((self.driver.out / 'clipboard-readback-failure.json').exists())

    def test_persistent_missing_selection_uses_a_single_bounded_window(self):
        missing = subprocess.CalledProcessError(1, ['wl-paste'], output=b'', stderr=b'No selection\n')
        with self.assertRaises(subprocess.CalledProcessError) as caught:
            self.exercise(error=missing)
        self.assertIs(caught.exception, missing)
        self.assertGreater(self.driver.read_clipboard.call_count, 1)
        self.assertEqual(self.clock.now, 3.0)
        self.assertEqual(self.evidence()['reader_returncode'], 1)

    def test_nonzero_exit_is_rethrown_without_retry_or_content(self):
        error = subprocess.CalledProcessError(1, ['private-args'], output=b'private-payload', stderr=b'private-stderr')
        with self.assertRaises(subprocess.CalledProcessError) as caught:
            self.exercise(error=error)
        self.assertIs(caught.exception, error)
        self.assertEqual(self.driver.read_clipboard.call_count, 1)
        data = self.evidence()
        self.assertEqual(data['reader_returncode'], 1)
        self.assertEqual(data['reader_stdout_bytes'], 15)
        self.assertEqual(data['reader_stderr_bytes'], 14)
        self.assertIsNone(data['owner_returncode'])
        self.assertFalse(data['reader_timeout'])

    def test_timeout_preserves_original_failure(self):
        error = subprocess.TimeoutExpired(['private-args'], 30, output=b'private-payload', stderr=b'private-stderr')
        with self.assertRaises(subprocess.TimeoutExpired):
            self.exercise(error=error)
        data = self.evidence()
        self.assertTrue(data['reader_timeout'])
        self.assertIsNone(data['owner_returncode'])

    def test_owner_exit_stops_readiness_without_starting_a_replacement(self):
        self.owner.poll.return_value = 7
        with self.assertRaisesRegex(AssertionError, 'Clipboard owner exited before exact readback'):
            self.exercise()
        self.driver.read_clipboard.assert_not_called()
        self.assertEqual(self.evidence()['owner_returncode'], 7)

    def test_mismatch_keeps_exact_equality_gate(self):
        with self.assertRaisesRegex(AssertionError, 'Clipboard owner readback mismatch'):
            self.exercise(b'wrong')
        self.assertEqual(self.clock.now, 3.0)
        self.assertEqual(self.evidence()['reader_stdout_bytes'], 5)

    def test_evidence_write_error_does_not_mask_original(self):
        error = subprocess.CalledProcessError(1, ['private-args'])
        with mock.patch.object(Path, 'write_text', side_effect=OSError('unavailable')):
            with self.assertRaises(subprocess.CalledProcessError) as caught:
                self.exercise(error=error)
        self.assertIs(caught.exception, error)

    def test_x11_keeps_single_exact_readback(self):
        self.driver.backend = 'x11'
        with self.assertRaisesRegex(AssertionError, 'Clipboard owner readback mismatch'):
            self.exercise(b'wrong')
        self.driver.read_clipboard.assert_called_once_with()
        self.assertEqual(self.clock.sleeps, [0.5])


if __name__ == '__main__':
    unittest.main()
