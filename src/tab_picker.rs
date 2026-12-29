//! A tab-only catalog. Titles and identities never become executable commands.
#[path = "../vendor/tab_scope.rs"]
#[allow(
    dead_code,
    reason = "Shared tab predicates also serve GTK title filters"
)]
mod tab_scope;
use fuzzy_matcher::{skim::SkimMatcherV2, FuzzyMatcher};
use std::borrow::Cow;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TabTarget {
    pub members: Vec<String>,
    pub private: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabChoice {
    pub index: usize,
    pub target: TabTarget,
    pub title: String,
    pub pinned: bool,
    pub marked: bool,
    pub active: bool,
}

impl TabChoice {
    pub(crate) fn new(
        index: usize,
        members: Vec<String>,
        title: &str,
        private: bool,
        pinned: bool,
        marked: bool,
        active: bool,
    ) -> Option<Self> {
        if members.is_empty() || members.iter().any(String::is_empty) {
            return None;
        }
        let title = if private {
            "Private".into()
        } else {
            jterm_core::review_input::safe_inline_display(title, 4096)
        };
        Some(Self {
            index,
            target: TabTarget { members, private },
            title,
            pinned,
            marked,
            active,
        })
    }
}

pub(crate) struct TabPicker {
    entries: Vec<TabChoice>,
    results: Vec<(usize, i64)>,
    pub error: Option<&'static str>,
    pub keyboard_navigation: bool,
}

impl TabPicker {
    pub(crate) fn new(entries: Vec<TabChoice>) -> Self {
        let mut state = Self {
            entries,
            results: Vec::new(),
            error: None,
            keyboard_navigation: false,
        };
        state.filter("");
        state
    }

    pub(crate) fn filter(&mut self, query: &str) {
        self.results.clear();
        self.error = None;
        let search = match TabSearch::parse(query) {
            Ok(search) => search,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        self.results.extend(
            self.entries
                .iter()
                .enumerate()
                .filter_map(|(index, row)| search.score(row).map(|score| (index, score))),
        );
        if !search.scope.title.is_empty() {
            self.results
                .sort_unstable_by_key(|&(index, score)| (std::cmp::Reverse(score), index));
        }
    }

    pub(crate) fn same_entries(&self, entries: &[TabChoice]) -> bool {
        self.entries == entries
    }
    pub(crate) fn replace_entries(&mut self, entries: Vec<TabChoice>, query: &str) {
        self.keyboard_navigation = false;
        self.entries = entries;
        self.filter(query);
    }

    pub(crate) fn len(&self) -> usize {
        self.results.len()
    }
    pub(crate) fn rows(&self) -> impl ExactSizeIterator<Item = &TabChoice> {
        self.results.iter().map(|&(index, _)| &self.entries[index])
    }
    pub(crate) fn selected(&self, position: usize) -> Option<&TabChoice> {
        self.entries.get(self.results.get(position)?.0)
    }
    pub(crate) fn initial_selection(&self) -> usize {
        self.rows().position(|row| row.active).unwrap_or(0)
    }
}

struct TabSearch<'a> {
    scope: tab_scope::TabScope<'a>,
    fuzzy: SkimMatcherV2,
    folded: Cow<'a, str>,
    smart_case: bool,
}

// Fold per scalar so the same letter matches at any position, including
// both forms of Greek sigma. Neither the displayed title nor its id changes.
fn lowercase(text: &str) -> Cow<'_, str> {
    // ASCII case is already handled by Skim. Avoid an allocation for
    // uncased text (for example, Chinese titles) and unchanged queries.
    if text.is_ascii()
        || !text
            .chars()
            .any(|c| !c.is_ascii() && (c == 'ς' || c.to_lowercase().next() != Some(c)))
    {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .flat_map(char::to_lowercase)
            .map(|ch| if ch == 'ς' { 'σ' } else { ch })
            .collect(),
    )
}

impl<'a> TabSearch<'a> {
    fn parse(query: &'a str) -> Result<Self, &'static str> {
        if jterm_core::review_input::contains_visual_spoofing(query) {
            return Err("Remove unsupported characters from the tab search");
        }
        let scope = tab_scope::TabScope::parse(query)?;
        let query = scope.title;
        // Bound fuzzy work while retaining full-title membership on long queries.
        Ok(Self {
            scope,
            fuzzy: SkimMatcherV2::default()
                .smart_case()
                .element_limit((64 * 1024 / query.len().max(1)).max(1) * 2),
            folded: lowercase(query),
            smart_case: query.chars().any(char::is_uppercase),
        })
    }

    fn score(&self, row: &TabChoice) -> Option<i64> {
        if !self.scope.matches(
            row.pinned,
            row.marked,
            row.target.private,
            row.active,
            row.target.members.len(),
        ) {
            return None;
        }
        let title = &row.title;
        let query = self.scope.title;
        if query.is_empty() {
            return Some(0);
        }
        if title.eq_ignore_ascii_case(query) {
            return Some(i64::MAX);
        }
        // Preserve Skim's existing camel-case scores. Skim only folds
        // ASCII, so retry Unicode misses on a lowercase search key.
        let score = self.fuzzy.fuzzy_match(title, query);
        if score.is_some() || (title.is_ascii() && query.is_ascii()) {
            return score;
        }
        let folded = lowercase(title);
        if matches!(folded, Cow::Borrowed(_)) && matches!(self.folded, Cow::Borrowed(_)) {
            return None;
        }
        if folded.eq_ignore_ascii_case(&self.folded) {
            return Some(i64::MAX);
        }
        if self.smart_case {
            return None;
        }
        self.fuzzy.fuzzy_match(&folded, &self.folded)
    }
}

/// Resolve the original tab membership again after close, split or pinning.
/// Ambiguous identities, privacy changes and no-longer-matching rows fail closed.
pub(crate) fn resolve_target(
    target: &TabTarget,
    query: &str,
    current: &[TabChoice],
) -> Option<usize> {
    let search = TabSearch::parse(query).ok()?;
    let mut matches = current
        .iter()
        .enumerate()
        .filter(|(_, row)| row.target == *target && search.score(row).is_some());
    let first = matches.next()?.1.index;
    matches.next().is_none().then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn choice(
        id: &str,
        title: &str,
        private: bool,
        pinned: bool,
        marked: bool,
        active: bool,
    ) -> TabChoice {
        TabChoice::new(0, vec![id.into()], title, private, pinned, marked, active).unwrap()
    }
    #[test]
    fn titles_and_state_filters_use_only_the_private_display_label() {
        let mut split = choice("split", "work tests", false, true, true, false);
        split.target.members.push("pane-2".into());
        let hidden = choice(
            "secret",
            "secret launch /private/token",
            true,
            false,
            false,
            false,
        );
        assert_eq!(hidden.title, "Private");
        let mut state = TabPicker::new(vec![
            choice("current", "shell", false, false, false, true),
            split,
            hidden,
        ]);
        for (query, expected) in [
            ("is:pinned is:marked panes:2+ work", vec!["work tests"]),
            ("状态：私密 标题：Private", vec!["Private"]),
            ("secret", vec![]),
            ("is:active", vec!["shell"]),
            ("-is:split -is:private", vec!["shell"]),
        ] {
            state.filter(query);
            assert_eq!(
                state.rows().map(|r| r.title.as_str()).collect::<Vec<_>>(),
                expected,
                "{query}"
            );
        }
        for query in [
            "is:private -is:private".into(),
            "panes:0".into(),
            "标题：".into(),
            format!("is:active {} -is:active", " ".repeat(4096)),
        ] {
            state.filter(&query);
            assert!(state.error.is_some());
            assert_eq!(state.len(), 0);
        }
    }
    #[test]
    fn switching_revalidates_membership_and_current_filters_without_using_the_old_index() {
        let a = choice("one", "alpha", false, false, false, true);
        let b = choice("two", "beta", false, true, false, false);
        let target = b.target.clone();
        assert_eq!(
            resolve_target(&target, "is:pinned beta", &[b.clone(), a.clone()]),
            Some(0)
        );
        assert_eq!(
            resolve_target(&target, "beta", std::slice::from_ref(&a)),
            None
        );
        let mut changed = b.clone();
        changed.target.members.push("new-pane".into());
        assert_eq!(resolve_target(&target, "beta", &[changed]), None);
        let mut private = b.clone();
        private.target.private = true;
        private.title = "Private".into();
        assert_eq!(resolve_target(&target, "beta", &[private]), None);
        let mut unpinned = b.clone();
        unpinned.pinned = false;
        assert_eq!(resolve_target(&target, "is:pinned", &[unpinned]), None);
        assert_eq!(resolve_target(&target, "beta", &[b.clone(), b]), None);
    }
    #[test]
    fn unicode_tab_titles_share_search_and_confirmation_case_handling() {
        let mut tab = choice("work", "РЕПОЗИТОРИЙ", false, true, false, false);
        tab.index = 4;
        let mut picker = TabPicker::new(vec![
            choice("other", "репозиторий backup", false, true, false, false),
            tab.clone(),
            choice("private", "РЕПОЗИТОРИЙ", true, true, false, false),
        ]);
        for query in ["is:pinned репозиторий", "状态：置顶 标题：репозиторий"]
        {
            picker.filter(query);
            assert_eq!(picker.len(), 2);
            assert_eq!(picker.selected(0), Some(&tab));
            assert_eq!(
                resolve_target(&tab.target, query, std::slice::from_ref(&tab)),
                Some(4)
            );
        }
        tab.pinned = false;
        assert_eq!(
            resolve_target(
                &tab.target,
                "is:pinned репозиторий",
                std::slice::from_ref(&tab)
            ),
            None
        );
    }

    #[test]
    fn lowercase_fuzzy_matches_leave_display_text_and_smart_case_intact() {
        for (title, query, matched) in [
            ("仓库 ÉDIT", "仓库 édi", true),
            ("Öffnen", "öfn", true),
            ("ΑΘΗΝΑ", "αθα", true),
            ("ΣΙΣΥΦΟΣ", "σισυφος", true),
            ("отчет", "ОТЧЕТ", true),
            ("отчет", "ОТЧ", false),
            ("Édit", "éD", false),
            ("Édit", "edit", false),
            ("Build", "bU", false),
        ] {
            let tab = choice("work", title, false, false, false, false);
            let mut picker = TabPicker::new(vec![tab.clone()]);
            picker.filter(query);
            assert_eq!(
                picker.selected(0),
                matched.then_some(&tab),
                "{title}: {query}"
            );
            assert_eq!(
                resolve_target(&tab.target, query, std::slice::from_ref(&tab)).is_some(),
                matched
            );
        }
    }
}
