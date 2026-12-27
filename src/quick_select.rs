//! Quick Select works on a frozen, local snapshot. No query or candidate is
//! a command, an OSC 8 target, a path to resolve, or a request to a provider.
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

pub(crate) const MAX_BYTES: usize = 128 * 1024;
// One bit per stable item ID in the snapshot's mark set.
const MAX_ITEMS: usize = u128::BITS as usize;
const MAX_VALUE: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Grid = 1,
    History = 2,
}

pub(crate) struct Item {
    pub kind: &'static str,
    pub value: Arc<str>,
    search: String,
    origin: Origin,
    // Filename offsets and source lines are derived together on the first
    // file filter and reused across edits to the same frozen snapshot.
    file: Option<FileParts>,
}

impl Item {
    pub fn hint(&self, position: usize) -> String {
        let suffix = match self.origin {
            Origin::Grid => "",
            Origin::History => "  ·  History",
        };
        let mut hint = if position < 9 {
            format!("Alt+{}  ·  {}{suffix}", position + 1, self.kind)
        } else {
            format!("{}{suffix}", self.kind)
        };
        // Some label fonts draw only the keycap's base. Identify the
        // sequence separately, leaving the displayed and copied path intact.
        let mut keycaps = self.value.match_indices('\u{20e3}').filter_map(|(i, _)| {
            let prefix = &self.value[..i];
            let base = prefix.strip_suffix('\u{fe0f}').unwrap_or(prefix);
            let key = base.chars().next_back()?;
            matches!(key, '#' | '*' | '0'..='9').then_some((key, base.len() != prefix.len()))
        });
        if let Some((key, vs16)) = keycaps.next() {
            hint.push_str("  ·  ");
            hint.push(key);
            hint.push_str(if vs16 { " keycap (VS16)" } else { " keycap" });
            let more = keycaps.count();
            if more > 0 {
                hint.push_str(&format!(" +{more}"));
            }
        }
        hint
    }
}

/// One logical line. Counting bytes while reading the cells also bounds
/// memory when a wrapped row contains thousands of multi-scalar clusters.
pub(crate) struct GridLine {
    text: String,
    remaining: usize,
}

impl GridLine {
    pub fn push(&mut self, text: &str) -> Option<()> {
        let Some(left) = self.remaining.checked_sub(text.len()) else {
            self.remaining = 0;
            return None;
        };
        self.remaining = left;
        self.text.push_str(text);
        Some(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterError {
    Unavailable,
    Query,
    IncompleteKeycap,
    Type,
    Source,
    Scheme,
    Host,
    Port,
    Phrase,
    Extension,
    Filename,
    Directory,
    Line,
    Column,
}

#[derive(PartialEq)]
enum Host<'a> {
    Ip(IpAddr),
    Name(&'a str),
    Subdomains(&'a str),
}

struct Endpoint<'a> {
    host: Host<'a>,
    port: Option<u16>,
}

fn port_number(value: &str) -> Option<u16> {
    // An unsigned parse on its own would allow a leading plus sign.
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

struct PortGroup {
    exclude: bool,
    ranges: Vec<std::ops::RangeInclusive<u16>>,
}

impl PortGroup {
    fn parse(list: &str, exclude: bool) -> Option<Self> {
        let mut ranges = Vec::new();
        for part in list.split([',', '，', '、']) {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let (first, last) = (port_number(first)?, port_number(last)?);
            if first > last {
                return None;
            }
            ranges.push(first..=last);
        }
        Some(Self { exclude, ranges })
    }

    fn matches(&self, port: Option<u16>) -> bool {
        port.is_some_and(|n| self.ranges.iter().any(|range| range.contains(&n))) != self.exclude
    }
}

impl<'a> Endpoint<'a> {
    // The inputs are already lowercased. No DNS lookup, IDNA conversion
    // or implicit scheme port is involved in matching displayed hosts.
    fn parse(value: &'a str) -> Option<Self> {
        let (name, port) = match value.rsplit_once(':') {
            // Bare IPv6 uses every colon. A port requires brackets.
            Some((name, port)) if !name.contains(':') || name.ends_with(']') => {
                (name, Some(port_number(port)?))
            }
            _ => (value, None),
        };
        let host = if let Some(bracketed) = name.strip_prefix('[') {
            Host::Ip(IpAddr::V6(bracketed.strip_suffix(']')?.parse().ok()?))
        } else if let Ok(ip) = name.parse() {
            Host::Ip(ip)
        } else {
            let name = name.strip_suffix('.').unwrap_or(name);
            let bare = name.strip_prefix("*.").unwrap_or(name);
            if has_invisible_text(bare)
                || (bare.contains('.') && bare.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
                || !bare.split('.').all(|label| {
                    label.chars().any(char::is_alphanumeric)
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label.chars().all(|ch| {
                            ch.is_alphanumeric()
                                || matches!(ch, '_' | '-' | '\u{0300}'..='\u{036f}')
                        })
                })
            {
                return None;
            }
            if let Some(suffix) = name.strip_prefix('*') {
                Host::Subdomains(suffix)
            } else {
                Host::Name(name)
            }
        };
        Some(Self { host, port })
    }

    fn from_item(kind: &str, value: &'a str, check_host: bool) -> Option<Self> {
        let address = match kind {
            "URL" => value
                .split_once("://")?
                .1
                .split(['/', '\\', '?', '#'])
                .next()?
                .rsplit('@')
                .next()?,
            "Address" => value,
            // A bare dotted host with a port has the same shape as a
            // diagnostic. Only a host filter can disambiguate it. Keep
            // the original kind, filename and line for file queries.
            "Path" if check_host && value.contains('.') => {
                let endpoint = Self::parse(value)?;
                return (endpoint.port.is_some() && matches!(endpoint.host, Host::Name(_)))
                    .then_some(endpoint);
            }
            _ => return None,
        };
        let endpoint = Self::parse(address)?;
        (!matches!(endpoint.host, Host::Subdomains(_))).then_some(endpoint)
    }

    fn matches(&self, item: &Self) -> bool {
        (self.port.is_none() || self.port == item.port)
            && match (&self.host, &item.host) {
                (Host::Subdomains(suffix), Host::Name(name)) => name.ends_with(suffix),
                _ => self.host == item.host,
            }
    }
}

struct ExtensionGroup<'a> {
    exclude: bool,
    suffixes: Vec<&'a str>,
}

impl<'a> ExtensionGroup<'a> {
    fn parse(list: &'a str, exclude: bool) -> Option<Self> {
        let mut suffixes = Vec::new();
        for label in list.split([',', '，', '、']) {
            let suffix = label.strip_prefix('.').unwrap_or(label);
            // Lowercasing can add combining accents, including the dot of İ.
            if !suffix.split('.').all(|part| {
                part.chars().any(char::is_alphanumeric)
                    && part.chars().all(|ch| {
                        ch.is_alphanumeric()
                            || matches!(ch, '_' | '-' | '+' | '\u{0300}'..='\u{036f}')
                    })
            }) {
                return None;
            }
            suffixes.push(suffix);
        }
        Some(Self { exclude, suffixes })
    }

    fn matches(&self, leaf: &str) -> bool {
        // ".env" alone has no stem. "a.env" and ".local.env" do.
        self.suffixes.iter().any(|suffix| {
            leaf.strip_suffix(suffix)
                .is_some_and(|stem| stem.len() > 1 && stem.ends_with('.'))
        }) != self.exclude
    }
}

fn position(value: &str) -> Option<u32> {
    value
        .parse()
        .ok()
        .filter(|&n| n > 0 && !value.starts_with('+'))
}

#[derive(Clone, Copy)]
struct PositionRange {
    first: u32,
    last: u32,
}

impl PositionRange {
    fn single(line: u32) -> Self {
        Self {
            first: line,
            last: line,
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let Some((first, last)) = text.split_once('-') else {
            return position(text).map(Self::single);
        };
        let (first, last) = (position(first)?, position(last)?);
        (first <= last).then_some(Self { first, last })
    }

    fn overlaps(self, other: Self) -> bool {
        self.first <= other.last && other.first <= self.last
    }
}

struct PositionGroup {
    exclude: bool,
    ranges: Vec<PositionRange>,
}

impl PositionGroup {
    fn parse(list: &str, exclude: bool) -> Option<Self> {
        let ranges = list
            .split([',', '，', '、'])
            .map(PositionRange::parse)
            .collect::<Option<_>>()?;
        Some(Self { exclude, ranges })
    }

    fn overlaps(&self, span: PositionRange) -> bool {
        self.ranges.iter().any(|range| range.overlaps(span))
    }
}

#[derive(Clone, Copy)]
struct SourceSpan {
    lines: PositionRange,
    // Explicit endpoint columns in source order. The final column may
    // precede the first column when the span crosses a line boundary.
    columns: Option<(u32, u32)>,
}

impl SourceSpan {
    fn point(line: u32, column: Option<u32>) -> Self {
        Self {
            lines: PositionRange::single(line),
            columns: column.map(|c| (c, c)),
        }
    }

    // Accept #L7, #L7-L9, #L7C3 and #L7C3-L9C5. A half-specified
    // column range must never turn into a valid line-only location.
    fn anchor(text: &str) -> Option<Self> {
        fn endpoint(value: &str) -> Option<(u32, Option<u32>)> {
            let value = value.strip_prefix(['l', 'L'])?;
            match value.split_once(['c', 'C']) {
                Some((line, column)) => Some((position(line)?, Some(position(column)?))),
                None => Some((position(value)?, None)),
            }
        }
        let Some((start, end)) = text.split_once('-') else {
            let (line, column) = endpoint(text)?;
            return Some(Self::point(line, column));
        };
        let (first, start) = endpoint(start)?;
        let (last, end) = endpoint(end)?;
        if start.is_some() != end.is_some() || (first, start) > (last, end) {
            return None;
        }
        Some(Self {
            lines: PositionRange { first, last },
            columns: start.zip(end),
        })
    }

    // For a multi-line span, every interior line covers all columns.
    // At most two boundary lines need checking, even for a huge range.
    fn lines_at_columns(self, group: &PositionGroup) -> Option<PositionRange> {
        let (start, end) = self.columns?;
        let mut lines = self.lines;
        if lines.first == lines.last {
            return group
                .overlaps(PositionRange {
                    first: start,
                    last: end,
                })
                .then_some(lines);
        }
        if !group.ranges.iter().any(|range| range.last >= start) {
            lines.first += 1;
        }
        if !group.ranges.iter().any(|range| range.first <= end) {
            lines.last -= 1;
        }
        (lines.first <= lines.last).then_some(lines)
    }
}

// Inspect only the lowercased search key. Never rewrite what gets copied.
#[derive(Default)]
struct FileParts {
    name: std::ops::Range<usize>,
    location: Option<SourceSpan>,
    // Only for shell-escaped spaces. The cached offsets address this key
    // when present, never the original clipboard value.
    unescaped: Option<Box<str>>,
}

impl FileParts {
    fn matches_location(&self, lines: &[PositionGroup], columns: &[PositionGroup]) -> bool {
        let matches_lines = |span: PositionRange| {
            lines
                .iter()
                .all(|group| group.overlaps(span) != group.exclude)
        };
        let Some(location) = self.location else {
            return lines.iter().chain(columns).all(|group| group.exclude);
        };
        // Each column predicate must match on the requested lines. In
        // particular a column on the final line cannot satisfy a query
        // restricted to the first line, or exclude that line's results.
        if !matches_lines(location.lines) {
            return false;
        }
        // A column group can only remove the first or last line (or both).
        // Check each possible subspan once, keeping many filters linear.
        let mut trimmed = [[None; 2]; 2];
        trimmed[0][0] = Some(true);
        columns.iter().all(|group| {
            let hit = location.lines_at_columns(group).is_some_and(|span| {
                let first = usize::from(span.first != location.lines.first);
                let last = usize::from(span.last != location.lines.last);
                *trimmed[first][last].get_or_insert_with(|| matches_lines(span))
            });
            hit != group.exclude
        })
    }
}

fn file_parts(kind: &str, value: &str) -> FileParts {
    if kind == "URL" || (kind == "Path" && value.starts_with(crate::artifact_uri::PREFIX)) {
        // Only a complete fragment on a nonempty filename can supply a
        // location. Ports and numbers inside a query are not diagnostics.
        let (path, fragment) = value.split_once('#').unwrap_or((value, ""));
        let path = if kind == "URL" {
            let path = path.split_once('?').map_or(path, |(path, _)| path);
            if !path
                .split_once("://")
                .is_some_and(|(_, rest)| rest.contains('/'))
            {
                return FileParts::default();
            }
            path
        } else {
            path
        };
        let start = path.rfind('/').map_or(0, |slash| slash + 1);
        let location = SourceSpan::anchor(fragment).filter(|_| start < path.len());
        return FileParts {
            name: start..path.len(),
            location,
            unescaped: None,
        };
    }
    if kind != "Path" {
        return FileParts::default();
    }
    // Mirror word_end: Unix shell escapes belong to the name. Keep
    // drive and UNC separators, including a space after a backslash.
    let unescaped = (value.contains(r"\ ") && !windows_path(value))
        .then(|| value.replace(r"\ ", " ").into_boxed_str());
    let value = unescaped.as_deref().unwrap_or(value);
    let leaf = value.rsplit(['/', '\\']).next().unwrap_or_default();
    let start = value.len() - leaf.len();
    let (name, location) = local_file_parts(leaf);
    FileParts {
        name: start..start + name.len(),
        location,
        unescaped,
    }
}

fn local_file_parts(mut leaf: &str) -> (&str, Option<SourceSpan>) {
    if let Some((name, fragment)) = leaf.rsplit_once('#') {
        if let Some(span) = SourceSpan::anchor(fragment) {
            return (
                name,
                (!name.is_empty() && !has_fragment_marker(name)).then_some(span),
            );
        }
    }
    if let Some((name, span)) = diagnostic_location(leaf) {
        return (name, Some(span));
    }
    // Preserve the filename filter's treatment of numeric suffixes, even
    // for tools that report zero. Only complete, positive coordinates supply
    // a line. Never reinterpret a malformed column as the line number.
    let mut line = None;
    let mut column = None;
    let mut valid = true;
    for _ in 0..2 {
        let Some((name, number)) = leaf.rsplit_once(':') else {
            break;
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            break;
        }
        column = line;
        line = position(number);
        valid &= line.is_some();
        leaf = name;
    }
    if !valid
        || leaf.is_empty()
        || leaf.contains([':', '?'])
        || has_fragment_marker(leaf)
        || (column.is_some() && leaf.parse::<IpAddr>().is_ok())
    {
        line = None;
    }
    (leaf, line.map(|line| SourceSpan::point(line, column)))
}

// The cached leaf offset already excludes URL queries and fragments.
// Match displayed directory components only, without resolving the path.
fn directory_matches(kind: &str, parent: &str, pattern: &str) -> bool {
    let path = if kind == "URL" {
        parent
            .split_once("://")
            .and_then(|(_, authority)| authority.split_once('/'))
            .map_or("", |(_, path)| path)
    } else if let Some(unc) = parent.strip_prefix(r"\\") {
        unc.split_once('\\').map_or("", |(_, path)| path)
    } else {
        parent.strip_prefix("sandbox:").unwrap_or(parent)
    };
    let local = kind == "Path";
    let path = if (local || parent.starts_with("file://"))
        && path.as_bytes().get(1) == Some(&b':')
        && windows_path(path)
    {
        &path[3..]
    } else {
        path
    };
    path.split(|ch| ch == '/' || (local && ch == '\\'))
        .any(|part| !matches!(part, "" | "." | "..") && filename_matches(part, pattern))
}

const KEYCAP_SUFFIX: &str = "\u{fe0f}\u{20e3}";

// A keycap's base character belongs to the filename. It cannot also be
// the start of a fragment or a wildcard in a filename filter.
fn plain_symbols(text: &str, symbol: char) -> impl Iterator<Item = usize> + '_ {
    text.match_indices(symbol).filter_map(move |(i, _)| {
        let rest = &text[i + symbol.len_utf8()..];
        (!rest.starts_with(KEYCAP_SUFFIX) && !rest.starts_with('\u{20e3}')).then_some(i)
    })
}

fn has_fragment_marker(text: &str) -> bool {
    plain_symbols(text, '#').next().is_some()
}

// Match the anchored prefix, then consume the earliest possible instance
// of each middle fragment. The remaining text must end with the suffix.
fn filename_matches(leaf: &str, pattern: &str) -> bool {
    if leaf.is_empty() {
        return false;
    }
    let mut wildcards = plain_symbols(pattern, '*');
    let Some(mut last) = wildcards.next() else {
        return leaf == pattern;
    };
    let Some(mut text) = leaf.strip_prefix(&pattern[..last]) else {
        return false;
    };
    for next in wildcards {
        let fragment = &pattern[last + 1..next];
        last = next;
        if fragment.is_empty() {
            continue;
        }
        let Some((_, after)) = text.split_once(fragment) else {
            return false;
        };
        text = after;
    }
    text.ends_with(&pattern[last + 1..])
}

// Both standalone phrases and name:"two words" consume one entire term.
fn quoted_term(text: &str) -> Option<(&str, &str)> {
    let first = text.chars().next()?;
    let close = crate::artifact_uri::closing_bracket(first).unwrap_or(first);
    let (phrase, after) = text[first.len_utf8()..].split_once(close)?;
    (!phrase.trim().is_empty() && (after.is_empty() || after.starts_with(char::is_whitespace)))
        .then_some((phrase, after.trim_start()))
}

pub(crate) struct QuickSelect {
    items: Vec<Item>,
    seen: HashSet<Arc<str>>,
    visible: Vec<usize>,
    marked: u128,
    anchor: Option<usize>,
    filter_query: String,
    remaining: usize,
    limited: bool,
    clipped_rows: bool,
    error: Option<FilterError>,
}

impl QuickSelect {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            seen: HashSet::new(),
            visible: Vec::new(),
            marked: 0,
            anchor: None,
            filter_query: String::new(),
            remaining: MAX_BYTES,
            limited: false,
            clipped_rows: false,
            error: None,
        }
    }

    /// A refresh that lost its displayed frame must not retain old copy
    /// targets or claim that a valid filter failed to match anything.
    pub fn unavailable() -> Self {
        Self {
            error: Some(FilterError::Unavailable),
            remaining: 0,
            ..Self::new()
        }
    }

    pub fn mark_limited(&mut self) {
        self.limited = true;
    }

    /// A resize cut off part of a row. Keep this reason distinct from
    /// concealed text, incomplete output, and the scan budget.
    pub(crate) fn note_clipped_row(&mut self) {
        self.mark_limited();
        self.clipped_rows = true;
    }

    pub(crate) fn has_clipped_rows(&self) -> bool {
        self.clipped_rows
    }

    /// Visit complete logical lines, newest first. If part of a line is
    /// hidden or missing, discard the entire line, never a partial address.
    /// The grid and all later text sources share one byte budget.
    pub fn scan_grid(
        &mut self,
        rows: usize,
        wrapped: impl Fn(usize) -> bool,
        mut read: impl FnMut(usize, &mut GridLine) -> Option<()>,
    ) {
        let mut line = GridLine {
            text: String::new(),
            remaining: self.remaining,
        };
        let mut start = rows;
        while start > 0 {
            if line.remaining == 0 || self.items.len() == MAX_ITEMS {
                self.mark_limited();
                break;
            }
            let end = start;
            start -= 1;
            while start > 0 && wrapped(start - 1) {
                start -= 1;
            }
            line.text.clear();
            if wrapped(end - 1) || !(start..end).all(|row| read(row, &mut line).is_some()) {
                self.mark_limited();
                continue;
            }
            self.scan(&line.text);
        }
        self.remaining = line.remaining;
    }

    /// Sources are delivered most recent first. Never join separate commands,
    /// or offer a suffix of a value bisected by our snapshot budget.
    pub fn scan(&mut self, text: &str) {
        self.scan_source(text, std::iter::empty(), Origin::Grid);
    }

    /// The archive keeps styles in ascending UTF-8 byte order. Walk them
    /// backwards with the logical lines, in the original byte coordinates.
    /// Omitting an entire affected line also prevents matching either side of
    /// hidden text as a standalone path.
    pub fn scan_archive(
        &mut self,
        text: &str,
        hidden: impl DoubleEndedIterator<Item = std::ops::Range<usize>>,
    ) {
        self.scan_source(text, hidden, Origin::History);
    }

    // Visit the displayed grid first. When a value is repeated in older
    // output, the first admitted occurrence keeps its origin and position.
    fn scan_source(
        &mut self,
        text: &str,
        hidden: impl DoubleEndedIterator<Item = std::ops::Range<usize>>,
        origin: Origin,
    ) {
        let mut hidden = hidden.rev().peekable();
        let mut line_end = text.strip_suffix('\n').unwrap_or(text).len();
        if self.remaining == 0 || self.items.len() == MAX_ITEMS {
            self.limited |= !text.is_empty();
            return;
        }
        let start = text.len().saturating_sub(self.remaining);
        let text = if start == 0 {
            text
        } else {
            self.limited = true;
            let start = text.ceil_char_boundary(start);
            if text.as_bytes()[start - 1] == b'\n' {
                &text[start..]
            } else {
                text[start..].split_once('\n').map_or("", |(_, tail)| tail)
            }
        };
        self.remaining = if start == 0 {
            self.remaining - text.len()
        } else {
            0
        };
        for line in text.rsplit_terminator('\n') {
            let line_start = line_end - line.len();
            while hidden.next_if(|span| span.start >= line_end).is_some() {}
            line_end = line_start.saturating_sub(1);
            if hidden.peek().is_some_and(|span| span.end > line_start) {
                self.mark_limited();
                continue;
            }
            let line = line.strip_suffix('\r').unwrap_or(line);
            let mut rest = line;
            while !rest.is_empty() {
                if self.items.len() == MAX_ITEMS {
                    self.limited = true;
                    return;
                }
                let before = rest;
                rest = rest.trim_start_matches(separator);
                let Some(first) = rest.chars().next() else {
                    break;
                };
                if let Some(after) = skip_log_word(rest) {
                    rest = after;
                    continue;
                }
                // Preserve punctuation within visible artifacts. Generic word
                // splitting would truncate a name at e.g. a full-width '('.
                let prev = before[..before.len() - rest.len()].chars().next_back();
                let Some((value, kind, after)) =
                    next_token(rest, first, prev, before.len() == line.len())
                else {
                    break;
                };
                rest = after;
                if value.is_empty() || value.len() > MAX_VALUE {
                    self.limited |= value.len() > MAX_VALUE;
                    continue;
                }
                let Some(kind) = kind.or_else(|| classify(value)) else {
                    continue;
                };
                if self.seen.contains(value) {
                    continue;
                }
                let invalid = match kind {
                    "Path" => unsafe_path_text(value),
                    _ => has_invisible_text(value),
                };
                if invalid {
                    continue;
                }
                // Allocate the complete key once for ASCII paths and URLs.
                // Unicode lowercase mappings can expand, e.g. dotted I.
                let mut search = String::with_capacity(kind.len() + 1 + value.len());
                search.push_str(kind);
                search.push(' ');
                search.push_str(value);
                if search.is_ascii() {
                    search.make_ascii_lowercase();
                } else {
                    search = search.to_lowercase();
                }
                let value: Arc<str> = value.into();
                self.seen.insert(value.clone());
                self.visible.push(self.items.len());
                self.items.push(Item {
                    kind,
                    origin,
                    search,
                    file: None,
                    value,
                });
            }
        }
    }

    /// Only the visible index changes when the user types. Pointer identity
    /// stays attached to the original item through filtering and navigation.
    pub fn filter(&mut self, query: &str) {
        self.visible.clear();
        if self.error == Some(FilterError::Unavailable) {
            return;
        }
        // An editor repaint can reapply the exact same filter. An actual
        // edit starts a new range, even if it matches the very same rows.
        if self.filter_query != query {
            self.anchor = None;
            query.clone_into(&mut self.filter_query);
        }
        self.error = None;
        if query.starts_with('\u{fffd}')
            || query.len() > jterm_core::workflows::MAX_PICKER_QUERY_BYTES
        {
            self.error = Some(FilterError::Query);
            return;
        }
        // Check before parsing any term, including exclusions and free text.
        // A partial keycap can otherwise match a prefix of a complete one.
        if query.contains('\u{fe0f}') {
            match path_text(query) {
                PathText::Valid => {}
                PathText::IncompleteKeycap => {
                    self.error = Some(FilterError::IncompleteKeycap);
                    return;
                }
                PathText::Unsafe => {
                    self.error = Some(FilterError::Query);
                    return;
                }
            }
        }
        if query.trim().is_empty() {
            self.visible.extend(0..self.items.len());
            return;
        }
        let lowercase;
        let query = if query.is_ascii() && !query.bytes().any(|b| b.is_ascii_uppercase()) {
            query
        } else {
            lowercase = query.to_lowercase();
            &lowercase
        };
        // Each term narrows the current set, including exclusions. Parse all
        // labels before complementing a group so a typo can never widen a copy.
        let mut allowed = ALL_KINDS;
        let mut origins = Origin::Grid as u16 | Origin::History as u16;
        let mut schemes = u16::MAX;
        let mut words = Vec::new();
        let mut phrases = Vec::new();
        let mut extensions = Vec::new();
        let mut names = Vec::new();
        let mut directories = Vec::new();
        let mut lines = Vec::new();
        let mut columns = Vec::new();
        let mut hosts = Vec::new();
        let mut ports = Vec::new();
        let mut rest = query.trim_start();
        while let Some(first) = rest.chars().next() {
            if matches!(first, '"' | '“' | '「' | '『') {
                let Some((phrase, after)) = quoted_term(rest) else {
                    self.error = Some(FilterError::Phrase);
                    return;
                };
                phrases.push(phrase);
                rest = after;
                continue;
            }
            let input = rest;
            let (token, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            rest = after.trim_start();
            let exclude = token.starts_with('-');
            let Some((field, list)) = token
                .strip_prefix('-')
                .unwrap_or(token)
                .split_once([':', '：'])
            else {
                words.push(token);
                continue;
            };
            let directory = matches!(field, "dir" | "目录");
            if directory || matches!(field, "name" | "文件名") {
                let error = if directory {
                    FilterError::Directory
                } else {
                    FilterError::Filename
                };
                let pattern = if list.starts_with(['"', '“', '「', '『']) {
                    let Some((pattern, tail)) = quoted_term(&input[token.len() - list.len()..])
                    else {
                        self.error = Some(error);
                        return;
                    };
                    rest = tail;
                    pattern
                } else {
                    list
                };
                // The input field replaces forbidden formatting marks with
                // U+FFFD. Such an exclusion can never match a valid value.
                if pattern.is_empty()
                    || unsafe_path_text(pattern)
                    || pattern.contains(['/', '\\', '?', '"', '“', '”', '「', '」', '『', '』'])
                {
                    self.error = Some(error);
                    return;
                }
                if directory {
                    directories.push((pattern, exclude));
                } else {
                    names.push((pattern, exclude));
                }
                continue;
            }
            if matches!(field, "scheme" | "协议") {
                let Some(mask) = label_mask(list, exclude, scheme_bit) else {
                    self.error = Some(FilterError::Scheme);
                    return;
                };
                schemes &= mask;
                continue;
            }
            if matches!(field, "host" | "主机") {
                let Some(group) = list
                    .split([',', '，', '、'])
                    .map(Endpoint::parse)
                    .collect::<Option<Vec<_>>>()
                else {
                    self.error = Some(FilterError::Host);
                    return;
                };
                hosts.push((group, exclude));
                continue;
            }
            if matches!(field, "port" | "端口") {
                let Some(group) = PortGroup::parse(list, exclude) else {
                    self.error = Some(FilterError::Port);
                    return;
                };
                ports.push(group);
                continue;
            }
            let column = matches!(field, "col" | "column" | "列" | "列号");
            if column || matches!(field, "line" | "行号") {
                let Some(group) = PositionGroup::parse(list, exclude) else {
                    self.error = Some(if column {
                        FilterError::Column
                    } else {
                        FilterError::Line
                    });
                    return;
                };
                if column {
                    columns.push(group);
                } else {
                    lines.push(group);
                }
                continue;
            }
            if matches!(field, "ext" | "后缀" | "扩展名") {
                let Some(group) = ExtensionGroup::parse(list, exclude) else {
                    self.error = Some(FilterError::Extension);
                    return;
                };
                extensions.push(group);
                continue;
            }
            if matches!(field, "source" | "来源") {
                let Some(mask) = label_mask(list, exclude, origin_bit) else {
                    self.error = Some(FilterError::Source);
                    return;
                };
                origins &= mask;
                continue;
            }
            if !matches!(field, "type" | "类型") {
                words.push(token);
                continue;
            }
            let Some(mask) = label_mask(list, exclude, kind_bit) else {
                self.error = Some(FilterError::Type);
                return;
            };
            allowed &= mask;
        }
        if allowed == 0 || origins == 0 || schemes == 0 {
            return;
        }
        words.sort_unstable();
        words.dedup();
        phrases.sort_unstable();
        phrases.dedup();
        directories.sort_unstable();
        directories.dedup();
        let positive_host = hosts.iter().any(|(_, exclude)| !exclude);
        self.visible
            .extend(self.items.iter_mut().enumerate().filter_map(|(id, item)| {
                if origins & item.origin as u16 == 0
                    || (allowed != ALL_KINDS
                        && kind_bit(item.kind).is_none_or(|bit| allowed & bit == 0))
                {
                    return None;
                }
                // The search key starts with the ASCII category and a space.
                // Quoted terms match only text that would reach the clipboard.
                let value = &item.search[item.kind.len() + 1..];
                if schemes != u16::MAX {
                    // Exclusions alone keep files, addresses and other non-URLs.
                    let bit = if item.kind == "URL" {
                        scheme_bit(value.split_once("://")?.0)?
                    } else {
                        NON_URL
                    };
                    if schemes & bit == 0 {
                        return None;
                    }
                }
                if !hosts.is_empty() || !ports.is_empty() {
                    let endpoint = Endpoint::from_item(item.kind, value, !hosts.is_empty());
                    if hosts.iter().any(|(group, exclude)| {
                        endpoint
                            .as_ref()
                            .is_some_and(|host| group.iter().any(|p| p.matches(host)))
                            == *exclude
                    }) {
                        return None;
                    }
                    // An unrelated negative host filter must never promote
                    // file:line entries into a port query.
                    let port = endpoint
                        .filter(|_| item.kind != "Path" || positive_host)
                        .and_then(|endpoint| endpoint.port);
                    if !ports.iter().all(|group| group.matches(port)) {
                        return None;
                    }
                }
                if !extensions.is_empty()
                    || !names.is_empty()
                    || !lines.is_empty()
                    || !columns.is_empty()
                    || !directories.is_empty()
                {
                    let file = item
                        .file
                        .get_or_insert_with(|| file_parts(item.kind, value));
                    let value = file.unescaped.as_deref().unwrap_or(value);
                    let leaf = &value[file.name.clone()];
                    if !file.matches_location(&lines, &columns)
                        || !extensions.iter().all(|group| group.matches(leaf))
                        || directories.iter().any(|&(pattern, exclude)| {
                            directory_matches(item.kind, &value[..file.name.start], pattern)
                                == exclude
                        })
                        || names
                            .iter()
                            .any(|&(pattern, exclude)| filename_matches(leaf, pattern) == exclude)
                    {
                        return None;
                    }
                }
                (words.iter().all(|word| item.search.contains(*word))
                    && phrases.iter().all(|phrase| value.contains(*phrase)))
                .then_some(id)
            }));
    }

    pub fn len(&self) -> usize {
        self.visible.len()
    }

    pub fn results(&self) -> impl ExactSizeIterator<Item = (usize, &Item)> {
        self.visible.iter().map(|&id| (id, &self.items[id]))
    }

    /// Marks belong to the frozen snapshot. A narrower filter can hide a
    /// mark, but a stale row action cannot change it while it is hidden.
    pub fn is_marked(&self, id: usize) -> bool {
        id < MAX_ITEMS && self.marked & (1 << id) != 0
    }

    pub fn toggle_mark(&mut self, id: usize) -> bool {
        if self.visible.binary_search(&id).is_err() {
            return false;
        }
        self.marked ^= 1 << id;
        self.anchor = Some(id);
        true
    }

    fn anchor_position(&self) -> Option<usize> {
        self.visible.binary_search(&self.anchor?).ok()
    }

    /// The anchor is a stable snapshot ID, even when the row was unchecked.
    pub fn mark_anchor(&self) -> Option<usize> {
        self.anchor_position()
            .map(|position| self.visible[position])
    }

    fn mark_mask(ids: &[usize]) -> u128 {
        ids.iter().fold(0, |mask, &id| mask | (1 << id))
    }

    /// Apply the anchor's current state to an inclusive range in display
    /// order. A repeated range is valid and leaves the anchor in place.
    pub fn mark_range(&mut self, id: usize) -> bool {
        let Some(start) = self.anchor_position() else {
            return self.toggle_mark(id);
        };
        let Ok(end) = self.visible.binary_search(&id) else {
            return false;
        };
        let mask = Self::mark_mask(&self.visible[start.min(end)..=start.max(end)]);
        if self.is_marked(self.visible[start]) {
            self.marked |= mask;
        } else {
            self.marked &= !mask;
        }
        true
    }

    pub fn mark_visible(&mut self) {
        self.marked |= Self::mark_mask(&self.visible);
        self.anchor = None;
    }

    pub fn invert_visible(&mut self) {
        self.marked ^= Self::mark_mask(&self.visible);
        self.anchor = None;
    }

    pub fn clear_visible_marks(&mut self) {
        self.marked &= !Self::mark_mask(&self.visible);
        self.anchor = None;
    }

    pub fn clear_marks(&mut self) {
        self.marked = 0;
        self.anchor = None;
    }

    /// Combine with the snapshot and filter identity for pointer gestures.
    /// Neither the values nor their hashes need to enter the widget ID.
    pub fn mark_key(&self) -> u128 {
        self.marked
    }

    pub fn marked_count(&self) -> usize {
        self.marked.count_ones() as usize
    }

    pub fn visible_marked_count(&self) -> usize {
        self.marked_ids().count()
    }

    pub(crate) fn keycap_in_progress(&self) -> bool {
        self.error == Some(FilterError::IncompleteKeycap)
    }

    pub fn filter_error(&self) -> Option<&'static str> {
        match self.error? {
            FilterError::Unavailable => Some("Snapshot unavailable"),
            FilterError::Query => Some("Invalid filter"),
            FilterError::IncompleteKeycap => Some("Incomplete keycap"),
            FilterError::Line => Some("Invalid line"),
            FilterError::Column => Some("Invalid column"),
            FilterError::Filename => Some("Invalid filename"),
            FilterError::Directory => Some("Invalid directory"),
            FilterError::Scheme => Some("Invalid scheme"),
            FilterError::Host => Some("Invalid host"),
            FilterError::Port => Some("Invalid port"),
            FilterError::Type => Some("Invalid type"),
            FilterError::Source => Some("Invalid source"),
            FilterError::Phrase => Some("Invalid phrase"),
            FilterError::Extension => Some("Invalid extension"),
        }
    }

    pub fn filter_hint(&self) -> Option<&'static str> {
        if self.error.is_none() && self.visible.is_empty() && self.has_clipped_rows() {
            return Some(
                "No matches. Quick Select skipped clipped lines. Redraw the output and press F5.",
            );
        }
        match self.error? {
            FilterError::Unavailable => {
                Some("Cannot read the displayed terminal. Press F5 to retry.")
            }
            FilterError::Query => Some("Edit the shortened or invalid filter before copying."),
            FilterError::IncompleteKeycap => {
                Some("Finish the keycap or remove its emoji selector.")
            }
            FilterError::Line => Some("Try line:7,12-20 or -行号：8-10"),
            FilterError::Column => Some("Try col:3,5-8 or -列号：9"),
            FilterError::Directory => {
                Some("Try dir:src or -目录：test* · One directory name per filter")
            }
            FilterError::Filename => {
                Some("Try name:main.rs or -文件名：*.test.* · Only * is a wildcard")
            }
            FilterError::Scheme => Some("Try scheme:https,ssh or -协议：file"),
            FilterError::Host => {
                Some("Try host:example.com,*.example.com or -主机：localhost:3000")
            }
            FilterError::Port => Some("Try port:443,8000-8090 or -端口：3000 · 0–65535"),
            FilterError::Type => Some("Try type:path,url or -类型：地址、哈希"),
            FilterError::Source => Some("Try source:grid, source:history or -来源：历史"),
            FilterError::Extension => Some("Try ext:rs,md or -后缀：tar.gz"),
            FilterError::Phrase => Some("Use paired quotes around a phrase, e.g. “年度 报告”"),
        }
    }

    pub fn status(&self) -> String {
        let scope = if self.limited {
            " · Limited snapshot"
        } else {
            ""
        };
        if let Some(error) = self.filter_error() {
            return format!("{error}{scope}");
        }
        format!("{} of {}{scope}", self.len(), self.items.len())
    }

    /// A named row must still belong to the filter. Bulk copy is explicit,
    /// bounded by the snapshot budget, and never adds a trailing newline.
    pub fn copy_row(&self, id: usize) -> Option<String> {
        self.visible.binary_search(&id).ok()?;
        Some(self.items[id].value.to_string())
    }

    pub fn copy_at(&self, position: usize) -> Option<String> {
        self.copy_row(*self.visible.get(position)?)
    }

    /// Filter the original visible order, so changing a query can never
    /// export a hidden value or reorder the subset by click order.
    fn marked_ids(&self) -> impl Iterator<Item = usize> + Clone + '_ {
        self.visible
            .iter()
            .copied()
            .filter(|&id| self.is_marked(id))
    }

    pub fn copy_marked(&self) -> Option<String> {
        self.copy_lines(self.marked_ids())
    }

    pub fn copy_marked_json(&self) -> Option<String> {
        self.copy_array(self.marked_ids())
    }

    pub fn copy_all(&self) -> Option<String> {
        self.copy_lines(self.visible.iter().copied())
    }

    pub fn copy_json(&self) -> Option<String> {
        self.copy_array(self.visible.iter().copied())
    }

    /// Empty selections must leave the clipboard untouched in both formats.
    fn copy_array(&self, ids: impl Iterator<Item = usize>) -> Option<String> {
        let values: Vec<_> = ids.map(|id| self.items[id].value.as_ref()).collect();
        if values.is_empty() {
            return None;
        }
        serde_json::to_string(&values).ok()
    }

    fn copy_lines(&self, ids: impl Iterator<Item = usize> + Clone) -> Option<String> {
        let bytes = ids
            .clone()
            .map(|id| self.items[id].value.len() + 1)
            .sum::<usize>()
            .checked_sub(1)?;
        let mut text = String::with_capacity(bytes);
        for (i, id) in ids.enumerate() {
            if i != 0 {
                text.push('\n');
            }
            text.push_str(&self.items[id].value);
        }
        Some(text)
    }
}

// Validate the full list before applying an exclusion. A typo in the
// last label must never expose other values to a bulk copy.
fn label_mask(list: &str, exclude: bool, bit: impl Fn(&str) -> Option<u16>) -> Option<u16> {
    let mut group = 0;
    for label in list.split([',', '，', '、']) {
        group |= bit(label)?;
    }
    Some(if exclude { !group } else { group })
}

const URL_SCHEMES: &[&str] = &[
    "https", "http", "ws", "wss", "ssh", "git", "git+ssh", "ftp", "sftp", "file",
];
const NON_URL: u16 = 1 << URL_SCHEMES.len();

fn scheme_bit(label: &str) -> Option<u16> {
    URL_SCHEMES
        .iter()
        .position(|scheme| label.eq_ignore_ascii_case(scheme))
        .map(|index| 1 << index)
}

fn origin_bit(label: &str) -> Option<u16> {
    match label {
        "grid" | "screen" | "屏幕" | "网格" => Some(Origin::Grid as u16),
        "history" | "历史" => Some(Origin::History as u16),
        _ => None,
    }
}

const ALL_KINDS: u16 = 0b11111;

fn kind_bit(label: &str) -> Option<u16> {
    match label {
        "Path" | "path" | "路径" => Some(1),
        "URL" | "url" | "网址" | "链接" => Some(2),
        "Address" | "address" | "地址" => Some(4),
        "Hash" | "hash" | "哈希" => Some(8),
        "UUID" | "uuid" | "标识符" => Some(16),
        _ => None,
    }
}

fn separator(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t'
            | '<'
            | '>'
            | '|'
            | '，'
            | '。'
            | '；'
            | '、'
            | '：'
            | '（'
            | '）'
            | '【'
            | '】'
            | '“'
            | '”'
            | '「'
            | '」'
            | '《'
            | '》'
            | '『'
            | '』'
    )
}

fn quote(ch: char) -> bool {
    matches!(ch, '"' | '\'' | '\x60')
}

// A token that failed artifact validation must still consume its whole
// wrapper. The classifier below rejects the full invalid URI, without
// offering an apparent path from the middle of the destination.
fn next_token(
    text: &str,
    first: char,
    prev: Option<char>,
    line_start: bool,
) -> Option<(&str, Option<&'static str>, &str)> {
    use crate::artifact_uri::{take, visible_uri, wrapped_body};
    let diagnostic = line_start && prev.is_none_or(char::is_whitespace);
    if diagnostic {
        if let Some((path, after)) = windows_diagnostic(text) {
            return Some((path, Some("Path"), after));
        }
    }
    if let Some((uri, after)) = take(text, prev) {
        return Some((uri, Some("Path"), after));
    }
    if let Some((left, right, body)) = wrapped_body(text, prev) {
        let (target, after) = wrapped_target(body, left, right, true)?;
        let target = crate::artifact_uri::markdown_destination(target);
        if let Some(inner) = target.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
            let kind = (visible_uri(&body[1..], Some('<'), false) == Some(inner)).then_some("Path");
            return Some((inner, kind, after));
        }
        return Some((target, None, after));
    }
    if quote(first) {
        // An unterminated quote must not turn a prefix into a match.
        let (token, after) = text[first.len_utf8()..].split_once(first)?;
        let kind = diagnostic_kind(token, followed_by_colon(after));
        return Some((token, kind, after));
    }
    // The generic separator pass consumed an opening CJK quote. Treat
    // only path-led text as a single filename, leaving quoted prose and
    // Markdown to the normal tokenizer. Never fall back to a clipped name.
    if let Some(left @ ('“' | '「' | '『')) = prev {
        let right = crate::artifact_uri::closing_bracket(left)?;
        let head = text.split(separator).next()?;
        let windows = windows_path(head);
        if windows || path_tail(head).is_some() {
            // A Windows directory can end with a backslash before the quote.
            let (token, after) = wrapped_target(text, left, right, !windows)?;
            return Some((token, None, after));
        }
    }
    let (token, after) = text.split_at(word_end(text));
    if diagnostic {
        if let Some(location) = grep_location(token) {
            return Some((location, Some("Path"), &text[location.len() + 1..]));
        }
    }
    let value = unquote(token);
    let kind = diagnostic_kind(value, token.ends_with("):") || followed_by_colon(after));
    Some((value, kind, after))
}

fn followed_by_colon(after: &str) -> bool {
    after.trim_start().starts_with([':', '：'])
}

// A bare dotted call like console.log(1) is ambiguous. Require a diagnostic
// colon for sibling files. Leave absolute paths and URIs to classify.
fn diagnostic_kind(value: &str, colon: bool) -> Option<&'static str> {
    (value.ends_with(')')
        && !value.starts_with(r"\\")
        && !value.contains(['/', ':', '='])
        && (colon || value.contains('\\'))
        && diagnostic_location(value.rsplit('\\').next()?).is_some())
    .then_some("Path")
}

// Compilers often leave Windows paths with spaces unquoted. Only look
// ahead once, at the beginning of a line, up to the diagnostic colon.
fn windows_diagnostic(text: &str) -> Option<(&str, &str)> {
    // Parallel MSBuild jobs prefix each diagnostic with e.g. "12>".
    let text = text
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .strip_prefix('>')
        .map_or(text, str::trim_start);
    if !windows_path(text) {
        return None;
    }
    let rest = text.get(2..)?;
    let (path, after) = text.split_at(2 + rest.find([':', '：'])?);
    let path = path.trim_end();
    // Prefer separate entries when the first word is already a file
    // or a complete location followed by a second diagnostic.
    if let Some((first, _)) = path.split_once(' ') {
        let leaf = first.rsplit(['/', '\\']).next()?;
        if leaf
            .rsplit_once('.')
            .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
        {
            return None;
        }
    }
    if path.contains(['\t', '|', '"', '<', '>', '*', '?'])
        || [" /", " \\", " ./", " .\\", " ../", " ..\\", "\\ ", "/ "]
            .iter()
            .any(|s| path.contains(s))
    {
        return None;
    }
    diagnostic_location(path.rsplit(['/', '\\']).next()?)?;
    Some((path, after.strip_prefix([':', '：'])?))
}

// Consume one complete destination, leaving any adjacent link for the
// next iteration. Balanced parentheses and escaped delimiters are data.
fn wrapped_target(
    body: &str,
    left: char,
    right: char,
    backslash_escapes: bool,
) -> Option<(&str, &str)> {
    let mut depth = 0;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        if !escaped {
            if c == right {
                if depth == 0 {
                    return Some((&body[..i], &body[i + c.len_utf8()..]));
                }
                depth -= 1;
            } else if c == left {
                depth += 1;
            }
        }
        escaped = backslash_escapes && c == '\\' && !escaped;
    }
    None
}

/// Shell quoting is recognized at token boundaries. An apostrophe in
/// "can't open" or in a filename must not swallow the rest of the line.
fn word_end(text: &str) -> usize {
    let mut previous = '\0';
    let mut escaped = false;
    let mut path = false;
    let mut nested = Vec::new();
    for (offset, ch) in text.char_indices() {
        // Only scan a potential label at an unescaped opening bracket.
        // This keeps runs of escaped brackets linear in the input size.
        if offset > 0
            && !escaped
            && matches!(ch, '[' | '(')
            && (text[offset + 1..].starts_with(crate::artifact_uri::PREFIX)
                || (!path
                    && ch == '['
                    && crate::artifact_uri::markdown_body(&text[offset..]).is_some()))
        {
            return offset;
        }
        let in_word = ch == '\'' && !matches!(previous, '=' | ':' | '(' | '[' | '{' | ',');
        // After a directory separator, CJK brackets can be part of the
        // filename. Keep paired delimiters but stop at the outer prose wrapper.
        if path && !ch.is_ascii() && separator(ch) {
            if nested.last() == Some(&ch) {
                nested.pop();
            } else if let Some(close) = crate::artifact_uri::closing_bracket(ch) {
                if text[offset + ch.len_utf8()..].starts_with(crate::artifact_uri::PREFIX) {
                    return offset;
                }
                nested.push(close);
            } else {
                return offset;
            }
        } else if (separator(ch) && !(escaped && ch == ' ' && !windows_path(text)))
            || (quote(ch) && !in_word)
        {
            return offset;
        }
        path |= matches!(ch, '/' | '\\');
        escaped = ch == '\\' && !escaped;
        previous = ch;
    }
    text.len()
}

/// Strip prose and shell punctuation only at the boundary. An internal
/// query, anchor, balanced URL parentheses or IPv6 brackets are data.
fn unquote(token: &str) -> &str {
    let mut value = token.trim_start_matches(['(', '{']);
    if let Some((key, rhs)) = value.split_once('=') {
        if key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            value = rhs;
        }
    }
    value = value.trim_end_matches([',', ';', '}', '!']);
    if !value.ends_with("/..") && !value.ends_with("/.") {
        value = value.trim_end_matches('.');
    }
    if !value.ends_with("::") {
        value = value.strip_suffix(':').unwrap_or(value);
    }
    if value.ends_with(')') {
        let opens = value.matches('(').count();
        let closes = value.matches(')').count();
        let trim = closes
            .saturating_sub(opens)
            .min(value.len() - value.trim_end_matches(')').len());
        value = &value[..value.len() - trim];
    }
    if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        return inner;
    }
    value
}

fn has_invisible_text(text: &str) -> bool {
    text.chars().any(crate::artifact_uri::unsafe_character)
}

/// Let the editor retain one pending selector across input events. The
/// picker keeps all results hidden until the user completes or removes it.
pub(crate) fn bounded_query(query: String) -> String {
    if query.len() <= jterm_core::workflows::MAX_PICKER_QUERY_BYTES
        && query.contains('\u{fe0f}')
        && path_text(&query) != PathText::Unsafe
    {
        query
    } else {
        crate::review_text::bounded_picker_filter(&query)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathText {
    Valid,
    IncompleteKeycap,
    Unsafe,
}

fn unsafe_path_text(text: &str) -> bool {
    path_text(text) != PathText::Valid
}

// A selector in a filename is meaningful only when it changes a visible
// pictograph from one column to two, as in ✈️. Keep isolated, repeated and
// redundant selectors out of copied paths. Never strip bytes to make a match.
fn path_text(text: &str) -> PathText {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let mut previous = None;
    let mut state = PathText::Valid;
    for (at, ch) in text.char_indices() {
        if ch == '\u{fe0f}' {
            let Some((start, head)) = previous else {
                return PathText::Unsafe;
            };
            let keycap = matches!(head, '#' | '*' | '0'..='9');
            let end = if text[at..].starts_with(KEYCAP_SUFFIX) {
                if !keycap {
                    return PathText::Unsafe;
                }
                at + KEYCAP_SUFFIX.len()
            } else if keycap {
                // The insertion point can be in the middle of a query.
                // Keep checking the suffix for unsafe formatting marks.
                if state == PathText::IncompleteKeycap {
                    return PathText::Unsafe;
                }
                state = PathText::IncompleteKeycap;
                previous = None;
                continue;
            } else {
                at + ch.len_utf8()
            };
            let cluster = &text[start..end];
            if UnicodeWidthChar::width(head) != Some(1)
                || cluster.width() != 2
                || !jterm_engine::native_graphemes::prefers_emoji_font(head, Some(cluster), true)
            {
                return PathText::Unsafe;
            }
        } else if crate::artifact_uri::unsafe_character(ch) {
            return PathText::Unsafe;
        }
        previous = Some((at, ch));
    }
    state
}

fn diagnostic_file(name: &str) -> bool {
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !name.contains([':', '?', '='])
        && !has_fragment_marker(name)
        && extension.bytes().any(|b| b.is_ascii_alphabetic())
        && extension
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
}

// rg -n and git grep can attach the match directly to the coordinates.
// Only separate an unquoted, line-leading path with a directory component:
// a dotted hostname and a port are otherwise indistinguishable from a file.
fn grep_location(token: &str) -> Option<&str> {
    let local = if token.as_bytes().get(1) == Some(&b':') && windows_path(token) {
        &token[2..]
    } else {
        token
    };
    let (path, fields) = local.split_once(':')?;
    let (line, body) = fields.split_once(':')?;
    position(line)?;
    let body = match body.split_once(':') {
        Some((column, rest)) if column.bytes().all(|b| b.is_ascii_digit()) => {
            // A bare IPv6 address may start with a plausible column. Never
            // split it into two different, independently copyable values.
            if body.parse::<std::net::Ipv6Addr>().is_ok() {
                return None;
            }
            position(column)?;
            rest
        }
        _ => body,
    };
    let first = *body.as_bytes().first()?;
    // Only accept a digit-led match when the entire payload can stand on
    // its own. Extra coordinates and invalid ports stay ambiguous.
    if (first.is_ascii_digit()
        && body.parse::<std::net::Ipv4Addr>().is_err()
        && body.parse::<std::net::SocketAddrV4>().is_err()
        && !(body.len() == 36 && uuid::Uuid::try_parse(body).is_ok()))
        || matches!(first, b':' | b'+' | b'-')
        || path.starts_with(['(', '[', '{'])
        || (path.starts_with(r"\\") && !windows_path(path))
        || path.contains(['=', '?'])
        || has_fragment_marker(path)
        || !diagnostic_file(path.rsplit_once(['/', '\\'])?.1)
        // Do not turn either side of an inadmissible token into a match.
        || unsafe_path_text(token)
    {
        return None;
    }
    Some(&token[..token.len() - body.len() - 1])
}

// MSVC, Roslyn and tsc print file.ext(line[,column]). Reject malformed
// positions as a whole so filename filters never strip a partial suffix.
fn diagnostic_location(leaf: &str) -> Option<(&str, SourceSpan)> {
    let (name, location) = leaf.strip_suffix(')')?.rsplit_once('(')?;
    if !diagnostic_file(name) {
        return None;
    }
    let (line, column) = match location.split_once(',') {
        Some((line, column)) => (line, Some(position(column)?)),
        None => (location, None),
    };
    Some((name, SourceSpan::point(position(line)?, column)))
}

fn windows_path(value: &str) -> bool {
    if let Some(unc) = value.strip_prefix(r"\\") {
        return unc.split_once('\\').is_some_and(|(host, share)| {
            !host.is_empty()
                && !host.contains(['/', ':', ' ', '\t'])
                && !matches!(host, "?" | ".")
                && !share.is_empty()
                && !share.starts_with('\\')
        });
    }
    matches!(
        value.as_bytes(),
        [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\' | b'/', ..]
    ) && value.as_bytes().get(1..4) != Some(b"://")
}

// Dates and fractions in prose are not path prefixes. A quoted directory
// prefix may end at the slash when the filename starts with a space.
fn path_tail(value: &str) -> Option<&str> {
    let (dir, tail) = value.split_once('/')?;
    (!dir.contains(['=', ':']) && !value.bytes().all(|b| b.is_ascii_digit() || b == b'/'))
        .then_some(tail)
}

// These whitespace-delimited log words lack the punctuation needed
// for paths, URLs or addresses. A hash or UUID can still be surrounded
// by parentheses or prose punctuation. Check its normal spelling before
// skipping it, and leave all oversized words to the regular limit check.
fn skip_log_word(text: &str) -> Option<&str> {
    let mut end = 0;
    let mut decorated = false;
    for byte in text.bytes().take(MAX_VALUE + 1) {
        match byte {
            b' ' | b'\t' => break,
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' => {}
            b'+' | b'#' | b'!' | b';' | b',' | b'(' | b')' | b'{' | b'}' => decorated = true,
            _ => return None,
        }
        end += 1;
    }
    if end == 0 || end > MAX_VALUE {
        return None;
    }
    let word = &text[..end];
    if end >= 7 && identifier(if decorated { unquote(word) } else { word }).is_some() {
        return None;
    }
    Some(&text[end..])
}

fn identifier(value: &str) -> Option<&'static str> {
    if matches!(value.len(), 7..=40 | 64)
        && value.bytes().all(|b| b.is_ascii_hexdigit())
        && (value.len() >= 40 || value.bytes().any(|b| b.is_ascii_alphabetic()))
    {
        return Some("Hash");
    }
    if value.len() == 36 && uuid::Uuid::try_parse(value).is_ok() {
        return Some("UUID");
    }
    None
}

fn classify(value: &str) -> Option<&'static str> {
    // Device namespaces are not UNC file shares.
    if value.starts_with(r"\\.\") || value.starts_with(r"\\?\") {
        return None;
    }
    // Only the bounded URI parser above can admit an artifact. A broken
    // wrapper or invalid escape must never fall back to a shorter token.
    if value.starts_with(crate::artifact_uri::PREFIX) {
        return None;
    }
    if let Some((scheme, rest)) = value.split_once("://") {
        return (!rest.is_empty()
            && !value.contains(' ')
            && (!rest.starts_with('/') || scheme.eq_ignore_ascii_case("file"))
            && scheme_bit(scheme).is_some())
        .then_some("URL");
    }
    if let Some(kind) = identifier(value) {
        return Some(kind);
    }
    if (value.contains('.') || value.contains(':'))
        && (value.parse::<IpAddr>().is_ok()
            || value.parse::<SocketAddr>().is_ok()
            || value.split_once(':').is_some_and(|(host, port)| {
                host.eq_ignore_ascii_case("localhost") && port_number(port).is_some()
            }))
    {
        return Some("Address");
    }
    // Markdown source links often omit the directory for sibling files.
    // Keep the complete line anchor, without treating a bare #L42 as a path.
    if let Some((name, range)) = value.split_once('#') {
        if std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| !ext.is_empty())
            && !name.contains([':', '=', '#'])
            && name.parse::<IpAddr>().is_err()
            && SourceSpan::anchor(range).is_some()
        {
            return Some("Path");
        }
    }
    let base = value
        .rsplit_once(':')
        .filter(|(_, suffix)| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()));
    if base.is_some_and(|(path, _)| path.parse::<IpAddr>().is_ok()) {
        // An invalid port on an IP cannot be a source file line number.
        return None;
    }
    if base.is_some_and(|(path, _)| path.contains('.') && !path.starts_with(':'))
        || path_tail(value).is_some_and(|name| !name.is_empty())
        || windows_path(value)
    {
        return Some("Path");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_filters_use_the_outer_url_and_combine_with_endpoint_filters() {
        let values = [
            "HTTPS://Api.Example.com:443/ssh://mirror.test/a.rs",
            "ssh://git@api.example.com:22/src/main.rs",
            "git+ssh://api.example.com:22/repo",
            "file:///work/report.md",
            "http://other.test/?next=https://api.example.com:443",
            "localhost:443",
            "api.example.com:443",
            "sandbox:/mnt/data/report.md",
            "./scheme:https",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(&values.join(" "));
        assert_eq!(picker.copy_all(), Some(values.join("\n")));
        for (query, indices) in [
            ("SCHEME:Https,SSH", &[0, 1][..]),
            ("协议：https、git+ssh host:*.example.com port:22", &[2]),
            ("scheme:ssh，git+ssh -协议：git+ssh", &[1]),
            ("scheme:https,http scheme:http", &[4]),
            ("scheme:file ext:md", &[3]),
            ("-scheme:file", &[0, 1, 2, 4, 5, 6, 7, 8]),
            ("type:url -scheme:file,http,https", &[1, 2]),
            ("scheme:https host:api.example.com port:443", &[0]),
            ("type:path scheme:https", &[]),
            ("-scheme:http type:address", &[5]),
            ("「scheme:https」", &[8]),
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            let hits: Vec<_> = indices.iter().map(|&i| values[i]).collect();
            assert_eq!(
                picker.copy_all(),
                (!hits.is_empty()).then(|| hits.join("\n")),
                "{query}"
            );
            assert_eq!(
                picker.copy_json(),
                (!hits.is_empty()).then(|| serde_json::to_string(&hits).unwrap()),
                "{query}"
            );
        }
    }

    #[test]
    fn bad_scheme_groups_disable_copy_until_repaired() {
        let mut picker = QuickSelect::new();
        picker.scan("https://example.com ./file");
        for invalid in [
            "scheme:",
            "scheme:https,",
            "scheme:https://",
            "scheme:https,,ws",
            "协议：、ftp",
            "-scheme:*",
            "-scheme:sandbox",
            "-协议：file，git+",
            "-scheme:ssh,https\u{202e}",
            "type:path type:url -scheme:https,unknown",
        ] {
            picker.filter(invalid);
            assert_eq!(picker.filter_error(), Some("Invalid scheme"), "{invalid}");
            assert!(picker.filter_hint().unwrap().contains("scheme:"));
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_all(), None);
            assert_eq!(picker.copy_json(), None);
        }
        picker.filter("-scheme:https");
        assert_eq!(picker.copy_all().as_deref(), Some("./file"));
    }

    #[test]
    fn host_filters_use_only_authorities_and_preserve_original_values() {
        let values = [
            "https://EXAMPLE.com:443/src/Main.rs#L9",
            "ssh://git@dev.example.com/src/file.rs",
            "https://api.dev.example.com:443?q=example.com",
            "https://example.com@other.test/example.com?to=dev.example.com",
            "https://notexample.com#example.com",
            "https://example.com.test",
            "https://主机.测试./",
            "192.0.2.1:443",
            "http://192.0.2.1/",
            "localhost:3000",
            "[2001:db8::1]:80",
            "https://[2001:DB8::1]:443/x",
            "./example.com",
            "file:///example.com",
            "./host:dev.example.com",
            r"https://other.test\@example.com",
            "https://other.test?email=user@example.com",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(&values.join(" "));
        assert_eq!(picker.copy_all(), Some(values.join("\n")));
        for (query, indices) in [
            ("HoSt:Example.COM", &[0][..]),
            ("host:*.example.com", &[1, 2]),
            ("host:*.example.com:443", &[2]),
            ("-host:*.dev.example.com host:*.example.com", &[1]),
            ("主机：EXAMPLE.COM、*.example.com dir:src ext:rs", &[0, 1]),
            ("host:example.com:443 line:9", &[0]),
            ("host:example.com:80", &[]),
            ("host:other.test", &[3, 15, 16]),
            ("主机：主机.测试", &[6]),
            ("host:192.0.2.1", &[7, 8]),
            ("host:192.0.2.1:443", &[7]),
            ("type:address -主机：192.0.2.1，localhost:3000", &[10]),
            ("host:2001:db8::1", &[10, 11]),
            ("host:[2001:0db8::1]:443", &[11]),
            ("「host:dev.example.com」", &[14]),
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            let hits: Vec<_> = indices.iter().map(|&i| values[i]).collect();
            assert_eq!(
                picker.copy_all(),
                (!hits.is_empty()).then(|| hits.join("\n")),
                "{query}"
            );
            assert_eq!(
                picker.copy_json(),
                (!hits.is_empty()).then(|| serde_json::to_string(&hits).unwrap()),
                "{query}"
            );
        }
    }

    #[test]
    fn invalid_host_exclusions_disable_all_copy_actions() {
        let mut picker = QuickSelect::new();
        picker.scan("https://example.com ./local");
        for invalid in [
            "",
            "a,",
            "a、",
            "*.192.0.2.1",
            "*",
            "*example.com",
            "x.*.test",
            ".test",
            "a..b",
            "-host",
            "name-",
            "https://example.com",
            "user@example.com",
            "a/path",
            "a?b",
            "a#b",
            "a:65536",
            "host:-1",
            "host:+2",
            "host:",
            "a:4:2",
            "127.0.0.999",
            "[::1",
            "[::1]:65536",
            "[host]",
            "a\\b",
            "a\u{fffd}",
            "a\u{202e}",
            "a\u{034f}",
        ] {
            let query = format!("-主机：example.com,{invalid}");
            picker.filter(&query);
            assert_eq!(picker.filter_error(), Some("Invalid host"), "{query}");
            assert!(picker.filter_hint().unwrap().contains("host:"));
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_all(), None);
            assert_eq!(picker.copy_json(), None);
        }
        picker.filter("-host:example.com");
        assert_eq!(picker.copy_all().as_deref(), Some("./local"));
    }

    #[test]
    fn localhost_ports_preserve_case_and_require_decimal_digits() {
        let mut picker = QuickSelect::new();
        picker.scan("LOCALHOST:8080 Localhost:443 localhost:+8080 localhost:65536");
        picker.filter("type:address host:localhost port:443,8080");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("LOCALHOST:8080\nLocalhost:443")
        );
        assert_eq!(classify("localhost:+8080"), None);
        assert_eq!(classify("LOCALHOST:65536"), None);
    }

    #[test]
    fn port_groups_select_only_explicit_authority_ports() {
        let values = [
            "https://example.com",
            "https://user:443@example.com:8000/src/main.rs#L443",
            "ssh://example.org:8090/a",
            "http://example.org:8091/",
            "https://[::1]:443/",
            "[2001:db8::1]:65535",
            "localhost:0",
            "192.0.2.3:443",
            "https://user:443@example.com/src/file.rs:443?port=443#L443",
            "./file.rs:443",
            "2001:db8::443",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(&values.join(" "));
        for (query, indices) in [
            ("PORT:443,8000-8090", &[1, 2, 4, 7][..]),
            ("端口：0、08000，65535", &[1, 5, 6]),
            ("port:0-65535 -端口：8000-8090", &[3, 4, 5, 6, 7]),
            ("-port:0-65535", &[0, 8, 9, 10]),
            ("port:443 type:address", &[7]),
            ("port:8000-8091 port:8090-8090", &[2]),
            ("port:8000 line:443 ext:rs host:example.com", &[1]),
            ("port:443 host:example.com", &[]),
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            let hits: Vec<_> = indices.iter().map(|&i| values[i]).collect();
            assert_eq!(
                picker.copy_all(),
                (!hits.is_empty()).then(|| hits.join("\n")),
                "{query}"
            );
        }
    }

    #[test]
    fn bare_dns_ports_need_a_matching_host_to_disambiguate_file_lines() {
        let mut picker = QuickSelect::new();
        picker.scan("api.Example.com:443 File.rs:42 ./api.example.com:443 api.example.com:443:5");
        for query in [
            "host:api.example.com",
            "host:*.example.com port:443",
            "port:400-500 主机：API.example.com:443",
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all().as_deref(), Some("api.Example.com:443"));
        }
        for query in [
            "port:42,443",
            "port:42 -host:example.com",
            "host:api.example.com -port:443",
            "host:*.example.com -host:api.example.com",
            "host:api.example.com:80",
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all(), None, "{query}");
        }
        picker.filter("type:path line:42 ext:rs");
        assert_eq!(picker.copy_all().as_deref(), Some("File.rs:42"));
        picker.filter("-host:*.example.com line:443");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("./api.example.com:443\napi.example.com:443:5")
        );
    }

    #[test]
    fn malformed_port_filters_disable_copy_until_corrected() {
        let mut picker = QuickSelect::new();
        picker.scan("localhost:8080 ./file");
        for invalid in [
            "port:",
            "port:0-",
            "port:-3",
            "port:+3",
            "port:3--4",
            "port:2-1",
            "-port:7,8,",
            "-port:1-2-3",
            "-port:,80",
            "-端口：4，、5",
            "-port:65536",
            "-port:0-65536",
            "-port:３",
            "-port:0x7",
            "-port:80/tcp",
            "-port:1-+2",
            "type:path type:url -port:invalid",
        ] {
            picker.filter(invalid);
            assert_eq!(picker.filter_error(), Some("Invalid port"), "{invalid}");
            assert!(picker.filter_hint().unwrap().contains("port:"));
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_all(), None);
            assert_eq!(picker.copy_json(), None);
        }
        picker.filter("port:8080");
        assert_eq!(picker.copy_json().as_deref(), Some(r#"["localhost:8080"]"#));
    }

    #[test]
    fn source_filters_distinguish_older_output_and_keep_the_displayed_duplicate() {
        let mut picker = QuickSelect::new();
        picker.scan("./now.rs:42 ./shared.rs:42");
        picker.scan_archive(
            "./shared.rs:42 ./old.rs:42 https://example.test/a",
            std::iter::empty(),
        );
        picker.scan_archive("./old.rs:42 ./other.txt", std::iter::empty());
        let visible = "./now.rs:42\n./shared.rs:42";
        let older = "./old.rs:42\nhttps://example.test/a\n./other.txt";
        let all = format!("{visible}\n{older}");
        for query in [
            "source:grid",
            "SOURCE:SCREEN",
            "来源：屏幕",
            "来源:网格",
            "-source:history",
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all().as_deref(), Some(visible), "{query}");
            assert_eq!(picker.copy_row(2), None);
        }
        for query in [
            "来源：历史",
            "source:history",
            "-来源:屏幕",
            "source:grid、history -source:grid",
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all().as_deref(), Some(older), "{query}");
            assert_eq!(picker.copy_row(1), None);
            let (_, item) = picker.results().next().unwrap();
            assert_eq!(item.hint(0), "Alt+1  ·  Path  ·  History");
            assert_eq!(item.hint(9), "Path  ·  History");
        }
        picker.filter("来源：历史，屏幕");
        assert_eq!(picker.copy_all().as_deref(), Some(all.as_str()));
        picker.filter("source:history type:path line:42");
        assert_eq!(picker.copy_json().as_deref(), Some(r#"["./old.rs:42"]"#));
        picker.filter("source:grid source:history");
        assert_eq!(picker.len(), 0);
        assert!(picker.filter_error().is_none());
    }

    #[test]
    fn source_filter_never_expands_a_snapshot_or_revives_concealed_output() {
        let mut picker = QuickSelect::new();
        picker.scan("./visible");
        picker.scan_archive("./hidden ./other", std::iter::once(2..7));
        picker.filter("source:history");
        assert_eq!(picker.copy_at(0), None);
        picker.filter("source:grid");
        assert_eq!(picker.copy_at(0).as_deref(), Some("./visible"));
        for query in [
            "source:",
            "-source:history,",
            "来源：空",
            "source:grid -来源：屏幕、未知",
            "source:grid source:history -source:xx",
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), Some("Invalid source"), "{query}");
            assert_eq!(picker.copy_all(), None);
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_json(), None);
        }
        picker.filter("type:path -source:history");
        assert_eq!(picker.copy_at(0).as_deref(), Some("./visible"));
        picker.filter(r#""source:grid""#);
        assert_eq!(picker.filter_error(), None);
        assert_eq!(picker.len(), 0);
    }

    #[test]
    fn unavailable_snapshot_never_enables_copy_after_a_query_edit() {
        let mut picker = QuickSelect::unavailable();
        for query in ["", "line:1", "line:", "/tmp"] {
            picker.filter(query);
            assert_eq!(picker.status(), "Snapshot unavailable");
            assert!(picker.filter_hint().unwrap().contains("F5"));
            picker.mark_visible();
            picker.invert_visible();
            picker.clear_visible_marks();
            assert!(!picker.toggle_mark(0));
            assert!(!picker.mark_range(0));
            assert_eq!(picker.mark_anchor(), None);
            assert_eq!(picker.marked_count(), 0);
            assert_eq!(picker.copy_marked(), None);
            assert_eq!(picker.copy_marked_json(), None);
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_all(), None);
            assert_eq!(picker.copy_json(), None);
        }
    }

    #[test]
    fn marked_copy_uses_visible_originals_in_display_order_across_filters() {
        let mut picker = QuickSelect::new();
        picker.scan(r#"“C:\My Files\工具.RS” ./skip.txt ./lib.rs:12:4"#);
        picker.scan_archive("./lib.rs:12:4 ./old.rs", std::iter::empty());
        picker.scan_archive("./secret.rs ./other.rs", std::iter::once(2..8));
        assert_eq!(picker.len(), 4);
        let all = picker.copy_all();
        let json = picker.copy_json();

        // Mark the oldest first. A repeated value has a single stable ID.
        picker.filter("来源：历史");
        let (old, _) = picker.results().next().unwrap();
        assert_eq!(old, 3);
        assert!(picker.toggle_mark(old));
        assert!(!picker.toggle_mark(0));
        assert_eq!(picker.copy_marked().as_deref(), Some("./old.rs"));

        picker.filter("source:grid ext:rs");
        assert!(picker.is_marked(old));
        assert!(!picker.toggle_mark(old));
        assert_eq!(picker.visible_marked_count(), 0);
        assert_eq!(picker.copy_marked(), None);
        assert_eq!(picker.copy_marked_json(), None);
        picker.mark_visible();
        picker.mark_visible();
        assert_eq!(picker.marked_count(), 3);
        assert_eq!(picker.visible_marked_count(), 2);
        assert_eq!(
            picker.copy_marked_json().as_deref(),
            Some(r#"["C:\\My Files\\工具.RS","./lib.rs:12:4"]"#)
        );

        picker.filter("");
        assert_eq!(
            picker.copy_marked().as_deref(),
            Some("C:\\My Files\\工具.RS\n./lib.rs:12:4\n./old.rs")
        );
        assert_eq!(picker.copy_all(), all);
        assert_eq!(picker.copy_json(), json);
        assert_eq!(picker.copy_row(1).as_deref(), Some("./skip.txt"));
        assert!(picker.toggle_mark(2));
        assert!(!picker.is_marked(2));
        assert_eq!(picker.visible_marked_count(), 2);
        picker.filter("source:history");
        picker.clear_marks();
        picker.filter("");
        assert_eq!(picker.marked_count(), 0);
        assert_eq!(picker.copy_marked(), None);
        assert_eq!(picker.copy_marked_json(), None);
    }

    #[test]
    fn ranges_apply_the_anchors_state_in_both_directions_across_visible_rows() {
        let mut picker = QuickSelect::new();
        picker.scan("./a.rs ./hidden.txt ./b.rs ./skip.txt ./c.rs ./d.rs");
        assert!(picker.toggle_mark(1));
        picker.filter("ext:rs");
        assert_eq!(picker.mark_anchor(), None);

        // A range without an anchor toggles just its target. The snapshot
        // ID here differs from the target's position in the filtered list.
        assert!(picker.mark_range(2));
        assert_eq!(picker.mark_anchor(), Some(2));
        assert_eq!(picker.copy_marked().as_deref(), Some("./b.rs"));
        for id in [1, 3, MAX_ITEMS, usize::MAX] {
            assert!(!picker.toggle_mark(id));
            assert!(!picker.mark_range(id));
            assert_eq!(picker.mark_anchor(), Some(2));
        }
        assert!(picker.mark_range(5));
        assert!(picker.mark_range(5));
        assert!(picker.mark_range(2));
        assert_eq!(picker.mark_anchor(), Some(2));
        assert_eq!(picker.visible_marked_count(), 3);
        assert!(picker.mark_range(0));
        assert_eq!(picker.mark_anchor(), Some(2));
        assert_eq!(
            picker.copy_marked_json().as_deref(),
            Some(r#"["./a.rs","./b.rs","./c.rs","./d.rs"]"#)
        );
        assert!(picker.is_marked(1));
        assert!(!picker.is_marked(3));

        assert!(picker.toggle_mark(4));
        assert!(!picker.is_marked(4));
        assert!(picker.mark_range(0));
        assert_eq!(picker.mark_anchor(), Some(4));
        assert_eq!(picker.copy_marked().as_deref(), Some("./d.rs"));
        assert!(picker.mark_range(5));
        assert_eq!(picker.copy_marked(), None);
        assert_eq!(picker.marked_count(), 1);
        picker.filter("");
        assert_eq!(picker.copy_marked().as_deref(), Some("./hidden.txt"));
    }

    #[test]
    fn identical_filter_keeps_the_anchor_but_a_real_edit_always_restarts_the_range() {
        let mut picker = QuickSelect::new();
        picker.scan("./a.rs ./b.rs ./c.rs");
        assert!(picker.toggle_mark(0));
        picker.filter("");
        assert_eq!(picker.mark_anchor(), Some(0));
        picker.filter("后缀：rs");
        assert_eq!(picker.mark_anchor(), None);
        assert!(picker.mark_range(2));
        assert_eq!(picker.marked_count(), 2);
        picker.filter("后缀：rs");
        assert_eq!(picker.mark_anchor(), Some(2));
        assert!(picker.mark_range(0));
        assert_eq!(picker.marked_count(), 3);

        // Even when every ID is still visible, the new range must not
        // inherit an old anchor. The fallback can uncheck a marked item.
        picker.filter("后缀：RS");
        assert_eq!(picker.mark_anchor(), None);
        assert!(picker.mark_range(0));
        picker.filter("后缀：RS");
        assert_eq!(picker.mark_anchor(), Some(0));
        assert_eq!(picker.marked_count(), 2);
        assert!(picker.mark_range(2));
        assert_eq!(picker.marked_count(), 0);
    }

    #[test]
    fn visible_bulk_edits_spare_hidden_marks_and_reset_even_an_unchanged_anchor() {
        let mut picker = QuickSelect::new();
        picker.scan("./keep.md ./a.rs ./b.rs ./c.rs ./skip.md");
        assert!(picker.toggle_mark(0));
        picker.filter("ext:rs");
        assert!(picker.toggle_mark(1));
        assert!(picker.mark_range(2));
        picker.invert_visible();
        assert_eq!(picker.mark_anchor(), None);
        assert_eq!(picker.marked_count(), 2);
        assert_eq!(picker.copy_marked().as_deref(), Some("./c.rs"));
        assert!(picker.mark_range(1));
        assert_eq!(picker.visible_marked_count(), 2);
        picker.clear_visible_marks();
        assert_eq!(picker.mark_anchor(), None);
        assert_eq!(picker.marked_count(), 1);
        assert_eq!(picker.copy_marked_json(), None);
        assert!(picker.is_marked(0));
        assert!(!picker.is_marked(4));

        picker.mark_visible();
        assert!(picker.toggle_mark(1));
        assert!(picker.toggle_mark(1));
        let key = picker.mark_key();
        picker.mark_visible();
        assert_eq!(picker.mark_key(), key);
        assert_eq!(picker.mark_anchor(), None);
        assert!(picker.toggle_mark(3));
        picker.clear_marks();
        assert_eq!(picker.mark_anchor(), None);
        assert_eq!(picker.marked_count(), 0);
    }

    #[test]
    fn mark_key_distinguishes_equal_counts_without_changing_on_filter_edits() {
        let mut picker = QuickSelect::new();
        picker.scan("./one ./two");
        let empty = picker.mark_key();
        assert!(picker.toggle_mark(0));
        let first = picker.mark_key();
        assert_ne!(first, empty);
        picker.filter("two");
        assert_eq!(picker.mark_key(), first);
        picker.clear_marks();
        assert_eq!(picker.mark_key(), empty);
        assert!(picker.toggle_mark(1));
        assert_eq!(picker.marked_count(), 1);
        assert_ne!(picker.mark_key(), first);
    }

    #[test]
    fn invalid_and_empty_filters_never_widen_the_marked_set() {
        let mut picker = QuickSelect::new();
        picker.scan("./first ./second");
        assert!(picker.toggle_mark(1));
        for query in ["-source:typo", "name:?", "“unfinished", "�", "type:uuid"] {
            picker.filter(query);
            assert_eq!(picker.len(), 0, "{query}");
            assert_eq!(picker.mark_anchor(), None);
            assert!(!picker.mark_range(0));
            assert!(!picker.mark_range(1));
            picker.invert_visible();
            picker.clear_visible_marks();
            picker.mark_visible();
            assert!(!picker.toggle_mark(0));
            assert!(!picker.toggle_mark(1));
            assert_eq!(picker.marked_count(), 1);
            assert_eq!(picker.visible_marked_count(), 0);
            assert_eq!(picker.copy_marked(), None, "{query}");
            assert_eq!(picker.copy_marked_json(), None, "{query}");
        }
        picker.filter("type:path");
        assert_eq!(picker.copy_marked().as_deref(), Some("./second"));
        assert_eq!(
            picker.copy_marked_json().as_deref(),
            Some(r#"["./second"]"#)
        );
        // Reusing the same IDs in a fresh snapshot cannot transfer marks.
        let mut fresh = QuickSelect::new();
        fresh.scan("./second ./first");
        assert_eq!(fresh.mark_anchor(), None);
        assert_eq!(fresh.marked_count(), 0);
        assert_eq!(fresh.copy_marked(), None);
        assert_eq!(fresh.copy_marked_json(), None);
    }

    #[test]
    fn line_filters_overlap_real_source_spans_and_copy_exact_values() {
        let values = [
            "src/İtem.RS:12:4",
            "README.md#L7-L12",
            "Program.cs(8,3)",
            r"C:\My Files\主程序.cs(21)",
            "https://host:12/src/Main.rs?x=3#L20-L30",
            "sandbox:/mnt/data/table.csv#L5",
            "127.0.0.1:12",
            "./test.rs",
            "./src/main.rs:0007",
            "./last.rs:4294967295:1",
            "./line:word",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(r#"src/İtem.RS:12:4 README.md#L7-L12 Program.cs(8,3): error "C:\My Files\主程序.cs(21)" https://host:12/src/Main.rs?x=3#L20-L30 sandbox:/mnt/data/table.csv#L5 127.0.0.1:12 ./test.rs ./src/main.rs:0007 ./last.rs:4294967295:1 ./line:word"#);
        assert_eq!(picker.copy_all(), Some(values.join("\n")));
        for (query, indices) in [
            ("LiNe:12", &[0, 1][..]),
            ("行号：8", &[1, 2]),
            ("line:4-7,21 -类型：网址", &[1, 3, 5, 8]),
            ("行号：5、8-12，30 -line:10", &[0, 2, 4, 5]),
            ("line:20-25 line:28-31 ext:rs", &[4]),
            ("line:12 name:i\u{307}tem.rs", &[0]),
            ("type:path name:*.rs -行号：7-12", &[7, 9]),
            ("-line:1-4294967295", &[6, 7, 10]),
            ("line:4294967295", &[9]),
            ("line:007 ext:RS", &[8]),
            ("「line:word」", &[10]),
            ("line:3", &[]), // A column, port or query parameter is not a line.
            ("line:4", &[]),
            ("line:12 -line:12", &[]),
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            let hits: Vec<_> = indices.iter().map(|&i| values[i]).collect();
            assert_eq!(
                picker.copy_all(),
                (!hits.is_empty()).then(|| hits.join("\n")),
                "{query}"
            );
            assert_eq!(
                picker.copy_json(),
                (!hits.is_empty()).then(|| serde_json::to_string(&hits).unwrap()),
                "{query}"
            );
        }
    }

    #[test]
    fn column_filters_use_explicit_positions_and_preserve_the_clipboard() {
        let values = [
            "src/İtem.RS:12:004",
            "Program.cs(8,3)",
            r"C:\My Files\主程序.cs(21)",
            "README.md#L7C2",
            "https://host:4/src/Main.rs?x=3#L7C2-L7C5",
            "sandbox:/mnt/data/table.csv#L5C4",
            "./src/main.rs:7",
            "./last.rs:1:4294967295",
            "./col:word",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(r#"src/İtem.RS:12:004 Program.cs(8,3): error "C:\My Files\主程序.cs(21)" README.md#L7C2 https://host:4/src/Main.rs?x=3#L7C2-L7C5 sandbox:/mnt/data/table.csv#L5C4 ./src/main.rs:7 ./last.rs:1:4294967295 ./col:word"#);
        assert_eq!(picker.copy_all(), Some(values.join("\n")));
        for (query, indices) in [
            ("CoL:04", &[0, 4, 5][..]),
            ("列号：3、5，7-10", &[1, 4]),
            ("column:1-3,4 -列：3", &[0, 3, 5]),
            ("col:3 col:5", &[4]),
            ("ext:rs col:4 name:i\u{307}tem.rs", &[0]),
            ("dir:src line:7 col:2", &[4]),
            ("行号：8 列：3", &[1]),
            ("-col:1-4294967295", &[2, 6, 8]),
            ("col:4294967295", &[7]),
            ("col:1", &[]),
            ("col:7", &[]),
            ("「col:word」", &[8]),
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            let hits: Vec<_> = indices.iter().map(|&i| values[i]).collect();
            assert_eq!(
                picker.copy_all(),
                (!hits.is_empty()).then(|| hits.join("\n")),
                "{query}"
            );
            assert_eq!(
                picker.copy_json(),
                (!hits.is_empty()).then(|| serde_json::to_string(&hits).unwrap()),
                "{query}"
            );
        }
        picker.scan("src/next.rs:9:5:let x = 1;");
        picker.filter("line:9 col:5");
        assert_eq!(picker.copy_at(0).as_deref(), Some("src/next.rs:9:5"));
    }

    #[test]
    fn column_and_line_intersections_respect_multiline_span_edges() {
        let mut picker = QuickSelect::new();
        picker.scan("a.rs#L7C8-L9C3 b.rs#L7C8-L8C3 c.rs#L7-L9 ./d.rs#L4294967294C5-L4294967295C1");
        for (query, expected) in [
            ("line:7 col:7", None),
            ("line:7 col:8", Some("a.rs#L7C8-L9C3\nb.rs#L7C8-L8C3")),
            (
                "line:7 -col:1-7",
                Some("a.rs#L7C8-L9C3\nb.rs#L7C8-L8C3\nc.rs#L7-L9"),
            ),
            ("line:8 col:4-7", Some("a.rs#L7C8-L9C3")),
            ("line:8 col:4294967295", Some("a.rs#L7C8-L9C3")),
            ("line:9 col:3", Some("a.rs#L7C8-L9C3")),
            ("line:9 col:4", None),
            ("line:7,9 col:4-7", None),
            (
                "line:7 col:8 -col:3 -col:6",
                Some("a.rs#L7C8-L9C3\nb.rs#L7C8-L8C3"),
            ),
            ("line:9 col:3 -col:8 -col:6", Some("a.rs#L7C8-L9C3")),
            ("line:7-9 col:4-7", Some("a.rs#L7C8-L9C3")),
            ("line:4294967294 col:1-4", None),
            (
                "line:4294967295 col:1",
                Some("./d.rs#L4294967294C5-L4294967295C1"),
            ),
            ("line:4294967295 col:2", None),
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all().as_deref(), expected, "{query}");
        }
    }

    #[test]
    fn columns_never_come_from_ports_missing_or_malformed_coordinates() {
        let mut picker = QuickSelect::new();
        picker.scan(concat!(
            "127.0.0.1:7 127.0.0.1:2:7 [::1]:7 example.test:7 ./file.rs:7 File.cs(7): ",
            "https://host:7 https://host#L2C7 https://host/?col=7#L2C7 https://host/file:2:7 ",
            "https://host/file?col=7 https://host/file#L2-L7 ./bad.rs#L2C7-L2C6 ",
            "./bad.rs#L2C0 ./bad.rs#L2C7-L1C9 ./bad.rs#L2C7-L3 ./bad.rs#L2-L3C7 ",
            "./bad.rs#L2C4294967296 ./bad.rs#L0C7 ./bad.rs#L2C7#L3C7 ",
            "./x.rs:0:7 ./x.rs:1:0 ./x.rs:1:7:3 ./x.rs:1:+7 ./x.rs:1:4294967296 ",
            "./x.cs(1,2,7) ./x.cs(1,) ./x.cs(,7) ./x.cs(1,0) ./x.cs(0,7) ./ok.rs:1:7"
        ));
        picker.filter("col:1-4294967295");
        assert_eq!(picker.copy_all().as_deref(), Some("./ok.rs:1:7"));
    }

    #[test]
    fn invalid_column_filters_block_all_copy_routes_and_recover() {
        let mut picker = QuickSelect::new();
        picker.scan("./first.rs:1:2 ./last.rs:2:3");
        for bad in [
            "col:",
            "-列：",
            "column:0",
            "col:+2",
            "col:1-0",
            "-col:3-1",
            "col:1-2-3",
            "col:1-",
            "col:-1",
            "-列号：1、、3",
            "col:1:2",
            "col:３",
            "col:4294967296",
            "type:url type:path -col:2,",
        ] {
            picker.filter(bad);
            assert_eq!(picker.filter_error(), Some("Invalid column"), "{bad}");
            assert!(picker.filter_hint().unwrap().contains("col:"));
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_json(), None);
            assert_eq!(picker.copy_all(), None);
        }
        picker.filter("col:3");
        assert_eq!(picker.filter_error(), None);
        assert_eq!(picker.copy_row(0), None);
        assert_eq!(picker.copy_at(0).as_deref(), Some("./last.rs:2:3"));
    }

    #[test]
    fn invalid_line_filters_block_every_copy_route_and_recover() {
        let mut picker = QuickSelect::new();
        picker.scan("./main.rs:7 ./other.rs:8");
        for bad in [
            "line:",
            "-行号：",
            "line:-5",
            "line:7-",
            "line:8-7",
            "line:0",
            "line:1-0",
            "line:+7",
            "line:1-+7",
            "-line:7,",
            "行号：7、、8",
            "-line:7-8-9",
            "line:7:2",
            "line:4294967296",
            "line:1-4294967296",
            "line:７",
            "type:url type:path -line:bad",
        ] {
            picker.filter(bad);
            assert_eq!(picker.filter_error(), Some("Invalid line"), "{bad}");
            assert!(picker.filter_hint().unwrap().contains("line:"));
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_json(), None);
            assert_eq!(picker.copy_all(), None);
        }
        picker.filter("line:8");
        assert_eq!(picker.filter_error(), None);
        assert_eq!(picker.copy_row(0), None);
        assert_eq!(picker.copy_at(0).as_deref(), Some("./other.rs:8"));
    }

    #[test]
    fn malformed_locations_and_unrelated_url_numbers_do_not_supply_lines() {
        let mut picker = QuickSelect::new();
        picker.scan(concat!(
            "./x.rs:0 ./x.rs:4:0 ./x.rs:0:5 ./x.rs:4:5:6 ./x.rs::5 ./x.rs:+4:5 ",
            "./x.rs:4294967296:5 ./x.rs:4:4294967296 ./x.rs#L0 ./x.rs#L7-L5 ",
            "./x.rs#L4294967296 ./x.rs#L8-L9-L10 ./x.rs#file:7 ./dir/:7 ",
            "./x.cs(0,7) ./x.cs(7,0) ./x.cs(1,2,3) https://host:7 https://host#L7 ",
            "https://host/?x=other.rs#L7 https://host/src.rs:7 https://host/a#page=7 ",
            "https://host/a?line=7 https://host/a#L1-L5?x=7 https://host/a#ref#L7 ",
            "sandbox:/mnt/data/table.csv#page=7 ./ok.rs:7:1",
        ));
        picker.filter("line:1-4294967295");
        assert_eq!(picker.copy_all().as_deref(), Some("./ok.rs:7:1"));
        picker.filter("name:x.rs ext:rs");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("./x.rs:0\n./x.rs:4:0\n./x.rs:0:5\n./x.rs:4294967296:5\n./x.rs:4:4294967296")
        );
    }

    #[test]
    fn plain_log_words_preserve_identifiers_and_the_snapshot_limit() {
        let hash = "1".repeat(40);
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let text = format!(
            "build_tag warning -n 01234567 (abcdef0),\t{{{uuid}}} {hash}; abcdef0 ./ok {}",
            "x".repeat(MAX_VALUE + 1)
        );
        let mut picker = QuickSelect::new();
        picker.scan(&text);
        assert_eq!(
            picker.copy_all(),
            Some(format!("abcdef0\n{uuid}\n{hash}\n./ok"))
        );
        assert!(picker.limited);
    }

    #[test]
    fn ambiguous_coordinates_and_invalid_addresses_never_imply_a_column() {
        for token in [
            "src/log.ini:8:2001:db8::1",
            "src/log.ini:8:1:2:3:4:5:6:7:8",
            "src/log.ini:8:127.0.0.1:65536",
            "src/log.ini:8:0:127.0.0.1",
            "src/log.ini:8:3:127.0.0.256",
            "src/log.ini:8:3:1:2",
            "src/log.ini:8:1234567890123456789012345678901234567890",
        ] {
            assert_eq!(grep_location(token), None, "{token}");
        }
    }

    #[test]
    fn grep_lines_keep_the_location_and_scan_the_result_separately() {
        let cases = [
            (
                "src/库/reader_test.rs:25:let path = \"./a\";",
                "src/库/reader_test.rs:25\n./a",
            ),
            ("  ./src/lib.rs:32:9:fn helper() {}", "./src/lib.rs:32:9"),
            (
                "./src/lib.rs:41:https://example.test/x",
                "./src/lib.rs:41\nhttps://example.test/x",
            ),
            ("src/读取.rs:6:提示：完成", "src/读取.rs:6"),
            ("src/log.ini:8:127.0.0.1", "src/log.ini:8\n127.0.0.1"),
            (
                "src/log.ini:8:127.0.0.1:8000",
                "src/log.ini:8\n127.0.0.1:8000",
            ),
            (
                "src/log.ini:8:3:127.0.0.1:80",
                "src/log.ini:8:3\n127.0.0.1:80",
            ),
            (
                "src/list.txt:9:4:16fd2706-8baf-433b-82eb-8c7fada847da",
                "src/list.txt:9:4\n16fd2706-8baf-433b-82eb-8c7fada847da",
            ),
            (r"C:\src\mod.cpp:18:4:error: failed", r"C:\src\mod.cpp:18:4"),
            (
                "src/test.ts:14:./docs/ref.md#L1",
                "src/test.ts:14\n./docs/ref.md#L1",
            ),
        ];
        for (row, expected) in cases {
            let mut picker = QuickSelect::new();
            picker.scan(row);
            assert_eq!(picker.copy_all().as_deref(), Some(expected), "{row}");
            picker.filter("line:5-41 type:path");
            assert_eq!(
                picker.copy_all().as_deref(),
                expected.lines().next(),
                "{row}"
            );
        }
    }

    #[test]
    fn emoji_presentation_is_preserved_in_local_paths_and_filters() {
        let mut picker = QuickSelect::new();
        picker.scan("./✈️.rs:9:4:message ./other.rs");
        picker.scan_archive("src/❤️/lib.rs:12", std::iter::empty());
        picker.filter("type:path name:✈️.rs line:9 col:4");
        assert_eq!(picker.copy_json().as_deref(), Some(r#"["./✈️.rs:9:4"]"#));
        picker.filter("source:history dir:❤️");
        assert_eq!(picker.copy_all().as_deref(), Some("src/❤️/lib.rs:12"));
        picker.filter("-name:✈️.rs -dir:❤️");
        assert_eq!(picker.copy_all().as_deref(), Some("./other.rs"));
    }

    #[test]
    fn keycap_bases_are_literal_filename_characters() {
        let mut picker = QuickSelect::new();
        picker.scan("./*️⃣.rs:44 ./#️⃣.rs:45 ./1️⃣.rs:46 ./a*️⃣.rs:47 ./demo.rs:48");
        picker.filter("name:*️⃣.rs");
        assert_eq!(picker.copy_all().as_deref(), Some("./*️⃣.rs:44"));
        picker.filter("name:#️⃣.rs line:45");
        assert_eq!(picker.copy_all().as_deref(), Some("./#️⃣.rs:45"));
        picker.filter("name:**️⃣.rs");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("./*️⃣.rs:44\n./a*️⃣.rs:47")
        );
        picker.filter("name:*.rs");
        assert_eq!(picker.len(), 5);
        picker.filter("-name:*️⃣.rs");
        assert_eq!(picker.len(), 4);
        picker.scan("./*\u{20e3}.rs:49 ./#\u{20e3}.rs:50");
        picker.filter("name:*\u{20e3}.rs");
        assert_eq!(picker.copy_all().as_deref(), Some("./*\u{20e3}.rs:49"));
        picker.filter("name:#\u{20e3}.rs line:50");
        assert_eq!(picker.copy_all().as_deref(), Some("./#\u{20e3}.rs:50"));
    }

    #[test]
    fn incomplete_keycaps_hide_even_free_text_prefixes_and_exclusions() {
        let mut picker = QuickSelect::new();
        picker.scan("./*️⃣.rs ./#️⃣.rs ./demo.rs");
        picker.filter("");
        picker.mark_visible();
        for query in [
            "*\u{fe0f}",
            "“#\u{fe0f}”",
            "-name:*\u{fe0f}.rs",
            "-目录：1\u{fe0f}",
        ] {
            assert_eq!(bounded_query(query.into()), query);
            picker.filter(query);
            assert!(picker.keycap_in_progress());
            assert_eq!(picker.len(), 0);
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_marked(), None);
            assert_eq!(picker.copy_marked_json(), None);
            assert_eq!(picker.copy_all(), None);
            assert_eq!(picker.copy_json(), None);
            assert!(!picker.toggle_mark(0));
            assert!(!picker.mark_range(0));
            assert_eq!(picker.marked_count(), 3);
        }
        picker.filter("-name:*️⃣.rs");
        assert_eq!(picker.copy_marked().as_deref(), Some("./#️⃣.rs\n./demo.rs"));
    }

    #[test]
    fn keycap_hints_distinguish_spellings_without_changing_the_path() {
        for (path, hint) in [
            ("./*️⃣.rs", "Path  ·  * keycap (VS16)"),
            ("./*\u{20e3}.rs", "Path  ·  * keycap"),
            ("./#\u{20e3}/1️⃣/2️⃣.rs", "Path  ·  # keycap +2"),
            ("./1️⃣.rs", "Path  ·  1 keycap (VS16)"),
            ("./demo1.rs", "Path"),
        ] {
            let mut picker = QuickSelect::new();
            picker.scan(path);
            let item = picker.results().next().unwrap().1;
            assert_eq!(item.hint(0), format!("Alt+1  ·  {hint}"));
            assert_eq!(item.hint(9), hint);
            assert_eq!(picker.copy_all().as_deref(), Some(path));
        }
    }

    #[test]
    fn stray_selectors_and_non_path_formats_never_become_copyable() {
        for value in [
            "./\u{fe0f}file.rs",
            "./a\u{fe0f}.rs",
            "./1\u{fe0f}.rs",
            "./*\u{fe0f}.rs",
            "./#\u{fe0f}.rs",
            "./x\u{fe0f}\u{20e3}.rs",
            "./✈️\u{20e3}.rs",
            "./✈️\u{fe0f}.rs",
            "./中\u{fe0f}.rs",
            "./✈\u{fe0e}.rs",
            "./✈️\u{200b}.rs",
            "./👩\u{200d}💻.rs",
            "./✈️\u{202e}.rs:7:2:text",
            "https://example.test/✈️.rs",
            "sandbox:/mnt/data/✈️.rs",
        ] {
            let mut picker = QuickSelect::new();
            picker.scan(value);
            assert_eq!(picker.copy_all(), None, "{value:?}");
        }
    }

    #[test]
    fn grep_never_salvages_part_of_a_token_with_invisible_bytes() {
        for row in [
            "src/x.rs:7:5:\u{fffd}",
            "src/x.rs:7:5:./other\0.txt",
            "src/\u{202e}x.rs:7:./other",
            "\0src/x.rs:7:./other",
            "src/x.rs:7:\u{200b}hidden",
        ] {
            let mut picker = QuickSelect::new();
            picker.scan(row);
            assert_eq!(picker.copy_all(), None, "{row:?}");
        }
    }

    #[test]
    fn grep_locations_never_repair_malformed_coordinates_or_split_literal_names() {
        for row in [
            "src/x.rs:0:fn",
            "src/x.rs:1:0:fn",
            "src/x.rs:1:2:3",
            "src/x.rs:1:2:3:fn",
            "src/x.rs:+7:fn",
            "src/x.rs:7:-3:fn",
            "src/x.rs:7:4294967296:fn",
            "src/x.rs:4294967296:fn",
            "src/x.rs::7:fn",
            "src/x.rs:7::name",
            "https://example.test/src/x.rs:7:fn",
            "https://example.test:7:fn",
            "127.0.0.1:8080:fn",
            "[::1]:8080:fn",
            "example.test:8080:fn",
            r"\\.\pipe\bad.cs:7:alert",
            r"\\?\UNC\srv\share\bad.cs:7:alert",
            "2026-12-26T14:07:22",
            "src/a.rs?x=5:7:fn",
            "other ./one.rs:5:value",
            "'./one.rs:5:value'",
            "「./one.rs:5:value」",
            "[x](./one.rs:5:value)",
        ] {
            let mut picker = QuickSelect::new();
            picker.scan(row);
            picker.filter("line:1-4294967295");
            assert_eq!(picker.copy_all(), None, "{row}");
        }
    }

    #[test]
    fn windows_diagnostics_keep_spaces_without_swallowing_neighbours() {
        let cases = [
            (
                r"12>C:\Program Files\src\foo.cs(3): error",
                r"C:\Program Files\src\foo.cs(3)",
            ),
            (
                r"C:\one.cs(1) Program.cs(8,3): error",
                "C:\\one.cs(1)\nProgram.cs(8,3)",
            ),
            (
                r"C:\file.txt src/next.rs(3): error",
                "C:\\file.txt\nsrc/next.rs(3)",
            ),
            (
                r"\\.\pipe\bad.cs:3 \\?\UNC/srv/share/bad.cs(7) ./ok",
                "./ok",
            ),
            (
                r"C:/Program Files/src/Foo.cs(12,7): error",
                "C:/Program Files/src/Foo.cs(12,7)",
            ),
            (
                r"  \\server\share\My Project\主程序.cs(8,3) : error",
                r"\\server\share\My Project\主程序.cs(8,3)",
            ),
            (
                r"C:\Program Files (x86)\App\main.cpp(42)：错误",
                r"C:\Program Files (x86)\App\main.cpp(42)",
            ),
            (
                r#" "src\My Lib.cs(3,1)" "Program.cs(8,3)": error"#,
                "src\\My Lib.cs(3,1)\nProgram.cs(8,3)",
            ),
            (
                r"\\server\share\ ./next C:\dir\ ./end",
                "\\\\server\\share\\\n./next\nC:\\dir\\\n./end",
            ),
            (
                r"C:\other ./src/next.rs(3): error",
                "C:\\other\n./src/next.rs(3)",
            ),
            (
                r"\\.\pipe\bad.cs(7) \\?\UNC\srv\share\bad.cs(7) ./ok",
                "./ok",
            ),
        ];
        for (text, expected) in cases {
            let mut picker = QuickSelect::new();
            picker.scan(text);
            assert_eq!(picker.copy_all().as_deref(), Some(expected), "{text}");
        }
    }

    #[test]
    fn compiler_locations_preserve_coordinates_and_require_a_valid_suffix() {
        let text = concat!(
            r"Program.cs(8,3): error index.ts(5,6) : note 主程序.cs(23)：错误 ",
            r"src\Lib.cs(3,1) C:/src/Main.cpp(42) 「C:/项目 甲/源.cpp(12,7)」 ",
            r"\\server\share\readme.txt console.log(1) Math.min(1,2) 192.0.2.1(8): ",
            r"bad.cs(0): bad.cs(1,0): bad.cs(+1): bad.cs(2,): bad.cs(1,2,3): ",
            r"bad.cs(4294967296): report(2026): .cs(7): c://invalid ",
            r"./x.cs(0) ./x.cs(2,3,4) ./x.cs(backup) https://host/x.cs(7) ./src/值.cs(4294967295,9)",
        );
        let expected = [
            "Program.cs(8,3)",
            "index.ts(5,6)",
            "主程序.cs(23)",
            r"src\Lib.cs(3,1)",
            "C:/src/Main.cpp(42)",
            "C:/项目 甲/源.cpp(12,7)",
            r"\\server\share\readme.txt",
            "./x.cs(0)",
            "./x.cs(2,3,4)",
            "./x.cs(backup)",
            "https://host/x.cs(7)",
            "./src/值.cs(4294967295,9)",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(text);
        assert_eq!(picker.copy_all(), Some(expected.join("\n")));
        for (query, indices) in [
            ("name:main.cpp", &[4][..]),
            ("文件名：源.cpp", &[5]),
            ("ext:cs", &[0, 2, 3, 11]),
            ("后缀：cpp，ts", &[1, 4, 5]),
            ("name:x.cs(*)", &[7, 8, 9, 10]),
        ] {
            picker.filter(query);
            let values: Vec<_> = indices.iter().map(|&i| expected[i]).collect();
            assert_eq!(
                picker.copy_json(),
                Some(serde_json::to_string(&values).unwrap()),
                "{query}"
            );
        }
    }

    #[test]
    fn paired_cjk_quotes_keep_path_spaces_and_do_not_join_neighbors() {
        let text = concat!(
            r#"报告：“./本月 报告（终稿）.pdf”「src/示例 1.rs:9」『C:\My Files\图.png』，./next "#,
            r#"「C:\」 “C:\My Files\” ./later “2026/12/26 ./note” “说明 ./normal” "#,
            r#"“"./A B" ./last” “./坏� /tmp/leak” “./open suffix"#,
        );
        let expected = [
            "./本月 报告（终稿）.pdf",
            "src/示例 1.rs:9",
            r"C:\My Files\图.png",
            "./next",
            r"C:\",
            r"C:\My Files\",
            "./later",
            "./note",
            "./normal",
            "./A B",
            "./last",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(text);
        assert_eq!(picker.copy_all().unwrap(), expected.join("\n"));
    }

    #[test]
    fn json_copy_exports_only_filtered_originals_in_display_order() {
        let mut picker = QuickSelect::new();
        assert!(picker.copy_json().is_none());
        picker.scan(
            r#"“C:\My Files\工具.RS” ./lib.rs:12:4 https://site/x.rs?v=1 ./lib.rs:12:4 127.0.0.1"#,
        );
        picker.filter("类型：路径 文件名：*.rs");
        assert_eq!(
            picker.copy_json().as_deref(),
            Some(r#"["C:\\My Files\\工具.RS","./lib.rs:12:4"]"#)
        );
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("C:\\My Files\\工具.RS\n./lib.rs:12:4")
        );
        picker.filter("type:url");
        assert_eq!(
            picker.copy_json().as_deref(),
            Some(r#"["https://site/x.rs?v=1"]"#)
        );
        for query in ["type:uuid", "type:", "name:?", "ext:*", "“unfinished"] {
            picker.filter(query);
            assert_eq!(picker.copy_json(), None, "{query}");
        }
    }

    #[test]
    fn json_copy_round_trips_a_full_snapshot_without_truncating_escapes() {
        let mut picker = QuickSelect::new();
        // A quoted filename in the grid may itself contain an ASCII quote.
        picker.scan("“./report \"final\" 计划.md”");
        assert_eq!(
            picker.copy_json().as_deref(),
            Some(r#"["./report \"final\" 计划.md"]"#)
        );
        for id in 0..MAX_ITEMS {
            picker.scan(&format!(r"C:\{}\{id}.rs", "a\\".repeat(250)));
        }
        assert_eq!(picker.len(), MAX_ITEMS);
        let encoded = picker.copy_json().unwrap();
        let values: Vec<String> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(values.len(), MAX_ITEMS);
        assert_eq!(values.join("\n"), picker.copy_all().unwrap());
        for id in [MAX_ITEMS, usize::MAX] {
            assert!(!picker.toggle_mark(id));
            assert!(!picker.is_marked(id));
        }
        assert!(picker.toggle_mark(MAX_ITEMS - 1));
        assert!(picker.is_marked(MAX_ITEMS - 1));
        assert_eq!(picker.copy_marked(), values.last().cloned());
        assert!(picker.mark_range(0));
        assert_eq!(picker.mark_key(), u128::MAX);
        assert_eq!(picker.mark_anchor(), Some(MAX_ITEMS - 1));
        assert!(picker.toggle_mark(0));
        assert!(picker.mark_range(MAX_ITEMS - 1));
        assert_eq!(picker.mark_key(), 0);
        picker.invert_visible();
        assert_eq!(picker.mark_key(), u128::MAX);
        picker.clear_visible_marks();
        assert_eq!(picker.mark_key(), 0);
        picker.mark_visible();
        assert_eq!(picker.marked_count(), MAX_ITEMS);
        assert_eq!(picker.visible_marked_count(), MAX_ITEMS);
        assert_eq!(picker.copy_marked_json(), Some(encoded));
        assert_eq!(picker.copy_marked(), picker.copy_all());
    }

    #[test]
    fn directory_filters_match_complete_segments_and_keep_original_locations() {
        let values = [
            "src/Main.RS:7:2",
            "./project/src/vendor/lib.rs",
            "docs/src.rs",
            "https://src/file.rs?q=/src/#L7",
            "https://host/项目/src/Main.rs?x=1#L7",
            r"C:\My Project\Src\lib.rs(7,4)",
            r"\\src\share\lib.rs",
            "sandbox:/mnt/data/项目/src/README.md#ref/other.rs",
            "./src/",
            "./mysrc/data.rs",
            "127.0.0.1:7",
            "deadbeef",
            "./dir:src",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(
            &values
                .iter()
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join(" "),
        );
        assert_eq!(picker.copy_all(), Some(values.join("\n")));
        for (query, indices) in [
            ("DiR:src", &[0, 1, 4, 5, 7, 8][..]),
            ("目录：src ext:rs -dir:v* line:7", &[0, 4, 5]),
            ("dir:src dir:项目", &[4, 7]),
            ("dir:项目 dir:src type:url", &[4]),
            ("dir:src -dir:src", &[]),
            ("dir:*src* name:*.rs", &[0, 1, 4, 5, 9]),
            ("dir:src -dir:vendor name:lib.rs", &[5]),
            ("dir:\"my project\"", &[5]),
            ("目录：「My Pro*」", &[5]),
            ("dir:share", &[6]),
            ("dir:c:", &[]),
            ("dir:data dir:mnt dir:项目", &[7]),
            ("dir:host", &[]),
            ("dir:other.rs", &[]),
            ("dir:src type:address,hash", &[]),
            ("-目录：src", &[2, 3, 6, 9, 10, 11, 12]),
            ("-dir:*", &[3, 10, 11, 12]),
            ("「dir:src」", &[12]),
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), None, "{query}");
            let hits: Vec<_> = indices.iter().map(|&i| values[i]).collect();
            assert_eq!(
                picker.copy_all(),
                (!hits.is_empty()).then(|| hits.join("\n")),
                "{query}"
            );
            assert_eq!(
                picker.copy_json(),
                (!hits.is_empty()).then(|| serde_json::to_string(&hits).unwrap()),
                "{query}"
            );
        }
    }

    #[test]
    fn directory_filters_keep_shell_escaped_spaces_inside_one_component() {
        let mut picker = QuickSelect::new();
        let escaped = r"./src\ generated/main.rs";
        let ordinary = "./src/main.rs";
        let leaf = r"./src\ generated.rs";
        let relative = r"src\nested\item.rs:8";
        let mixed = r"src\nested/main.rs";
        let absolute = r"C:\src\ leading.rs";
        picker.scan(&format!(
            r#"{escaped} {ordinary} {leaf} {relative} {mixed} "{absolute}""#
        ));
        let originals = [escaped, ordinary, leaf, relative, mixed, absolute];
        assert_eq!(picker.copy_all(), Some(originals.join("\n")));
        for (query, expected) in [
            ("dir:src", &[ordinary, relative, mixed, absolute][..]),
            ("dir:src dir:nested", &[relative, mixed]),
            (r#"dir:"src generated""#, &[escaped]),
            (r#"name:"src generated.rs""#, &[leaf]),
            ("-dir:src", &[escaped, leaf]),
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all(), Some(expected.join("\n")), "{query}");
            assert_eq!(
                picker.copy_json(),
                Some(serde_json::to_string(expected).unwrap())
            );
        }
    }

    #[test]
    fn url_path_segments_resembling_drive_letters_are_real_directories() {
        let mut picker = QuickSelect::new();
        let https = "https://example.test/a:/main.rs?dir=src";
        let local = "A:/main.rs";
        let file = "file:///A:/main.rs";
        picker.scan(&format!("{https} {local} {file}"));
        picker.filter("dir:a:");
        assert_eq!(picker.copy_all().as_deref(), Some(https));
        picker.filter("-dir:*");
        assert_eq!(picker.copy_all(), Some([local, file].join("\n")));
    }

    #[test]
    fn directory_patterns_cannot_expose_hidden_or_unmatched_rows() {
        let mut picker = QuickSelect::new();
        picker.scan("./src/main.rs ./src-current/test.rs");
        picker.scan_archive("src/hidden.rs\nsrc/old.rs", std::iter::once(0..13));
        picker.filter("dir:src source:history");
        assert_eq!(picker.copy_at(0).as_deref(), Some("src/old.rs"));
        assert_eq!(picker.copy_row(0), None);
        for bad in [
            "dir:",
            "-目录：",
            "dir:「」",
            "-dir:src/foo",
            r"dir:a\b",
            "-dir:?",
            "-dir:src\u{fffd}",
            "-dir:src\u{202e}",
            "-dir:“partial",
            "目录：『wrong』extra",
            "dir:src”",
        ] {
            picker.filter(bad);
            assert_eq!(picker.filter_error(), Some("Invalid directory"), "{bad}");
            assert!(picker.filter_hint().unwrap().contains("dir:"));
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_all(), None);
            assert_eq!(picker.copy_json(), None);
        }
        picker.filter("source:grid dir:src");
        assert_eq!(picker.filter_error(), None);
        assert_eq!(picker.copy_all().as_deref(), Some("./src/main.rs"));
    }

    #[test]
    fn filename_filters_anchor_wildcards_and_copy_original_values() {
        let mut picker = QuickSelect::new();
        let source = r#"src/Main.RS:7:2 ./main.rs/sub.rs ./spec.test.rs README.md#L2-L7 “C:\My Files\年度 报告.PDF” https://主机/Main.rs?file=other.rs#L7 https://main.rs?file=/Main.rs sandbox:/mnt/data/年度.pdf#ref/other.rs ./Main.rs/ 127.0.0.1 deadbeef ./.env ./name:main.rs ./İ.rs"#;
        picker.scan(source);
        for (query, expected) in [
            (
                "NAME:main.rs",
                "src/Main.RS:7:2\nhttps://主机/Main.rs?file=other.rs#L7",
            ),
            ("name:main.rs -类型：链接", "src/Main.RS:7:2"),
            ("文件名：年* 报告 ext:pdf", r"C:\My Files\年度 报告.PDF"),
            ("文件名：“年度 报告.*”", r"C:\My Files\年度 报告.PDF"),
            (
                "name:\"年度 报告.pdf\" type:path",
                r"C:\My Files\年度 报告.PDF",
            ),
            (
                "name:年**度* -name:「* 报告*」",
                "sandbox:/mnt/data/年度.pdf#ref/other.rs",
            ),
            ("name:r*me*md", "README.md#L2-L7"),
            ("name:*ub* name:*.rs", "./main.rs/sub.rs"),
            ("name:.*", "./.env"),
            ("name:i\u{307}.*", "./İ.rs"),
            ("type:address,hash -name:*", "127.0.0.1\ndeadbeef"),
            ("「name:main.rs」", "./name:main.rs"),
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all().as_deref(), Some(expected), "{query}");
        }
        for query in [
            "name:main",
            "name:other.rs",
            "name:*.rs*rs",
            "name:main.rs*.rs",
            "name:deadbeef",
            "name:*.pdf -文件名：年*",
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all(), None, "{query}");
            assert_eq!(picker.filter_error(), None);
        }
    }

    #[test]
    fn invalid_filename_patterns_block_all_copy_paths_until_corrected() {
        let mut picker = QuickSelect::new();
        picker.scan("./main.rs ./spec.test.rs");
        for query in [
            "name:",
            "-文件名：",
            "name:「」",
            "-name:『  』",
            "name:src/*.rs",
            r"-name:a\b",
            "type:url -name:?",
            "name:\"foo",
            "-name:“年度 报告",
            "name:「x」rs",
            "name:foo”",
            "-name:main.rs\u{fffd}",
            "-name:main.rs\u{202e}",
        ] {
            picker.filter(query);
            assert_eq!(picker.filter_error(), Some("Invalid filename"), "{query}");
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_all(), None);
        }
        picker.filter("ext:rs -name:*.test.*");
        assert_eq!(picker.copy_all().as_deref(), Some("./main.rs"));
    }

    #[test]
    fn extension_groups_use_the_leaf_but_copy_the_original_location() {
        let mut picker = QuickSelect::new();
        picker.scan(concat!(
            r#"src/main.RS:12:4 README.md#L2-L7 “C:\My Files\mod.rs” ./spec.test.rs "#,
            r#"https://host.rs/release/A.TAR.GZ?src=code.rs#L7 ./src.rs/other "#,
            r#"https://host.rs?src=/fake.rs ./.rs ./note.rs.bak 127.0.0.1 deadbeef "#,
            r#"sandbox:/mnt/data/table%201.CSV ./日志.记录 ./ext:rs "#,
            r#"./file.rs#not-a-line ./file.rs:next ./file.rs/ ./dir#part/a.rs"#,
        ));
        picker.filter("后缀：.RS、md -ext:test.rs");
        assert_eq!(
            picker.copy_all().unwrap(),
            "src/main.RS:12:4\nREADME.md#L2-L7\nC:\\My Files\\mod.rs\n./dir#part/a.rs"
        );
        picker.filter("ext:rs ext:test.rs,md");
        assert_eq!(picker.copy_at(0).as_deref(), Some("./spec.test.rs"));
        assert_eq!(picker.len(), 1);
        picker.filter("扩展名：tar.gz,CSV，记录 -类型：路径");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("https://host.rs/release/A.TAR.GZ?src=code.rs#L7")
        );
        picker.filter("ext:gz type:url");
        assert_eq!(picker.len(), 1);
        picker.filter("type:Path 扩展名:csv,记录");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("sandbox:/mnt/data/table%201.CSV\n./日志.记录")
        );
        picker.filter("type:address,hash -ext:1,rs");
        assert_eq!(picker.copy_all().as_deref(), Some("127.0.0.1\ndeadbeef"));
        picker.filter("ext:.rs “my files”");
        assert_eq!(picker.copy_all().as_deref(), Some(r"C:\My Files\mod.rs"));
        picker.filter("「ext:rs」");
        assert_eq!(picker.copy_all().as_deref(), Some("./ext:rs"));
    }

    #[test]
    fn artifact_fragments_neither_supply_nor_hide_an_extension() {
        let mut picker = QuickSelect::new();
        picker.scan("sandbox:/mnt/data/table.csv#ref/new.rs sandbox:/mnt/data/报告.pdf#page=3 ./dir#part/file.rs");
        picker.filter("ext:rs");
        assert_eq!(picker.copy_all().as_deref(), Some("./dir#part/file.rs"));
        picker.filter("ext:pdf,csv");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("sandbox:/mnt/data/table.csv#ref/new.rs\nsandbox:/mnt/data/报告.pdf#page=3")
        );
    }

    #[test]
    fn extension_filters_handle_combining_marks_and_only_valid_line_ranges() {
        let mut picker = QuickSelect::new();
        picker.scan(
            "./sample.İ ./note.e\u{301} ./x.rs#L0 ./x.rs#L5-L2 ./x.rs#L4294967296 ./x.rs#L2-L5",
        );
        picker.filter("ext:İ,e\u{301}");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("./sample.İ\n./note.e\u{301}")
        );
        picker.filter("ext:rs");
        assert_eq!(picker.copy_all().as_deref(), Some("./x.rs#L2-L5"));
    }

    #[test]
    fn folded_search_keys_never_change_the_copied_spelling() {
        let mut picker = QuickSelect::new();
        picker.scan("src/İSTANBUL.rs ./ΣΟΣ-1.RS https://EXAMPLE.TEST/MOD.RS");
        picker.filter("type:path ext:rs");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("src/İSTANBUL.rs\n./ΣΟΣ-1.RS")
        );
        for (query, expected) in [
            ("i\u{307}st", "src/İSTANBUL.rs"),
            ("“σος”", "./ΣΟΣ-1.RS"),
            ("url mod", "https://EXAMPLE.TEST/MOD.RS"),
        ] {
            picker.filter(query);
            assert_eq!(picker.copy_all().as_deref(), Some(expected));
        }
    }

    #[test]
    fn malformed_extension_exclusions_cannot_widen_a_copy() {
        let mut picker = QuickSelect::new();
        picker.scan("./src/main.rs ./tests/foo.test.rs ./main.c++");
        for invalid in [
            "ext:",
            "-后缀：",
            "ext:.",
            "-ext:rs,",
            "ext:rs..ts",
            "-ext:..rs",
            "ext:tar.gz、，gz",
            "-ext:*.ts",
            "ext:/rs",
            "type:url -扩展名：rs,",
            "ext:rs:42",
        ] {
            picker.filter(invalid);
            assert_eq!(
                picker.filter_error(),
                Some("Invalid extension"),
                "{invalid}"
            );
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_at(0), None);
            assert_eq!(picker.copy_all(), None);
        }
        picker.filter("Ext:RS,c++ -后缀：test.rs");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("./src/main.rs\n./main.c++")
        );
        assert_eq!(picker.filter_error(), None);
    }

    #[test]
    fn quoted_filters_match_contiguous_values_and_never_copy_partial_queries() {
        let mut picker = QuickSelect::new();
        picker.scan(r#""./SRC/年度 报告 1.pdf" "./src/报告 年度.pdf" "./src/年度  报告.pdf" "./type:path" ./plain"#);
        picker.filter("类型：路径 “年度 报告” src");
        assert_eq!(picker.copy_all().as_deref(), Some("./SRC/年度 报告 1.pdf"));
        picker.filter(r#""src/年度" 「年度  报告」 -type:url"#);
        assert_eq!(picker.copy_all().as_deref(), Some("./src/年度  报告.pdf"));
        picker.filter(r#""type:path""#);
        assert_eq!(picker.copy_all().as_deref(), Some("./type:path"));
        picker.filter("「path ./plain」"); // A category label is not part of a value.
        assert_eq!(picker.copy_all(), None);
        picker.filter("报告 年度");
        assert_eq!(picker.len(), 3);
        for bad in [
            r#"""#,
            r#""""#,
            "类型：路径 “年度",
            "「报告”",
            "『  』",
            "“src”pdf",
        ] {
            picker.filter(bad);
            assert_eq!(picker.copy_row(0), None);
            assert_eq!(picker.copy_all(), None);
            assert!(picker.status().contains("Invalid phrase"));
        }
        picker.filter("『plain』");
        assert_eq!(picker.copy_at(0).as_deref(), Some("./plain"));
        assert!(!picker.status().contains("Invalid"));
    }

    #[test]
    fn markdown_label_limit_never_splits_later_paths_on_a_long_line() {
        for target in ["./intro.md", "sandbox:/mnt/data/intro.md"] {
            let link = format!("[说明]({target})");
            // The old label window ended inside 中, making "./src" copyable.
            let padding = " ".repeat(crate::artifact_uri::MAX_URI - link.len() - "./src".len());
            let line = format!("{link}{padding}./src中文.rs ./last");
            let mut picker = QuickSelect::new();
            picker.scan(&line);
            assert_eq!(
                picker.copy_all().unwrap(),
                format!("{target}\n./src中文.rs\n./last")
            );
            assert!(!picker.limited);
        }
    }

    #[test]
    fn inline_links_are_separate_even_inside_prose_and_invalid_targets_are_atomic() {
        let sample = "查看[报告](sandbox:/mnt/data/report v2.pdf \"下载报告\")或其他 [源码](./src/file name.rs#L1-L2)[索引](docs/info.md#L2) [link](sandbox:/mnt/data/bad%xx /tmp/real) ./safe sandbox:/mnt/data/a.pdf【sandbox:/mnt/data/b.pdf】 sandbox:/mnt/data/O'Brien.pdf [nested](./x(1)/a b.rs) [site](https://example.test/a_(b))";
        let expected = [
            "sandbox:/mnt/data/report v2.pdf",
            "./src/file name.rs#L1-L2",
            "docs/info.md#L2",
            "./safe",
            "sandbox:/mnt/data/a.pdf",
            "sandbox:/mnt/data/b.pdf",
            "sandbox:/mnt/data/O'Brien.pdf",
            "./x(1)/a b.rs",
            "https://example.test/a_(b)",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(sample);
        assert_eq!(picker.copy_all().unwrap(), expected.join("\n"));
    }

    #[test]
    fn wrappers_consume_invalid_artifacts_without_leaking_inner_paths() {
        let sample = r"【sandbox:/mnt/data/bad%zz /tmp/false】 [docs](<./d/file one.md>) [artifact](<sandbox:/mnt/data/valid link.md>) ./src/file[1](2).rs [docs](https://docs.test/a 'help') 详见[节\[1\]](./section1.rs) ./ok";
        let expected = [
            "./d/file one.md",
            "sandbox:/mnt/data/valid link.md",
            "./src/file[1](2).rs",
            "https://docs.test/a",
            "./section1.rs",
            "./ok",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(sample);
        assert_eq!(picker.copy_all().unwrap(), expected.join("\n"));
    }

    #[test]
    fn paths_keep_internal_brackets_and_bare_artifacts_stop_at_pipes() {
        let sample = r#"【./报告【终稿】.pdf】 https://x/a【b】.zip ./图“甲《乙》”.png sandbox:/mnt/data/a.txt|./next "sandbox:/mnt/data/one|two.csv""#;
        let expected = [
            "./报告【终稿】.pdf",
            "https://x/a【b】.zip",
            "./图“甲《乙》”.png",
            "sandbox:/mnt/data/a.txt",
            "./next",
            "sandbox:/mnt/data/one|two.csv",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(sample);
        assert_eq!(picker.copy_all().unwrap(), expected.join("\n"));
    }

    #[test]
    fn artifact_tokens_match_hover_boundaries_and_reject_invisible_text() {
        let sample = "附件【sandbox:/mnt/data/报告（第 2 版）.pdf】 [report](sandbox:/mnt/data/report%201.pdf) sandbox:/mnt/data/表（甲）.csv,sandbox:/mnt/data/b.md sandbox:/mnt/data/%E2%80%AE.txt sandbox:/mnt/data/表（坏%zz）.csv \"sandbox:/mnt/data/note 2.txt\" ./next";
        let expected = [
            "sandbox:/mnt/data/报告（第 2 版）.pdf",
            "sandbox:/mnt/data/report%201.pdf",
            "sandbox:/mnt/data/表（甲）.csv",
            "sandbox:/mnt/data/b.md",
            "sandbox:/mnt/data/note 2.txt",
            "./next",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(sample);
        assert_eq!(picker.copy_all().unwrap(), expected.join("\n"));
    }

    #[test]
    fn source_anchors_and_artifacts_keep_their_visible_spelling() {
        let sample = "[code](main.rs#L2-L5) README.md#L7 #L8 invalid.rs#L7-L .#L7 127.0.0.1#L7 main.rs#L7#L8 main.rs#L0 main.rs#L7-L2 (sandbox:/mnt/data/报告%201.pdf) sandbox:/mnt/data/ https://docs.test/a#L7";
        let expected = [
            "main.rs#L2-L5",
            "README.md#L7",
            "sandbox:/mnt/data/报告%201.pdf",
            "https://docs.test/a#L7",
        ];
        let mut picker = QuickSelect::new();
        picker.scan(sample);
        assert_eq!(picker.copy_all().unwrap(), expected.join("\n"));
        picker.filter("type:path");
        assert_eq!(picker.len(), 3);
    }

    #[test]
    fn all_words_and_exact_type_filter_the_same_snapshot_in_any_order() {
        let mut picker = QuickSelect::new();
        picker
            .scan("./src/中文.rs:9 ./src/a.rs:9 https://path.test/src/中文.rs:9 ./tests/中文.rs:9");
        picker.filter("  中文   :9  TyPe:Path\tSRC ");
        assert_eq!(picker.copy_all().as_deref(), Some("./src/中文.rs:9"));
        assert_eq!(picker.copy_row(2), None);
        picker.filter("src type:url");
        assert_eq!(
            picker.copy_at(0).as_deref(),
            Some("https://path.test/src/中文.rs:9")
        );
        picker.filter("type:url type:path");
        assert_eq!(picker.copy_all(), None);
        picker.filter("   ");
        assert_eq!(picker.len(), 4);
    }

    #[test]
    fn type_lists_preserve_snapshot_order_and_intersect_without_widening_on_a_typo() {
        let mut picker = QuickSelect::new();
        picker.scan("./src/中文 https://e.test/src ./src/b 127.0.0.1 deadbeef");
        picker.filter("TyPe:URL,Path,url src");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("./src/中文\nhttps://e.test/src\n./src/b")
        );
        picker.filter("type:address,path type:hash,address");
        assert_eq!(picker.copy_at(0).as_deref(), Some("127.0.0.1"));
        assert_eq!(picker.len(), 1);
        for query in ["type:path,", "type:,url", "type:path,,url", "type:url,typo"] {
            picker.filter(query);
            assert_eq!(picker.copy_all(), None);
        }
        picker.filter("");
        assert_eq!(picker.len(), 5);
    }

    #[test]
    fn localized_types_and_exclusions_narrow_the_original_snapshot() {
        let mut picker = QuickSelect::new();
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        picker.scan(&format!(
            "./src/-v https://e.test/src 127.0.0.1 deadbeef {uuid}"
        ));
        picker.filter("类型：路径，网址、URL src -type:Url");
        assert_eq!(picker.copy_all().as_deref(), Some("./src/-v"));
        assert_eq!(picker.copy_row(1), None);
        picker.filter("-类型:路径,链接 -type：哈希");
        assert_eq!(picker.copy_all().unwrap(), format!("127.0.0.1\n{uuid}"));
        picker.filter("type:地址、标识符 -类型：地址");
        assert_eq!(picker.copy_at(0).as_deref(), Some(uuid));
        picker.filter("-v");
        assert_eq!(picker.copy_all().as_deref(), Some("./src/-v"));
        picker.filter("-type:path type:path");
        assert_eq!(picker.copy_all(), None);
        assert_eq!(picker.filter_error(), None);
        for invalid in [
            "-type:",
            "-类型：地址，",
            "type:url -type:path,typo",
            "类型：、路径",
        ] {
            picker.filter(invalid);
            assert_eq!(picker.filter_error(), Some("Invalid type"));
            assert!(picker.status().contains("Invalid"));
            assert_eq!(picker.copy_row(1), None);
            assert_eq!(picker.copy_all(), None);
        }
        picker.filter("");
        assert_eq!(picker.len(), 5);
        assert_eq!(picker.filter_error(), None);
    }

    #[test]
    fn concealment_offsets_survive_utf8_newlines_and_a_bounded_tail() {
        for suffix in ["", "\n", "\r\n"] {
            let text = format!("./old\n./中文\n./secret-one\r\n./secret-two\n\n./new{suffix}");
            let a = text.find("one").unwrap();
            let b = text.find("two").unwrap();
            let mut picker = QuickSelect::new();
            picker.remaining = text.len() - 3;
            picker.scan_archive(&text, std::iter::once(a..b + 3));
            assert_eq!(picker.copy_all().as_deref(), Some("./new\n./中文"));
            assert_eq!(picker.remaining, 0);
            let mut picker = QuickSelect::new();
            picker.scan_archive(&text, [a..a + 3, b..b + 3].into_iter());
            assert_eq!(picker.copy_all().as_deref(), Some("./new\n./中文\n./old"));
        }
    }

    #[test]
    fn clipped_rows_explain_empty_results_without_masking_filter_errors() {
        let mut picker = QuickSelect::new();
        picker.mark_limited();
        assert!(!picker.has_clipped_rows());
        assert_eq!(picker.filter_hint(), None);
        picker.note_clipped_row();
        assert!(picker.has_clipped_rows());
        assert_eq!(picker.status(), "0 of 0 · Limited snapshot");
        let hint = picker.filter_hint().unwrap();
        assert!(hint.contains("clipped lines") && hint.contains("F5"));
        assert_eq!(picker.copy_all(), None);
        picker.filter("line:");
        assert_eq!(picker.status(), "Invalid line · Limited snapshot");
        assert!(picker.filter_hint().unwrap().contains("line:"));
        picker.filter("");
        assert_eq!(picker.filter_hint(), Some(hint));
        assert!(!QuickSelect::unavailable().has_clipped_rows());
    }

    #[test]
    fn clipped_row_notice_preserves_complete_results_and_marks_until_refresh() {
        let mut picker = QuickSelect::new();
        picker.scan("./first.rs ./other.md");
        picker.toggle_mark(1);
        let remaining = picker.remaining;
        picker.note_clipped_row();
        picker.note_clipped_row();
        assert_eq!(picker.remaining, remaining);
        assert_eq!(picker.mark_anchor(), Some(1));
        picker.scan_archive("./last.rs", std::iter::empty());
        picker.filter("ext:rs");
        assert!(picker.has_clipped_rows());
        assert_eq!(picker.filter_hint(), None);
        assert_eq!(picker.status(), "2 of 3 · Limited snapshot");
        assert_eq!(picker.copy_all().as_deref(), Some("./first.rs\n./last.rs"));
        picker.invert_visible();
        assert_eq!(picker.copy_marked(), picker.copy_all());
        picker.clear_visible_marks();
        picker.filter("type:url");
        assert!(picker.filter_hint().unwrap().contains("clipped lines"));
        assert_eq!(picker.copy_marked(), None);
        picker.filter("");
        assert_eq!(picker.copy_marked().as_deref(), Some("./other.md"));

        let mut fresh = QuickSelect::new();
        fresh.scan("./first.rs");
        assert!(!fresh.has_clipped_rows());
        assert_eq!(fresh.status(), "1 of 1");
    }

    #[test]
    fn refuses_clipped_and_hidden_logical_lines_and_shares_the_budget() {
        let mut picker = QuickSelect::new();
        let data = [
            "./ok",
            "https://",
            "hidden/",
            "./next",
            "https://incomplete",
        ];
        picker.scan_grid(
            data.len(),
            |row| matches!(row, 1 | 4),
            |row, line| {
                (row != 2).then_some(())?;
                line.push(data[row])
            },
        );
        assert_eq!(picker.copy_all().as_deref(), Some("./next\n./ok"));
        assert!(picker.limited);
        let mut picker = QuickSelect::new();
        let text = "a".repeat(MAX_BYTES - 1);
        picker.scan_grid(
            2,
            |row| row == 0,
            |row, line| line.push(if row == 0 { &text } else { "汉" }),
        );
        picker.scan("./out-of-budget");
        assert!(picker.limited);
        assert!(picker.copy_all().is_none());
    }

    #[test]
    fn exact_values_newest_line_first_and_duplicates_keep_their_latest_spelling() {
        let mut picker = QuickSelect::new();
        picker.scan("a2bc124 ./old https://host/x\n  --> src/中文.rs:9:4: (https://host/a_(b)?x=1&y=2#f).\r\nhttps://host/x a2bc124");
        assert_eq!(
            picker.copy_all().as_deref(),
            Some("https://host/x\na2bc124\nsrc/中文.rs:9:4\nhttps://host/a_(b)?x=1&y=2#f\n./old")
        );
        picker.filter("PATH");
        assert_eq!(picker.copy_at(0).as_deref(), Some("src/中文.rs:9:4"));
        assert_eq!(picker.copy_row(0), None);
        picker.filter("中文");
        assert_eq!(picker.copy_all().as_deref(), Some("src/中文.rs:9:4"));
        picker.filter("?");
        assert_eq!(picker.len(), 1);
        picker.filter("no hits");
        assert_eq!(picker.copy_all(), None);
        assert_eq!(picker.copy_at(0), None);
        picker.filter("");
        assert_eq!(picker.len(), 5);
    }

    #[test]
    fn addresses_diagnostics_and_quoted_paths_are_atomic() {
        let mut picker = QuickSelect::new();
        picker.scan(r#"IP=127.0.0.1:8080 [2001:db8::1]:443 localhost:3000 "/tmp/a b.rs" "C:\Users\me\a.rs" tests.rs:12 550e8400-e29b-41d4-a716-446655440000 20261212 1/2"#);
        assert_eq!(picker.copy_all().as_deref(), Some(
            "127.0.0.1:8080\n[2001:db8::1]:443\nlocalhost:3000\n/tmp/a b.rs\nC:\\Users\\me\\a.rs\ntests.rs:12\n550e8400-e29b-41d4-a716-446655440000"));
    }

    #[test]
    fn prose_shell_and_markdown_delimiters_preserve_the_payload() {
        let mut picker = QuickSelect::new();
        picker.scan(r#"can't open ./O'Brien.rs:10:2. [docs](https://x/a_(b)#z) FILE='/tmp/b c' /tmp/some\ file /tmp/.. 192.0.2.1:65536 wss://example.test/chat https:///broken"#);
        assert_eq!(picker.copy_all().as_deref(), Some(
            "./O'Brien.rs:10:2\nhttps://x/a_(b)#z\n/tmp/b c\n/tmp/some\\ file\n/tmp/..\nwss://example.test/chat"));
    }

    #[test]
    fn exact_boundary_is_inclusive_and_unterminated_quotes_do_not_leak_a_prefix() {
        let mut picker = QuickSelect::new();
        let exact = format!("/{}", "x".repeat(MAX_VALUE - 1));
        picker.scan(&format!("{exact} '/tmp/missing end"));
        assert_eq!(picker.copy_at(0).as_deref(), Some(exact.as_str()));
        assert_eq!(picker.len(), 1);
        let mut picker = QuickSelect::new();
        picker.scan(&format!("ignored\n/ok\n{}", " ".repeat(MAX_BYTES - 4)));
        assert_eq!(picker.copy_all().as_deref(), Some("/ok"));
        assert!(picker.status().contains("Limited"));
    }

    #[test]
    fn hidden_or_oversized_values_never_become_copyable_prefixes() {
        let mut picker = QuickSelect::new();
        picker.scan(&format!("https://example.test/{} /tmp/a\u{202e}b /tmp/c\u{200b}d /tmp/e\u{fff9}f /tmp/g\u{fffd}h /bad\0path /tmp/ok", "a".repeat(MAX_VALUE)));
        assert_eq!(picker.copy_all().as_deref(), Some("/tmp/ok"));
        assert!(picker.status().contains("Limited"));
        let mut picker = QuickSelect::new();
        picker.scan(&format!(
            "https://x/{}a/b\n/tmp/end",
            "界".repeat(MAX_BYTES)
        ));
        picker.scan("https://earlier");
        assert_eq!(picker.copy_all().as_deref(), Some("/tmp/end"));
    }

    #[test]
    fn cap_and_filter_do_not_reorder_or_retarget_a_row() {
        let mut picker = QuickSelect::new();
        picker.scan(
            &(0..500)
                .map(|id| format!("/path/{id}\n"))
                .collect::<String>(),
        );
        assert_eq!(picker.len(), MAX_ITEMS);
        assert_eq!(picker.copy_at(0).as_deref(), Some("/path/499"));
        picker.filter("path/48");
        assert_eq!(picker.copy_row(0), None);
        assert_eq!(picker.copy_row(10).as_deref(), Some("/path/489"));
        assert_eq!(picker.results().next().unwrap().1.hint(0), "Alt+1  ·  Path");
        picker.mark_limited();
        assert_eq!(picker.status(), "10 of 128 · Limited snapshot");
    }
}
