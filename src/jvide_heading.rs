//! Presentation only. The caller supplies its already privacy-filtered tab
//! label. An OSC title never establishes a session identity or a file path.
use jterm_core::char_width::cached_char_width;

pub(crate) fn compact(label: &str, cells: usize) -> Option<String> {
    let (mark, file) = if let Some(name) = label.strip_prefix("JVide [+] · ") {
        ("[+] ", name)
    } else {
        ("", label.strip_prefix("JVide · ")?)
    };
    if file.is_empty() || file.contains('/') {
        return None;
    }
    let width = file.chars().map(cached_char_width).sum::<usize>();
    // First remove the generic workspace prefix. Only remove the editor
    // prefix if it would crowd out the name. Retain the edit marker.
    if width + mark.len() + 8 <= cells {
        return Some(label.to_owned());
    }
    if width + mark.len() <= cells {
        return Some(format!("{mark}{file}"));
    }
    // Filenames often share a long prefix. Keep the distinguishing suffix
    // and extension. Never start the suffix at a combining mark.
    let mut room = cells.saturating_sub(mark.len() + 1);
    let mut start = file.len();
    for (i, c) in file.char_indices().rev() {
        let size = cached_char_width(c);
        if size > room {
            break;
        }
        room -= size;
        if size > 0 {
            start = i;
        }
    }
    Some(format!("{mark}…{}", &file[start..]))
}

#[test]
fn jvide_heading_keeps_edits_and_file_extensions() {
    assert_eq!(compact("Private", 12), None);
    assert_eq!(compact("JVide", 12), None);
    assert_eq!(compact("JVide · dir/name", 20), None);
    let title = "JVide [+] · 订单明细.py";
    assert_eq!(compact(title, 23).unwrap(), title);
    assert_eq!(compact(title, 15).unwrap(), "[+] 订单明细.py");
    assert_eq!(compact(title, 10).unwrap(), "[+] …细.py");
    assert_eq!(compact("JVide · Cafe\u{301}.rs", 4).unwrap(), "….rs");
    assert_eq!(
        compact("JVide · Cafe\u{301}.rs", 5).unwrap(),
        "…e\u{301}.rs"
    );
}
