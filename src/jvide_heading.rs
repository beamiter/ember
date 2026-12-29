//! Presentation only. The caller supplies its already privacy-filtered tab
//! label. An OSC title never establishes a session identity or a file path.
use jterm_core::char_width::cached_char_width;

fn parts(label: &str) -> Option<(&'static str, &str)> {
    let (mark, file) = crate::jvide_title::parts(label)?;
    // JVide publishes at most 48 characters. Leave arbitrary OSC labels
    // outside this format to the host's usual clipping policy.
    if file.is_empty() || file.contains('/') || file.chars().take(49).count() > 48 {
        return None;
    }
    Some((mark, file))
}

pub(crate) fn is_editor_label(label: &str) -> bool {
    parts(label).is_some()
}

pub(crate) fn compact(label: &str, fits: impl Fn(&str) -> bool) -> Option<String> {
    let (mark, file) = parts(label)?;
    if fits(label) {
        return Some(label.to_owned());
    }
    let short = format!("{mark}{file}");
    if fits(&short) {
        return Some(short);
    }

    // Measure the actual proportional font, including CJK fallback. Search
    // only suffixes starting on a visible character, never a combining mark.
    let prefix = format!("{mark}…");
    if !fits(&prefix) {
        let choices: &[&str] = match mark {
            "[+] " => &["[+]", "+"],
            "[*] " => &["[*]", "*"],
            "[RO] " => &["[RO]", "RO", "R"],
            _ => &[],
        };
        let tiny = choices.iter().copied().find(|s| fits(s));
        return Some(tiny.unwrap_or("").to_owned());
    }
    let starts: Vec<_> = file
        .char_indices()
        .filter_map(|(i, ch)| (cached_char_width(ch) > 0).then_some(i))
        .collect();
    let first = starts.partition_point(|&i| !fits(&format!("{prefix}{}", &file[i..])));
    let start = starts.get(first).copied().unwrap_or(file.len());
    Some(format!("{prefix}{}", &file[start..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fit(title: &str, cells: usize) -> Option<String> {
        compact(title, |s| {
            s.chars().map(cached_char_width).sum::<usize>() <= cells
        })
    }

    #[test]
    fn jvide_heading_keeps_edits_and_file_extensions() {
        assert_eq!(fit("Private", 12), None);
        assert_eq!(fit("JVide", 12), None);
        assert_eq!(fit("JVide · dir/name", 20), None);
        assert!(!is_editor_label("Private"));
        assert!(is_editor_label("JVide · 订单明细.py"));
        assert!(is_editor_label("JVide [RO] · 订单明细.py"));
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
        assert_eq!(compact("JVide [+] · WWW.rs", fits).unwrap(), "[+] ….rs");
        assert_eq!(compact("JVide [+] · iii.rs", fits).unwrap(), "[+] iii.rs");
    }
}
