use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use ember::terminal::TerminalState;
use std::hint::black_box;

/// Benchmark ANSI escape sequence parsing
fn bench_ansi_parsing(c: &mut Criterion) {
    let mut group = c.benchmark_group("ansi_parsing");

    // Simple text output
    group.bench_function("simple_text", |b| {
        let mut terminal = TerminalState::new(80, 24);
        let data = b"Hello, World!\n".repeat(100);
        b.iter(|| {
            terminal.process_batch(black_box(&data));
        });
    });

    // Color codes (common in shell prompts)
    group.bench_function("color_codes", |b| {
        let mut terminal = TerminalState::new(80, 24);
        let data = b"\x1b[38;5;214muser\x1b[0m@\x1b[38;5;39mhost\x1b[0m $ ";
        b.iter(|| {
            terminal.process_batch(black_box(data));
        });
    });

    // Cursor movement
    group.bench_function("cursor_movement", |b| {
        let mut terminal = TerminalState::new(80, 24);
        let data = b"\x1b[H\x1b[2J\x1b[10;20H";
        b.iter(|| {
            terminal.process_batch(black_box(data));
        });
    });

    // Large output (like cat large_file)
    group.bench_function("large_output", |b| {
        let mut terminal = TerminalState::new(80, 24);
        let data = vec![b'X'; 32768]; // 32KB
        b.iter(|| {
            terminal.process_batch(black_box(&data));
        });
    });

    group.finish();
}

/// Benchmark grid operations
fn bench_grid_operations(c: &mut Criterion) {
    let mut group = c.benchmark_group("grid_operations");

    // Measure an offset update from a known interior history position, not
    // repeated clamping at the top/bottom. Setup and destruction are untimed.
    let scroll_fixture = || {
        let mut terminal = TerminalState::new(80, 24);
        terminal.process_batch(&b"history line\r\n".repeat(128));
        assert!(terminal.scrollback_len() >= 64);
        terminal.scroll_offset = 32;
        terminal
    };
    for (name, delta, expected_offset) in [("scroll_down", -3, 29), ("scroll_up", 3, 35)] {
        let mut probe = scroll_fixture();
        probe.scroll(delta);
        assert_eq!(probe.scroll_offset, expected_offset);

        group.bench_function(name, |b| {
            b.iter_batched_ref(
                scroll_fixture,
                |terminal| {
                    terminal.scroll(black_box(delta));
                    black_box(terminal.scroll_offset)
                },
                BatchSize::PerIteration,
            );
        });
    }

    group.bench_function("get_visible_cells", |b| {
        let mut terminal = TerminalState::new(80, 24);
        terminal.process_batch(&vec![b'X'; 2000]);
        b.iter(|| {
            black_box(terminal.get_visible_cells());
        });
    });

    // Streaming workload on a large grid: one row changes per iter, then read.
    // Exercises the incremental-copy fast path of get_visible_cells.
    group.bench_function("get_visible_cells_streaming", |b| {
        let mut terminal = TerminalState::new(200, 50);
        terminal.process_batch(&vec![b'X'; 8000]);
        b.iter(|| {
            terminal.process_batch(b"streaming line of output\r\n");
            black_box(terminal.get_visible_cells());
        });
    });

    // Cache-miss workload far back in history after a width change. Long
    // logical records create soft-wrapped scrollback rows at the source width;
    // alternating offsets prevents the one-entry visible-cells cache from
    // hiding the reflow cost.
    group.bench_function("get_visible_cells_deep_reflow_cache_miss", |b| {
        let mut terminal = TerminalState::new(80, 24);
        terminal.set_max_scrollback(10_000);
        let mut record = vec![b'X'; 136];
        record.extend_from_slice(b"\r\n");
        terminal.process_batch(&record.repeat(4_000));
        terminal.on_resize(120, 40);

        let deep_offset = terminal.scrollback_len().saturating_sub(100).max(2);
        let mut alternate = false;
        b.iter(|| {
            alternate = !alternate;
            terminal.scroll_offset = deep_offset - usize::from(alternate);
            black_box(terminal.get_visible_cells());
        });
    });

    group.finish();
}

/// Benchmark link detection
fn bench_link_detection(c: &mut Criterion) {
    let mut group = c.benchmark_group("link_detection");

    let text_with_links = [
        "https://github.com/rust-lang/rust",
        "Visit http://example.com for more info",
        "/usr/local/bin/cargo",
        "No links here just plain text",
    ];

    group.bench_function("detect_links", |b| {
        use ember::link::{LinkDetectionConfig, LinkDetector};
        let detector = LinkDetector::new(LinkDetectionConfig::default());

        b.iter(|| {
            for (line_idx, text) in text_with_links.iter().enumerate() {
                black_box(detector.detect_links_in_line(black_box(text), black_box(line_idx)));
            }
        });
    });

    // Process output can contain long punctuation runs. Keep regex detection,
    // URI policy, column mapping, and result allocation inside the timed path.
    for closers in [1_024, 16_384, 65_536] {
        use ember::link::{LinkDetectionConfig, LinkDetector};
        let detector = LinkDetector::new(LinkDetectionConfig::default());
        let line = format!("https://example.com/Foo_(bar){}", ")".repeat(closers));
        group.bench_with_input(
            criterion::BenchmarkId::new("trailing_parentheses", closers),
            &line,
            |b, line| b.iter(|| black_box(detector.detect_links_in_line(black_box(line), 0))),
        );
    }

    // Build the real grid and wrap flags once. Time the viewport refresh,
    // including hit testing's scalar-to-cell mapping on soft-wrapped output.
    let detector = ember::link::LinkDetector::new(Default::default());
    for (name, text, rows, expected) in [
        ("padded_log", "running worker 42\r\n".repeat(47), 48, 0),
        ("wrapped_ip", "192.0.2.1 ".repeat(4096), 256, 4096),
        ("wrapped_refused", "ftp://192.0.2.1 ".repeat(4096), 410, 0),
    ] {
        let mut terminal = TerminalState::new(160, rows);
        terminal.process_batch(text.as_bytes());
        let cells = terminal.get_visible_cells();
        let wraps = terminal.get_visible_row_wrapped();
        let detect = || {
            detector.detect_links_in_visible_cells_with_wrapping(
                black_box(cells.as_slice()),
                black_box(&wraps),
            )
        };
        assert_eq!(detect().len(), expected);
        group.bench_function(name, |b| b.iter(&detect));
    }

    group.finish();
}

/// Measure dense Unicode matches through the production search engine.
fn bench_dense_search(c: &mut Criterion) {
    use ember::search::SearchEngine;
    let mut group = c.benchmark_group("dense_search");
    for cols in [128, 512, ember::terminal::MAX_TERMINAL_COLS] {
        let mut terminal = TerminalState::new(cols, 1);
        terminal.process_batch("µ".repeat(cols).as_bytes());
        for (name, regex, sensitive) in [
            ("literal", false, true),
            ("folded_literal", false, false),
            ("regex", true, true),
        ] {
            let mut cache = None;
            // Populate regex caches and validate the fixture outside timing.
            let (matches, error, _) =
                SearchEngine::search(&terminal, "µ", regex, sensitive, &mut cache);
            assert!(error.is_none());
            assert_eq!(matches.len(), cols);
            group.bench_function(criterion::BenchmarkId::new(name, cols), |b| {
                b.iter(|| {
                    black_box(SearchEngine::search(
                        black_box(&terminal),
                        "µ",
                        regex,
                        sensitive,
                        &mut cache,
                    ))
                });
            });
        }
    }
    group.finish();
}

/// Measure a complete Find refresh with the native grapheme model enabled.
/// The missing query forces a full scan without allocating a result list.
fn bench_find_refresh(c: &mut Criterion) {
    use ember::search::SearchState;

    let mut group = c.benchmark_group("find_refresh");
    for (name, height, count, row) in [
        ("live", 512, 511, "x".repeat(120)),
        ("history", 32, 4_000, "x".repeat(120)),
        (
            "combined",
            32,
            4_000,
            format!("{}e\u{301}界", "x".repeat(110)),
        ),
    ] {
        let mut terminal = TerminalState::new(128, height);
        assert!(terminal.enable_native_grapheme_model());
        terminal.set_max_scrollback(4_000);
        terminal.process_batch(format!("{row}\r\n").repeat(count).as_bytes());
        assert_eq!(
            terminal.scrollback_len(),
            (count + 1).saturating_sub(height)
        );
        let mut find = SearchState::new();
        find.case_sensitive = true;
        find.set_query("needle");
        if name != "live" {
            group.bench_function(format!("{name}_cold"), |b| {
                b.iter_batched_ref(
                    || find.clone(),
                    |fresh| {
                        black_box(fresh.refresh_for_terminal(black_box(&terminal), 0, "bench", 0))
                    },
                    BatchSize::SmallInput,
                );
            });
        }
        find.refresh_for_terminal(&terminal, 0, "bench", 0);
        assert!(find.matches.is_empty() && find.error_message.is_none() && !find.results_truncated);
        group.bench_function(name, |b| {
            b.iter(|| black_box(find.refresh_for_terminal(black_box(&terminal), 0, "bench", 0)));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_ansi_parsing,
    bench_grid_operations,
    bench_link_detection,
    bench_dense_search,
    bench_find_refresh
);

criterion_main!(benches);
