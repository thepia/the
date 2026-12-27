//! Filesystem probing shared by the sync-aware commands: find the symlink a piece of assistant content
//! is reached through, so [`super::LinkState::classify`] can be told its canonical target.

use std::path::{Path, PathBuf};

/// The canonical target of the first symlink found on `path` or its nearest `depth` ancestors (the
/// innermost `depth` components, checked outermost-first so the link nearest the user's home is the one
/// reported), or `None` if none is a symlink. This is how a command tells whether content is reached
/// through a link and, if so, where that link lands.
///
/// `depth` is the number of path components to consider from the end. For an agent definition
/// `~/.claude/agents/foo.md`, depth 3 covers the file, its `agents` directory, and the `.claude`
/// directory, catching a link made at any of those levels.
pub fn first_link(path: &Path, depth: usize) -> Option<PathBuf> {
    let mut chain: Vec<&Path> = path.ancestors().take(depth).collect();
    chain.reverse();
    chain.into_iter().find_map(|p| {
        let is_link = std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        is_link.then(|| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn finds_a_link_at_any_level_up_to_depth() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("the-sync-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        std::fs::create_dir_all(real.join("agents")).unwrap();
        std::fs::write(real.join("agents").join("foo.md"), b"x").unwrap();

        // A real (non-linked) file: no link on its path.
        let real_file = real.join("agents").join("foo.md");
        assert_eq!(first_link(&real_file, 3), None);

        // Link the `agents` directory; the file is now reached through that link.
        let linked_dir = base.join("linked-agents");
        symlink(real.join("agents"), &linked_dir).unwrap();
        let via_dir = linked_dir.join("foo.md");
        let target = first_link(&via_dir, 3).expect("link on the parent dir is found");
        assert_eq!(target, std::fs::canonicalize(real.join("agents")).unwrap());

        // A depth too shallow to reach the linked component finds nothing.
        assert_eq!(first_link(&via_dir, 1), None);

        let _ = std::fs::remove_dir_all(&base);
    }
}
