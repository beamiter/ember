//! Diagnostic product-model gate. No renderer or default-mode activation.
//! Run with `--rich --clear` to test archiving on ED 2 and Find column spans.
//! Add `--edge` to place a wide glyph against the right margin.
use ember::{
    pty::{Pty, ReadOutcome},
    terminal::{Selection, SelectionMode, TerminalHostContext, TerminalState},
};
use std::{
    io::Write,
    time::{Duration, Instant},
};
fn main() {
    let rich = std::env::args().any(|s| s == "--rich");
    let clear = std::env::args().any(|s| s == "--clear");
    let edge = std::env::args().any(|s| s == "--edge");
    let prefix = if edge { "A".repeat(30) } else { String::new() };
    ember::pty::set_auto_vim_gui(false);
    let fixtures = [
        ("combining", "e\u{301}", 1, "\u{301}"),
        ("zwj", "👩\u{200d}💻", 2, "💻"),
        ("skin-tone", "👍🏽", 2, "🏽"),
        ("flag", "🇨🇳", 2, "🇳"),
        ("modified-zwj", "👩🏽\u{200d}💻", 2, "💻"),
        ("emoji-presentation", "✈\u{fe0f}", 2, "✈"),
    ];
    let root = std::env::temp_dir().join(format!("ember-rich-pty-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let script = root.join("producer.py");
    std::fs::write(&script,r#"import os,sys,tty,time
assert os.isatty(0) and os.isatty(1)
tty.setraw(0)
text=sys.argv[1]+'X'
mode=int(sys.argv[2])
parts=[text.encode()] if mode==0 else ([c.encode() for c in text] if mode==1 else [bytes([b]) for b in text.encode()])
for p in parts:
 os.write(1,p);time.sleep(.001)
os.write(1,b'\x1b[2J' if sys.argv[3]=='clear' else b'\r\n'*4)
"#).unwrap();
    let mut passed = 0;
    for (name, text, width, component) in fixtures {
        for partition in 0..3 {
            let mut terminal = TerminalState::new_with_host_context(
                32,
                4,
                TerminalHostContext::new(None, "isolated rich model oracle"),
            );
            if rich {
                assert!(terminal.enable_native_grapheme_model());
            }
            let argv = vec![
                "/usr/bin/env".into(),
                format!("HOME={}", root.display()),
                format!("XDG_CONFIG_HOME={}", root.join("config").display()),
                "/usr/bin/python3".into(),
                script.to_string_lossy().into_owned(),
                format!("{prefix}{text}"),
                partition.to_string(),
                if clear { "clear" } else { "scroll" }.into(),
            ];
            let mut pty =
                Pty::new_with_cwd(32, 4, Some(root.to_str().unwrap()), None, None, Some(&argv))
                    .unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut bytes = vec![];
            let mut reads = 0;
            loop {
                assert!(Instant::now() < deadline, "bounded PTY child");
                let mut data = [0; 4096];
                match pty.read(&mut data).unwrap() {
                    ReadOutcome::Data(n) => {
                        bytes.extend_from_slice(&data[..n]);
                        reads += 1;
                    }
                    ReadOutcome::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
                    _ => break,
                }
            }
            let child = pty.get_child_pid();

            let before = std::fs::read_to_string(format!("/proc/{child}/stat")).ok();
            match pty.wait_timeout(10000) {
                Ok(code) => assert_eq!(code, 0),
                Err(error) => {
                    eprintln!("PTY_EXIT_FAILURE pid={child} parent={} before={before:?} after={:?} fresh={:?} error={error}",std::process::id(),std::fs::read_to_string(format!("/proc/{child}/stat")).ok(),companion_host::pty_session::PtySession::capture(child));
                    panic!("product PTY exit not verified");
                }
            }
            let suffix = if clear {
                b"X\x1b[2J".as_slice()
            } else {
                b"X\r\n\r\n\r\n\r\n".as_slice()
            };
            let expected = [prefix.as_bytes(), text.as_bytes(), suffix].concat();
            assert_eq!(bytes, expected, "public PTY bytes");
            // Kernel read coalescing is recorded separately. Explicit caller feed
            // partitions are deterministic after receiving the real PTY stream.
            let parts: Vec<&[u8]> = match partition {
                0 => vec![&bytes],
                1 => std::str::from_utf8(&bytes)
                    .unwrap()
                    .char_indices()
                    .map(|(i, c)| &bytes[i..i + c.len_utf8()])
                    .collect(),
                _ => bytes.chunks(1).collect(),
            };
            for data in parts {
                terminal.process_input(data);
            }
            assert!(!terminal.scrollback.is_empty());
            let marker = terminal
                .scrollback
                .iter()
                .enumerate()
                .find_map(|(row, line)| {
                    line.decompress()
                        .iter()
                        .position(|c| c.character == 'X')
                        .map(|col| row * 32 + col)
                })
                .unwrap();
            let actual = marker - prefix.len();
            let last = marker - 1;
            terminal.selection = Some(Selection {
                anchor: (0, prefix.len()),
                active: (last / 32, last % 32),
                mode: SelectionMode::Normal,
            });
            let copied = terminal.copy_selection().unwrap();
            let exact = copied == text && actual == width;
            let report = terminal.native_grapheme_report();
            println!("{{\"corpus\":\"{name}\",\"partition\":{partition},\"rich\":{rich},\"edge\":{edge},\"clear\":{clear},\"pty_reads\":{reads},\"expected_columns\":{width},\"actual_columns\":{actual},\"expected_hex\":\"{}\",\"copy_hex\":\"{}\",\"exact\":{exact},\"unsupported\":{},\"needs_placement\":{}}}",hex(text.as_bytes()),hex(copied.as_bytes()),report.map_or(0,|r|r.0),report.map_or(0,|r|r.1));
            if rich {
                assert!(exact, "{name} partition={partition}");
                assert_eq!(report, Some((0, 0)));
                if clear {
                    // Match one component in the archived row. A text-only
                    // comparison would miss hits shortened to half a wide glyph.
                    let (hits, error, truncated) = ember::search::SearchEngine::search(
                        &terminal, component, false, true, &mut None,
                    );
                    assert_eq!(error, None, "{name} partition={partition}");
                    assert!(!truncated);
                    assert_eq!(
                        hits,
                        [ember::search::SearchMatch {
                            line_id: 0,
                            col_start: prefix.len(),
                            col_end: prefix.len() + width,
                        }],
                        "{name} partition={partition}"
                    );
                }
            }
            if exact {
                passed += 1;
            }
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
    std::io::stdout().flush().unwrap();
    eprintln!("model oracle: {passed}/18; renderer and hit testing not measured");
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
