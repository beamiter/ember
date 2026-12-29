//! Presentation only. A matching OSC label does not identify an editor,
//! session or file path. Pass the privacy-filtered title, never a hidden name.
use jterm_core::char_width::cached_char_width;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    Error,
    Warning,
}

#[derive(Clone, Copy)]
pub(crate) struct Heading<'a> {
    title: &'a str,
    mark: &'static str,
    file: &'a str,
}

impl<'a> Heading<'a> {
    pub(crate) fn new(title: &'a str, automatic: bool) -> Option<Self> {
        if !automatic {
            return None;
        }
        let (mark, file) = crate::jvide_title::parts(title)?;
        crate::jvide_title::public_file(file).then_some(Self { title, mark, file })
    }

    pub(crate) fn diagnostic(self) -> Option<Diagnostic> {
        match self.mark {
            "[E] " => Some(Diagnostic::Error),
            "[W] " => Some(Diagnostic::Warning),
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
            _ => return self.title.to_owned(),
        };
        format!("{}\n{status}", self.title)
    }

    pub(crate) fn compact(self, fits: impl Fn(&str) -> bool) -> String {
        let Self { title, mark, file } = self;
        if fits(title) {
            return title.to_owned();
        }
        let short = format!("{mark}{file}");
        if fits(&short) {
            return short;
        }

        // Keep a common extension such as .tsx intact even on a narrow
        // inactive tab. Drop the space, then the brackets, only if needed.
        let tight = mark.trim_end();
        let symbol = tight.trim_matches(['[', ']']);
        let marker = file
            .rfind('.')
            .filter(|_| !mark.is_empty())
            .and_then(|dot| {
                [mark, tight, symbol]
                    .into_iter()
                    .find(|m| fits(&format!("{m}…{}", &file[dot..])))
            })
            .unwrap_or(mark);
        let prefix = format!("{marker}…");
        if !fits(&prefix) {
            return [tight, symbol, if symbol == "RO" { "R" } else { "" }]
                .into_iter()
                .find(|s| fits(s))
                .unwrap_or("")
                .to_owned();
        }
        // Measure the actual proportional font, including CJK fallback.
        // Start on a visible character, never a combining mark.
        let starts: Vec<_> = file
            .char_indices()
            .filter_map(|(i, ch)| (cached_char_width(ch) > 0).then_some(i))
            .collect();
        let first = starts.partition_point(|&i| !fits(&format!("{prefix}{}", &file[i..])));
        let start = starts.get(first).copied().unwrap_or(file.len());
        format!("{prefix}{}", &file[start..])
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
    fn jvide_heading_keeps_edits_and_file_extensions() {
        assert_eq!(fit("Private", 12), None);
        assert_eq!(fit("JVide", 12), None);
        assert_eq!(fit("JVide · dir/name", 20), None);
        assert_eq!(fit(&format!("JVide · {}", "x".repeat(49)), 20), None);
        let title = "JVide [+] · 订单明细.py";
        assert_eq!(fit(title, 23).unwrap(), title);
        assert_eq!(fit(title, 15).unwrap(), "[+] 订单明细.py");
        assert_eq!(fit(title, 10).unwrap(), "[+] …细.py");
        assert_eq!(fit(title, 3).unwrap(), "[+]");
        assert_eq!(fit(title, 1).unwrap(), "+");
        assert_eq!(fit(title, 0).unwrap(), "");
        let other = "JVide [*] · 订单明细.py";
        assert_eq!(fit(other, 10).unwrap(), "[*] …细.py");
        assert_eq!(fit(other, 3).unwrap(), "[*]");
        assert_eq!(fit(other, 1).unwrap(), "*");
        let readonly = "JVide [RO] · 订单明细.py";
        assert_eq!(fit(readonly, 24).unwrap(), readonly);
        assert_eq!(fit(readonly, 16).unwrap(), "[RO] 订单明细.py");
        assert_eq!(fit(readonly, 11).unwrap(), "[RO] …细.py");
        assert_eq!(fit(readonly, 4).unwrap(), "[RO]");
        assert_eq!(fit(readonly, 2).unwrap(), "RO");
        assert_eq!(fit(readonly, 1).unwrap(), "R");
        assert_eq!(fit(readonly, 0).unwrap(), "");
        assert_eq!(fit("JVide · Cafe\u{301}.rs", 4).unwrap(), "….rs");
        assert_eq!(fit("JVide · Cafe\u{301}.rs", 5).unwrap(), "…e\u{301}.rs");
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
            "[+] ….rs"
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
    fn only_an_explicit_diagnostic_marker_sets_severity() {
        for (mark, severity) in [("E", Diagnostic::Error), ("W", Diagnostic::Warning)] {
            let title = format!("JVide [{mark}] · 预览.rs");
            assert_eq!(
                Heading::new(&title, true).unwrap().diagnostic(),
                Some(severity)
            );
            assert_eq!(fit(&title, 3).unwrap(), format!("[{mark}]"));
            assert_eq!(fit(&title, 1).unwrap(), mark);
            assert_eq!(fit(&title, 0).unwrap(), "");
        }
        for title in [
            "JVide · [E] · name.rs",
            "JVide [+] · [W] file.rs",
            "JVide [RO] · W",
        ] {
            assert_eq!(Heading::new(title, true).unwrap().diagnostic(), None);
        }
    }

    #[test]
    fn jvide_heading_prefers_a_complete_extension_in_tight_spaces() {
        for (mark, symbol) in [
            ("[+]", "+"),
            ("[*]", "*"),
            ("[RO]", "RO"),
            ("[E]", "E"),
            ("[W]", "W"),
        ] {
            let title = format!("JVide {mark} · 订单明细.tsx");
            let width = mark.len() + 5;
            assert_eq!(fit(&title, width + 1).unwrap(), format!("{mark} ….tsx"));
            assert_eq!(fit(&title, width).unwrap(), format!("{mark}….tsx"));
            assert_eq!(fit(&title, width - 2).unwrap(), format!("{symbol}….tsx"));
            for cells in 0..=28 {
                let visible = fit(&title, cells).unwrap();
                assert!(visible.chars().map(cached_char_width).sum::<usize>() <= cells);
            }
        }
    }
}
