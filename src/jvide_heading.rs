//! Presentation only. A matching OSC label does not identify an editor,
//! session or file path. Pass the privacy-filtered title, never a hidden name.
use jterm_core::char_width::cached_char_width;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Emphasis {
    Unsaved,
    Shell,
    Error,
    Warning,
}

#[derive(Clone, Copy)]
pub(crate) struct Heading<'a> {
    title: &'a str,
    mark: &'static str,
    file: Option<&'a str>,
}

impl<'a> Heading<'a> {
    pub(crate) fn new(title: &'a str, automatic: bool) -> Option<Self> {
        if !automatic {
            return None;
        }
        if let Some(dirty) = crate::jvide_title::shell(title) {
            return Some(Self {
                title,
                mark: if dirty { "[SH*]" } else { "[SH]" },
                file: None,
            });
        }
        let (mark, file) = crate::jvide_title::parts(title)?;
        crate::jvide_title::public_file(file).then_some(Self {
            title,
            mark,
            file: Some(file),
        })
    }

    pub(crate) fn emphasis(self) -> Option<Emphasis> {
        match self.mark {
            "[+] " | "[*] " | "[SH*]" => Some(Emphasis::Unsaved),
            "[SH]" => Some(Emphasis::Shell),
            "[E] " | "[E+] " | "[E*] " => Some(Emphasis::Error),
            "[W] " | "[W+] " | "[W*] " => Some(Emphasis::Warning),
            _ => None,
        }
    }

    pub(crate) fn tooltip(self) -> String {
        let status = match self.mark {
            "[+] " => "Unsaved changes in this file",
            "[*] " => "Unsaved changes in another file",
            "[RO] " => "Read-only file",
            "[E] " => "Terminal error in this file",
            "[W] " => "Terminal warning in this file",
            "[E+] " => "Terminal error in this file · Unsaved changes here",
            "[W+] " => "Terminal warning in this file · Unsaved changes here",
            "[E*] " => "Terminal error in this file · Unsaved changes in another file",
            "[W*] " => "Terminal warning in this file · Unsaved changes in another file",
            "[SH]" => "Embedded shell",
            "[SH*]" => "Embedded shell · Unsaved changes in a file",
            _ => return self.title.to_owned(),
        };
        format!("{}\n{status}", self.title)
    }

    pub(crate) fn compact(self, fits: impl Fn(&str) -> bool) -> String {
        let Self { title, mark, file } = self;
        if fits(title) {
            return title.to_owned();
        }
        let Some(file) = file else {
            // Preserve the unsaved indicator down to a single glyph.
            let labels: &[&str] = if mark == "[SH*]" {
                &[mark, "SH*", "S*", "*"]
            } else {
                &[mark, "SH", "S"]
            };
            return labels
                .iter()
                .copied()
                .find(|s| fits(s))
                .unwrap_or("")
                .to_owned();
        };
        let tight = mark.trim_end();
        let symbol = tight.trim_matches(['[', ']']);
        let markers = [mark, tight, symbol];
        let markers = if mark.is_empty() {
            &markers[..1]
        } else {
            &markers[..]
        };
        for &marker in markers {
            let short = format!("{marker}{file}");
            if fits(&short) {
                return short;
            }
        }

        // A bare extension cannot distinguish two tabs. Reserve the first
        // grapheme before trying to keep the extension or the brackets.
        let name =
            file.trim_start_matches(|c: char| c.is_whitespace() || cached_char_width(c) == 0);
        let ends: Vec<_> = unicode_segmentation::UnicodeSegmentation::grapheme_indices(name, true)
            .map(|(start, g)| start + g.len())
            .collect();
        if let Some(&first) = ends.first() {
            let extension = name
                .rfind('.')
                .filter(|&dot| dot >= first && dot + 1 < name.len());
            // Keep report-001.ts distinct from report-002.ts. Prefer the
            // entire number or none of it, never a misleading last digit.
            let stem = &name[..extension.unwrap_or(name.len())];
            let digits = stem.trim_end_matches(char::is_numeric).len();
            let numbered =
                (digits > first && digits < stem.len() && ends.contains(&digits)).then_some(digits);
            for start in numbered.into_iter().chain(extension).chain([name.len()]) {
                let suffix = &name[start..];
                let Some(marker) = markers
                    .iter()
                    .copied()
                    .find(|m| fits(&format!("{m}{}…{suffix}", &name[..first])))
                else {
                    continue;
                };
                let candidate = |end: usize| format!("{marker}{}…{suffix}", &name[..end]);
                // Measure the actual proportional font, including CJK fallback.
                let count = ends.partition_point(|&end| end < start && fits(&candidate(end)));
                if count > 0 {
                    return candidate(ends[count - 1]);
                }
            }
            let initial = format!("{symbol}{}", &name[..first]);
            if fits(&initial) {
                return initial;
            }
        }
        // Severity remains visible in the color when only one glyph fits.
        let single = match symbol {
            "E+" | "W+" => "+",
            "E*" | "W*" => "*",
            "RO" => "R",
            _ => "",
        };
        if symbol.is_empty() {
            return if fits("…") {
                "…".to_owned()
            } else {
                String::new()
            };
        }
        [tight, symbol, single]
            .into_iter()
            .find(|s| fits(s))
            .unwrap_or("")
            .to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fit(title: &str, cells: usize) -> Option<String> {
        Some(
            Heading::new(title, true)?
                .compact(|s| s.chars().map(cached_char_width).sum::<usize>() <= cells),
        )
    }

    #[test]
    fn embedded_shell_never_invents_a_filename_or_hides_the_star() {
        for (title, status, labels) in [
            (
                "JVide [SH]",
                "Embedded shell",
                ["", "S", "SH", "SH", "[SH]", "[SH]"],
            ),
            (
                "JVide [SH*]",
                "Embedded shell · Unsaved changes in a file",
                ["", "*", "S*", "SH*", "SH*", "[SH*]"],
            ),
        ] {
            let heading = Heading::new(title, true).unwrap();
            assert_eq!(heading.tooltip(), format!("{title}\n{status}"));
            assert_eq!(fit(title, title.len()).unwrap(), title);
            for (cells, visible) in labels.into_iter().enumerate() {
                assert_eq!(fit(title, cells).unwrap(), visible);
            }
            assert!(Heading::new(title, false).is_none());
        }
        for fake in [
            "JVide [sh]",
            "JVide [SH] · foo",
            "JVide [SH*] /tmp",
            "JVide [SH**]",
        ] {
            assert!(Heading::new(fake, true).is_none());
        }
        let file = "JVide · [SH*]";
        assert_eq!(Heading::new(file, true).unwrap().tooltip(), file);
    }

    #[test]
    fn jvide_heading_keeps_edits_and_file_extensions() {
        assert_eq!(fit("Private", 12), None);
        assert_eq!(fit("JVide", 12), None);
        assert_eq!(fit("JVide · dir/name", 20), None);
        assert_eq!(fit(&format!("JVide · {}", "x".repeat(49)), 20), None);
        let title = "JVide [+] · 订单明细.py";
        assert_eq!(fit(title, 23).unwrap(), title);
        assert_eq!(fit(title, 15).unwrap(), "[+] 订单明细.py");
        assert_eq!(fit(title, 10).unwrap(), "[+] 订….py");
        assert_eq!(fit(title, 3).unwrap(), "+订");
        assert_eq!(fit(title, 1).unwrap(), "+");
        assert_eq!(fit(title, 0).unwrap(), "");
        let other = "JVide [*] · 订单明细.py";
        assert_eq!(fit(other, 10).unwrap(), "[*] 订….py");
        assert_eq!(fit(other, 3).unwrap(), "*订");
        assert_eq!(fit(other, 1).unwrap(), "*");
        let readonly = "JVide [RO] · 订单明细.py";
        assert_eq!(fit(readonly, 24).unwrap(), readonly);
        assert_eq!(fit(readonly, 16).unwrap(), "[RO] 订单明细.py");
        assert_eq!(fit(readonly, 11).unwrap(), "[RO] 订….py");
        assert_eq!(fit(readonly, 4).unwrap(), "RO订");
        assert_eq!(fit(readonly, 2).unwrap(), "RO");
        assert_eq!(fit(readonly, 1).unwrap(), "R");
        assert_eq!(fit(readonly, 0).unwrap(), "");
        assert_eq!(fit("JVide · Cafe\u{301}.rs", 4).unwrap(), "Caf…");
        assert_eq!(fit("JVide · Cafe\u{301}.rs", 5).unwrap(), "C….rs");
    }

    #[test]
    fn compact_numbered_files_keep_their_distinguishing_digits() {
        for id in ["001", "002"] {
            let file = format!("report-{id}.ts");
            let title = format!("JVide [E+] · {file}");
            assert_eq!(fit(&title, 10).unwrap(), format!("E+r…{id}.ts"));
            assert_eq!(fit(&title, 13).unwrap(), format!("[E+] r…{id}.ts"));
            assert_eq!(fit(&title, 9).unwrap(), "[E+]r….ts");
            assert_eq!(fit(&title, title.len()).unwrap(), title);
            assert_eq!(fit(&title, 15).unwrap(), format!("E+{file}"));
        }
        assert_eq!(fit("JVide · 订单明细１２.tsx", 11).unwrap(), "订…１２.tsx");
        assert_eq!(
            fit("JVide [*] · e\u{301}tape-23", 5).unwrap(),
            "*e\u{301}…23"
        );
    }

    #[test]
    fn files_of_the_same_type_stay_distinct_when_the_tab_shrinks() {
        for (name, initial) in [
            ("checkout.py", "c"),
            ("refund.py", "r"),
            ("e\u{301}criture.py", "e\u{301}"),
        ] {
            let title = format!("JVide [E+] · {name}");
            assert_eq!(fit(&title, 7).unwrap(), format!("E+{initial}….py"));
            assert_eq!(fit(&title, 4).unwrap(), format!("E+{initial}…"));
            assert_eq!(fit(&title, 3).unwrap(), format!("E+{initial}"));
        }
        assert_eq!(fit("JVide · 订单详情", 5).unwrap(), "订单…");
        assert_eq!(fit("JVide · archive.tar.gz", 8).unwrap(), "arch….gz");
        assert_eq!(fit("JVide · e\u{301}criture.rs", 1).unwrap(), "e\u{301}");
        assert_eq!(fit("JVide · 订单.py", 1).unwrap(), "…");
    }

    #[test]
    fn jvide_heading_uses_proportional_metrics() {
        let width = |s: &str| {
            s.chars()
                .map(|ch| if ch == 'W' { 3 } else { 1 })
                .sum::<usize>()
        };
        let fits = |s: &str| width(s) <= 10;
        assert_eq!(
            Heading::new("JVide [+] · WWW.rs", true)
                .unwrap()
                .compact(fits),
            "[+]W….rs"
        );
        assert_eq!(
            Heading::new("JVide [+] · iii.rs", true)
                .unwrap()
                .compact(fits),
            "[+] iii.rs"
        );
    }

    #[test]
    fn jvide_tooltips_explain_only_public_automatic_labels() {
        for (marker, explanation) in [
            ("[+]", "Unsaved changes in this file"),
            ("[*]", "Unsaved changes in another file"),
            ("[RO]", "Read-only file"),
            ("[E]", "Terminal error in this file"),
            ("[W]", "Terminal warning in this file"),
        ] {
            let title = format!("JVide {marker} · 审核 · 项目.tsx");
            assert_eq!(
                Heading::new(&title, true).unwrap().tooltip(),
                format!("{title}\n{explanation}")
            );
            assert!(Heading::new(&title, false).is_none());
            for file in [
                ".env",
                "secret.pem",
                "dir/a.rs",
                "a\u{202e}b",
                "credentials",
            ] {
                assert!(Heading::new(&format!("JVide {marker} · {file}"), true).is_none());
            }
        }
        let ordinary = "JVide · [+] · name.rs";
        assert_eq!(Heading::new(ordinary, true).unwrap().tooltip(), ordinary);
    }

    #[test]
    fn emphasis_uses_only_the_automatic_marker_not_filename_text() {
        for (title, expected) in [
            ("JVide [+] · [W] file.rs", Some(Emphasis::Unsaved)),
            ("JVide [*] · file.rs", Some(Emphasis::Unsaved)),
            ("JVide [SH*]", Some(Emphasis::Unsaved)),
            ("JVide [SH]", Some(Emphasis::Shell)),
            ("JVide · [SH*]", None),
            ("JVide · [+] · file.rs", None),
            ("JVide · [E] · name.rs", None),
            ("JVide [RO] · W", None),
        ] {
            assert_eq!(Heading::new(title, true).unwrap().emphasis(), expected);
            assert!(Heading::new(title, false).is_none());
        }
    }

    #[test]
    fn only_an_explicit_diagnostic_marker_sets_severity() {
        for (mark, severity) in [("E", Emphasis::Error), ("W", Emphasis::Warning)] {
            let title = format!("JVide [{mark}] · 预览.rs");
            assert_eq!(
                Heading::new(&title, true).unwrap().emphasis(),
                Some(severity)
            );
            assert_eq!(fit(&title, 3).unwrap(), format!("{mark}预"));
            assert_eq!(fit(&title, 1).unwrap(), mark);
            assert_eq!(fit(&title, 0).unwrap(), "");
        }
    }

    #[test]
    fn combined_markers_keep_severity_and_an_unsaved_cue() {
        for (letter, severity, description) in [
            ("E", Emphasis::Error, "error"),
            ("W", Emphasis::Warning, "warning"),
        ] {
            for (edit, where_) in [("+", "here"), ("*", "in another file")] {
                let mark = format!("{letter}{edit}");
                let title = format!("JVide [{mark}] · 订单明细.tsx");
                let heading = Heading::new(&title, true).unwrap();
                assert_eq!(heading.emphasis(), Some(severity));
                assert_eq!(
                    heading.tooltip(),
                    format!(
                        "{title}\nTerminal {description} in this file · Unsaved changes {where_}"
                    )
                );
                assert_eq!(fit(&title, 9).unwrap(), format!("{mark}订….tsx"));
                assert_eq!(fit(&title, 4).unwrap(), format!("{mark}订"));
                assert_eq!(fit(&title, 2).unwrap(), mark);
                assert_eq!(fit(&title, 1).unwrap(), edit);
                assert_eq!(fit(&title, 0).unwrap(), "");
                assert!(Heading::new(&title, false).is_none());
                assert!(Heading::new(&format!("JVide [{mark}] · .env"), true).is_none());
                let filename = format!("JVide · [{mark}] · 订单明细.tsx");
                assert_eq!(Heading::new(&filename, true).unwrap().emphasis(), None);
            }
        }
    }

    #[test]
    fn jvide_heading_keeps_the_initial_before_the_extension() {
        for (mark, symbol) in [
            ("[+]", "+"),
            ("[*]", "*"),
            ("[RO]", "RO"),
            ("[E]", "E"),
            ("[W]", "W"),
            ("[E+]", "E+"),
            ("[E*]", "E*"),
            ("[W+]", "W+"),
            ("[W*]", "W*"),
        ] {
            let title = format!("JVide {mark} · 订单明细.tsx");
            let width = mark.len() + 7;
            assert_eq!(fit(&title, width + 1).unwrap(), format!("{mark} 订….tsx"));
            assert_eq!(fit(&title, width).unwrap(), format!("{mark}订….tsx"));
            assert_eq!(fit(&title, width - 2).unwrap(), format!("{symbol}订….tsx"));
            for cells in 0..=28 {
                let visible = fit(&title, cells).unwrap();
                assert!(visible.chars().map(cached_char_width).sum::<usize>() <= cells);
            }
        }
    }
}
