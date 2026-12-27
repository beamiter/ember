# ember Performance Benchmarks

This directory contains performance benchmarks for critical code paths in ember.

## Running Benchmarks

```bash
# Run all benchmarks
cargo bench

# Run specific benchmark
cargo bench ansi_parsing

# Generate HTML report (in target/criterion/)
cargo bench -- --save-baseline main
```

## Benchmark Categories

### 1. ANSI Parsing (`ansi_parsing`)
- **simple_text**: Plain text output parsing
- **color_codes**: Color escape sequences (shell prompts)
- **cursor_movement**: Cursor positioning codes
- **large_output**: High-volume data processing (32KB)

### 2. Grid Operations (`grid_operations`)
- **scroll_down**: Update the offset toward newer history (32 to 29)
- **scroll_up**: Update the offset toward older history (32 to 35)
- **get_visible_cells**: Cell extraction for rendering

Scroll benchmarks start from a fresh populated history on each iteration. Fixture
setup and destruction are outside the measured routine. They measure only an
offset update, not cell projection or rendering; timer overhead can be significant.

### 3. Link Detection (`link_detection`)
- **detect_links**: Production `LinkDetector::detect_links_in_line` on four input
  strings, including allocation and disposal of returned links. Detector creation
  is outside the measured loop.

- **trailing_parentheses/{1024,16384,65536}**: Full production link detection
  on a URL followed by excess closing parentheses. Inputs and detector are built
  before timing; matching, URI validation, column mapping and result allocation
  remain inside the measured loop. This guards the long-output refresh path.

The former `key_to_string` placeholder was removed because it did not call the
conversion function. Previous placeholder link-detection results are also invalid;
do not compare them with this production-path benchmark.

## Comparing Performance

```bash
# Run baseline
cargo bench -- --save-baseline before

# Make changes...

# Compare
cargo bench -- --baseline before
```

## Interpreting Results

Criterion reports timing estimates and changes against a saved baseline. Throughput
is only available for groups that explicitly configure it; these groups do not.

Use the same source revision, profile, compiler, workload and machine for repeated
runs. Record raw results and variability before choosing a regression threshold.
Shared cloud hosts can add scheduling and frequency noise. There is no universal
percentage threshold established by this suite.

ANSI benchmarks reuse terminal state across iterations and measure steady-state
streaming. The unchanged `get_visible_cells` case can exercise the warm cache;
`get_visible_cells_streaming` updates a row before reading, and
`get_visible_cells_deep_reflow_cache_miss` alternates deep-history offsets after a
resize. These CPU microbenchmarks do not measure input-to-photon latency, GPU
rendering, idle CPU, power usage or overall terminal performance.

## Adding New Benchmarks

1. Add to `terminal_benchmark.rs`:
   ```rust
   fn bench_my_feature(c: &mut Criterion) {
       c.bench_function("my_test", |b| {
           b.iter(|| {
               black_box(my_function());
           });
       });
   }
   ```

2. Register in `criterion_group!`:
   ```rust
   criterion_group!(benches, ..., bench_my_feature);
   ```

## CI Integration

The current CI workflow has no dedicated benchmark regression gate. Run and save
repeated measurements explicitly before proposing a baseline or threshold. Debug
profile smoke runs validate the harness only; do not compare them with release
performance measurements.

## Dense search mapping

`dense_search/{literal,folded_literal,regex}/{128,512,1024}` runs the real
search engine on one dense Unicode terminal row, up to the supported 1,024-column limit. Grid setup and regex compilation
are outside timing. Line extraction, matching, UTF-8-to-cell mapping, and result
allocation are included. This detects repeated-prefix scans without presenting
microbenchmark timings as complete UI frame-rate measurements.

## Find refresh

Run `cargo bench --bench terminal_benchmark -- find_refresh` to measure repeated
case-sensitive searches for an absent literal with native graphemes enabled.
`live` fills a 128×512 grid. `history` and `combined` feed 4,000 lines into a
32-row grid with plain ASCII or with combining marks and wide characters.
These three cases reuse the same Find state after one warm-up scan.
`history_cold` and `combined_cold` instead measure the first scan with a fresh
Find state on each iteration. All five cases exclude terminal and query setup.

## Standalone block search probes

Build the test libraries once, then run these from the repository root.

```bash
cargo test --locked -p ember --lib --no-run
python3 -B scripts/test-raw-search-chunks.py --deps target/debug
python3 -B scripts/test-block-history-window.py --deps target/debug
```

For a custom Cargo target directory, pass the matching profile directory.
The scripts also accept a flat directory of compiled dependencies. With
per-unit Cargo outputs, the harness reads the latest Ember library test
fingerprint to select compatible dependencies.

The controller harness compiles the probe at Rust optimization level 1 with
debug assertions and overflow checks enabled. It uses the production time
limits. Run it on an idle machine to reduce scheduling noise. Add
`--allocation-probe` to either script to check bounded memory use.
