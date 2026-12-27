//! Classify a piece of assistant-dir content against the configured source (SPEC-0012 AUD1).

use std::path::Path;

use crate::Source;

/// How a piece of assistant-directory content (a skill, an agent definition) relates to the configured
/// [`Source`]. This is the shared basis for the `the skills` display, the `the agents lint` repo-setup
/// check, induction, and `doctor` link repair (SPEC-0012 AUD1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// The content **truly lives inside the source**: its canonical path resolves within the source
    /// repo, whether it is viewed directly there or reached through a symlink into it. Shared and
    /// version-controlled, the intended steady state.
    Managed,
    /// A real copy living **outside** the source and reached through **no** link: it exists nowhere
    /// else, so it is lost on reinstall and never shared. The candidate for induction into the source
    /// (SPEC-0012 IND1), also called "stranded" when a source is configured.
    Local,
    /// Content living **outside** the source but **reached through a symlink**: shared, yet from
    /// somewhere the configured source does not govern (another repo, a hand-made link). Reported,
    /// never moved (SPEC-0012 AUD3).
    Foreign,
}

impl LinkState {
    /// Classify content by **where it truly lives** (`canonical`, its path with every symlink resolved)
    /// and whether it is **reached through a link** (`linked`), against the configured source (`None`
    /// when no source is configured on this machine).
    ///
    /// - canonical path inside the source -> [`Managed`](LinkState::Managed) (it IS the source copy,
    ///   whether seen directly or via a link into it).
    /// - else reached through a link -> [`Foreign`](LinkState::Foreign) (lives elsewhere, linked in).
    /// - else -> [`Local`](LinkState::Local) (a real, unshared copy; the induction candidate).
    ///
    /// With no source configured, a link cannot be told managed from foreign, so a linked item is
    /// `Foreign` and a real one is `Local`.
    pub fn classify(canonical: &Path, linked: bool, source: Option<&Source>) -> LinkState {
        match source {
            Some(src) if src.contains(canonical) => LinkState::Managed,
            _ if linked => LinkState::Foreign,
            _ => LinkState::Local,
        }
    }

    /// The lowercase label used in human output (`managed` / `local` / `foreign`).
    pub fn label(self) -> &'static str {
        match self {
            LinkState::Managed => "managed",
            LinkState::Local => "local",
            LinkState::Foreign => "foreign",
        }
    }

    /// Whether this item is a candidate for induction into the source (SPEC-0012 IND1): a real,
    /// assistant-only copy. A managed or foreign item is not.
    pub fn is_inductable(self) -> bool {
        matches!(self, LinkState::Local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // A `Source` rooted at a real temp dir, so `contains` works on canonical paths. Returns the source,
    // a path inside it, and a sibling path outside it.
    fn fixture(tag: &str) -> (Source, PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("the-sync-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join(".agents");
        std::fs::create_dir_all(root.join("skills")).unwrap();
        let outside = base.join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        let src = Source::at(&root).unwrap();
        let inside = std::fs::canonicalize(root.join("skills")).unwrap();
        let outside = std::fs::canonicalize(&outside).unwrap();
        (src, inside, outside)
    }

    #[test]
    fn canonical_inside_source_is_managed_whether_or_not_linked() {
        let (src, inside, _) = fixture("managed");
        // The source copy viewed directly (not linked) is still managed, not stranded.
        assert_eq!(
            LinkState::classify(&inside, false, Some(&src)),
            LinkState::Managed
        );
        // Reached through a link into the source: also managed.
        assert_eq!(
            LinkState::classify(&inside, true, Some(&src)),
            LinkState::Managed
        );
        assert!(!LinkState::Managed.is_inductable());
    }

    #[test]
    fn real_copy_outside_source_is_local() {
        let (src, _, outside) = fixture("local");
        assert_eq!(
            LinkState::classify(&outside, false, Some(&src)),
            LinkState::Local
        );
        assert!(LinkState::Local.is_inductable());
    }

    #[test]
    fn linked_copy_outside_source_is_foreign() {
        let (src, _, outside) = fixture("foreign");
        assert_eq!(
            LinkState::classify(&outside, true, Some(&src)),
            LinkState::Foreign
        );
        assert!(!LinkState::Foreign.is_inductable());
    }

    #[test]
    fn with_no_source_linked_is_foreign_real_is_local() {
        let any = std::env::temp_dir();
        assert_eq!(LinkState::classify(&any, false, None), LinkState::Local);
        assert_eq!(LinkState::classify(&any, true, None), LinkState::Foreign);
    }
}
