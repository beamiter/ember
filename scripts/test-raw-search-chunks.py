#!/usr/bin/env python3
"""Compile actual terminal modules with cached Rust deps, without GUI/native linking."""
import argparse, subprocess, tempfile
from pathlib import Path
from search_harness import compile_probe
p=argparse.ArgumentParser();p.add_argument('--deps',type=Path,required=True);p.add_argument('--regression',action='store_true');p.add_argument('--allocation-probe',action='store_true');a=p.parse_args()
r=Path(__file__).resolve().parents[1];deps=a.deps.resolve()
mods=['immersive_command','agent_cli','terminal','link','delimited_reference','block_mode','kitty_graphics','output_batch','review_text','fold_preview','debug']
source='#![allow(dead_code)]\npub use jterm_core::char_width;\n'
for m in mods:
 path=r/'src'/('terminal/mod.rs' if m=='terminal' else m+'.rs');source+=f'#[path="{path}"] mod {m};\n'
if a.allocation_probe: source += (r/'scripts/raw-worker-allocation-probe.rs').read_text()
with tempfile.TemporaryDirectory(prefix='ember-raw-chunks-') as temp:
 t=Path(temp)
 compile_probe(source, t, deps)
 subprocess.run([str(t/'tests'),'raw_worker_allocation_probe' if a.allocation_probe else 'search_chunk','--test-threads=1','--nocapture'],check=True)
 if a.regression:
  subprocess.run([str(t/'tests'),'terminal::','--test-threads=1'],check=True)
  subprocess.run([str(t/'tests'),'block_mode::','--test-threads=1'],check=True)
