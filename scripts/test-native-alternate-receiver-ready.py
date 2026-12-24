#!/usr/bin/env python3
"""Private PTY controls for setup ordering, pinning and termios restoration."""
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import select
import shutil
import subprocess
import sys
import tempfile
import termios
import time
import tty
import unittest

HELPER = Path(__file__).with_name('native-alternate-receiver-ready.py')
spec = importlib.util.spec_from_file_location('receiver_test', HELPER)
receiver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receiver)
spec = importlib.util.spec_from_file_location('desktop_smoke', Path(__file__).with_name('native-desktop-smoke.py'))
desktop_smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(desktop_smoke)
PROBE = r'''
import json,os,sys,termios,tty
fd=os.open('/dev/tty',os.O_RDWR)
saved=termios.tcgetattr(fd)
try:
 tty.setraw(fd)
 assert termios.tcgetattr(fd)==saved
 os.write(fd,b'\x1b[6n')
 assert os.read(fd,6)==b'\x1b[3;4R'
 target=sys.argv[sys.argv.index('--output')+1]
 executable=os.stat('/proc/self/exe')
 open(target,'x').write(json.dumps({'pid':os.getpid(),'group':os.getpgrp(),
  'foreground':os.tcgetpgrp(fd),'tty':os.ttyname(0),
  'executable':[executable.st_dev,executable.st_ino]}))
finally:
 termios.tcsetattr(fd,termios.TCSANOW,saved)
 os.close(fd)
'''


class ReceiverReady(unittest.TestCase):
    def test_pinned_pager_resize_repaints_before_exit(self):
        scripts = HELPER.resolve().parent
        archive = scripts.parent / 'packaging/jterm-core-src.tar.gz'
        with tempfile.TemporaryDirectory() as tmp:
            folder = 'tests/terminal-family/alternate'
            subprocess.run(['tar', '-xzf', archive, '-C', tmp, folder], check=True)
            root = Path(tmp) / folder
            source = root / 'in_window.py'
            original = source.read_bytes()
            prepare = ['sh', scripts / 'prepare-native-alternate-probe.sh', root]
            source.write_bytes(original + b'\n')
            self.assertNotEqual(subprocess.run(prepare, capture_output=True).returncode, 0)
            self.assertFalse((root / 'in_window_ember.py').exists())
            source.write_bytes(original)
            subprocess.run(prepare, check=True)
            self.assertEqual(source.read_bytes(), original)
            spec = importlib.util.spec_from_file_location('alternate_probe', root / 'in_window_ember.py')
            probe = importlib.util.module_from_spec(spec)
            sys.path.insert(0, str(root))
            try:
                spec.loader.exec_module(probe)
            finally:
                sys.path.pop(0)
            env = dict(HOME=tmp, XDG_RUNTIME_DIR=tmp, PATH=os.environ['PATH'],
                       TERM='xterm-256color', LC_ALL='C.UTF-8', LESSHISTFILE='-')
            for name, expected in [('less', ['h', 'l']), ('less-X', [])]:
                with self.subTest(name=name):
                    master, slave = os.openpty()
                    try:
                        tty.setraw(slave)
                        probe.set_size(slave, 32, 104)
                        result = probe.single(slave, name, shutil.which('less'), root, env)
                        self.assertTrue(result['child_pty_resized'])
                        self.assertEqual(result['switches'], expected)
                        transcript = bytearray()
                        while select.select([master], [], [], 0)[0]:
                            transcript.extend(os.read(master, 4096))
                        self.assertGreaterEqual(transcript.count(probe.MARKER.encode()), 2)
                    finally:
                        os.close(master)
                        os.close(slave)

    def test_native_transcript_accounts_for_both_alternate_peer_commands(self):
        plain = desktop_smoke.expected_sentinels(None)
        probed = desktop_smoke.expected_sentinels(Path('in_window.py'))
        self.assertEqual(len(plain), 9)
        self.assertEqual(len(probed), 11)
        self.assertEqual(probed[1:3], ['alternate-before-peer', 'alternate-returned-peer'])
        self.assertEqual([name for name in probed if name not in probed[1:3]], plain)

    def test_exact_marker_needs_one_contiguous_line(self):
        rows = [dict(text=text,left=str(i*40),page_num='1',block_num='1',par_num='1',line_num='1')
                for i,text in enumerate(('EMBER','RECEIVER','READY'))]
        self.assertTrue(receiver.marker_observed(rows))
        separated=[dict(row,line_num=str(i)) for i,row in enumerate(rows)]
        self.assertFalse(receiver.marker_observed(separated))
        self.assertFalse(receiver.marker_observed([dict(row,text=row['text'].lower()) for row in rows]))
        with self.assertRaisesRegex(RuntimeError,'Ambiguous'):
            receiver.marker_observed(rows+[dict(row,line_num='2') for row in rows])

    def test_private_receiver_keeps_identity_pin_one_cpr_and_original_termios(self):
        for case in ('success','bad-before','bad-after','mode-changed'):
            with self.subTest(case=case),tempfile.TemporaryDirectory() as temporary:
                root=Path(temporary);probe=root/'probe.py';probe.write_text(PROBE)
                digest=hashlib.sha256(probe.read_bytes()).hexdigest()
                state=root/'state';report=root/'report.json'
                master,slave=os.openpty();saved=termios.tcgetattr(slave)
                process=subprocess.Popen([sys.executable,str(HELPER),'--probe',str(probe),
                    '--sha256',('0'*64 if case=='bad-before' else digest),'--state',str(state),'--output',str(report)],
                    stdin=slave,stdout=slave,stderr=slave,start_new_session=True,
                    preexec_fn=lambda:fcntl.ioctl(0,termios.TIOCSCTTY,0))
                observed=bytearray()
                def read_until(suffix):
                    end=time.monotonic()+5
                    while not observed.endswith(suffix):
                        budget=end-time.monotonic();self.assertGreater(budget,0)
                        self.assertTrue(select.select([master],[],[],budget)[0])
                        observed.extend(os.read(master,65536))
                def wait_path(path):
                    end=time.monotonic()+5
                    while not path.exists():
                        self.assertLess(time.monotonic(),end);time.sleep(.01)
                try:
                    if case!='bad-before':
                        read_until(receiver.MARKER);wait_path(state/'ready.json')
                        ready=json.loads((state/'ready.json').read_text())
                        self.assertEqual(ready['owner']['pid'],process.pid)
                        self.assertEqual(ready['owner']['group'],ready['owner']['foreground'])
                        self.assertFalse(report.exists())
                        self.assertNotIn(b'\x1b[6n',observed)
                        self.assertFalse(select.select([master],[],[],.1)[0])
                        if case=='bad-after':probe.write_text(PROBE+'\n# changed pin\n')
                        if case=='mode-changed':termios.tcsetattr(slave,termios.TCSANOW,saved)
                        (state/'release').touch()
                    if case=='success':
                        read_until(b'\x1b[6n');self.assertEqual(observed.count(b'\x1b[6n'),1)
                        os.write(master,b'\x1b[3;4R')
                    code=process.wait(timeout=5)
                    self.assertEqual(code==0,case=='success')
                    self.assertEqual(termios.tcgetattr(slave),saved)
                    if case=='success':
                        self.assertEqual(json.loads(report.read_text()),ready['owner'])
                        self.assertTrue(all(json.loads((state/'restored.json').read_text()).values()))
                    else:self.assertFalse(report.exists(),'changed pin/receiver executed the probe')
                    if case=='bad-before':self.assertFalse(state.exists())
                finally:
                    if process.poll() is None:process.kill()
                    process.wait(timeout=5);os.close(slave);os.close(master)


if __name__=='__main__':unittest.main()
