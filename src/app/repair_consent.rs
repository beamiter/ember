//! Presentation-only consent. Host digests remain the authority.
#[derive(Default)]
pub(crate) struct RepairConsent {
    apply: Option<String>,
    recovery: Option<(String, String)>,
    pub(crate) apply_checked: bool,
    pub(crate) recovery_checked: bool,
}
impl RepairConsent {
    pub(crate) fn observe(
        &mut self,
        apply: Option<&str>,
        pending: Option<&str>,
        recovery: Option<&str>,
    ) {
        let apply = apply.map(str::to_owned);
        let recovery = pending
            .zip(recovery)
            .map(|(op, digest)| (op.into(), digest.into()));
        if apply.is_none() || self.apply != apply {
            self.apply_checked = false;
        }
        if recovery.is_none() || self.recovery != recovery {
            self.recovery_checked = false;
        }
        self.apply = apply;
        self.recovery = recovery;
    }
    pub(crate) fn matches_apply(&self, digest: &str) -> bool {
        self.apply.as_deref() == Some(digest)
    }
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changed_or_retired_evidence_revokes_both_consents() {
        let mut c = RepairConsent::default();
        c.observe(Some("a"), Some("op"), Some("r"));
        assert!(c.matches_apply("a"));
        assert!(!c.matches_apply("b"));
        c.apply_checked = true;
        c.recovery_checked = true;
        c.observe(Some("a"), Some("op"), Some("r"));
        assert!(c.apply_checked && c.recovery_checked);
        c.observe(Some("b"), Some("other"), Some("r"));
        assert!(!c.apply_checked && !c.recovery_checked);
        c.apply_checked = true;
        c.recovery_checked = true;
        c.observe(None, None, None);
        assert!(!c.apply_checked && !c.recovery_checked);
    }
    #[test]
    fn explicit_consumption_does_not_reappear_for_same_digest() {
        let mut c = RepairConsent::default();
        c.observe(Some("a"), Some("op"), Some("r"));
        assert!(c.matches_apply("a"));
        assert!(!c.matches_apply("b"));
        c.apply_checked = true;
        c.recovery_checked = true;
        c.clear();
        c.observe(Some("a"), Some("op"), Some("r"));
        assert!(!c.apply_checked && !c.recovery_checked);
    }
    #[test]
    fn absent_evidence_cannot_carry_checked_state() {
        let mut c = RepairConsent {
            apply_checked: true,
            recovery_checked: true,
            ..RepairConsent::default()
        };
        c.observe(None, None, None);
        assert!(!c.apply_checked && !c.recovery_checked);
    }
}
