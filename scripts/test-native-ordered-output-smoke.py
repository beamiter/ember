#!/usr/bin/env python3
"""Real private PTY protocol checks; native compositor acceptance stays separate."""
import base64
import fcntl
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import termios
import time
import unittest


class ReceiverSetup(unittest.TestCase):
    def test_setup_barrier_precedes_only_two_exact_cursor_queries_and_exit_tail(self):
        for lane in ('hidden', 'active'):
            with self.subTest(lane=lane), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary) / lane
                master, slave = os.openpty()
                tty_name = os.ttyname(slave)
                process = subprocess.Popen(
                    [sys.executable, str(Path(__file__).with_name('native-ordered-output-smoke.py')),
                     '--produce', str(root), '--lane', lane],
                    stdin=slave, stdout=slave, stderr=slave, start_new_session=True,
                    preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
                os.close(slave)
                observed = bytearray()

                def read_until(suffix):
                    data = bytearray()
                    deadline = time.monotonic() + 10
                    while not data.endswith(suffix):
                        budget = deadline - time.monotonic()
                        self.assertGreater(budget, 0)
                        self.assertTrue(select.select([master], [], [], budget)[0])
                        chunk = os.read(master, 65536)
                        self.assertTrue(chunk)
                        data.extend(chunk)
                    observed.extend(data)
                    return bytes(data)

                def receipt(name):
                    path = root / (name + '.json')
                    deadline = time.monotonic() + 5
                    while not path.exists():
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(.01)
                    return json.loads(path.read_text())

                try:
                    setup = b'\x1b]52;c;' + base64.b64encode(f'ember-{lane}-receiver-ready'.encode()) + b'\x07'
                    self.assertEqual(read_until(b'\x07'), setup)
                    receiver = receipt('receiver')
                    self.assertEqual((receiver['pid'], receiver['tty']), (process.pid, tty_name))
                    self.assertEqual(receiver['clipboard'], f'ember-{lane}-receiver-ready')
                    self.assertNotIn(b'\x1b[6n', observed)
                    self.assertFalse(select.select([master], [], [], .1)[0], 'producer queried before readiness release')
                    (root / 'query').touch()
                    self.assertEqual(read_until(b'\x1b[6n'), b'\x1b[3;4H\x1b[6n')
                    os.write(master, b'\x1b[3;4R')
                    self.assertEqual(receipt('ready')['reply'], b'\x1b[3;4R'.hex())
                    (root / 'emit').touch()
                    payload = b'ember output before final cursor query ' + b'.' * 50 + b'\r\n'
                    self.assertEqual(read_until(b'\x1b[6n'), payload * 15000 + b'\x1b[7;19H\x1b[6n')
                    os.write(master, b'\x1b[7;19R')
                    self.assertEqual(receipt('parsed'), {'reply': b'\x1b[7;19R'.hex(), 'bytes': len(payload) * 15000})
                    (root / 'exit').touch()
                    tail = b'FINAL_TAIL\x1b]52;c;' + base64.b64encode(f'ember-{lane}-tail-after-query'.encode()) + b'\x07'
                    self.assertEqual(read_until(b'\x07'), tail)
                    self.assertEqual(process.wait(timeout=5), 37)
                    self.assertEqual(observed.count(b'\x1b[6n'), 2, 'cursor query replay')
                    self.assertEqual(observed.count(b'FINAL_TAIL'), 1, 'tail replay')
                finally:
                    if process.poll() is None:
                        process.kill()
                    process.wait(timeout=5)
                    os.close(master)


if __name__ == '__main__':
    unittest.main()
