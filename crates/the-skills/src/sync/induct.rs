//! Induction (SPEC-0012 IND1-IND3): promote a stranded, assistant-only item into the source and replace
//! it with a symlink, so it becomes shared and version-controlled. The mutation primitive is here (shared
//! by `the skills`/`the agents`); the caller computes the mirror destination from its own layout.

use std::io;
use std::path::Path;

/// Why a promotion cannot proceed. Each maps to a user-facing diagnostic at the CLI boundary.
#[derive(Debug)]
pub enum PromoteError {
    /// `from` does not exist.
    MissingSource,
    /// `from` is already a symlink, so there is nothing to induct (it is managed or foreign already).
    AlreadyLinked,
    /// `dest` already exists: inducting would clobber an existing source item (IND2). Needs an explicit
    /// override.
    DestExists,
    /// A filesystem error during the move or link.
    Io(io::Error),
}

impl std::fmt::Display for PromoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PromoteError::MissingSource => write!(f, "the item to induct does not exist"),
            PromoteError::AlreadyLinked => {
                write!(
                    f,
                    "the item is already a symlink; there is nothing to induct"
                )
            }
            PromoteError::DestExists => {
                write!(f, "the source already has an item at the destination")
            }
            PromoteError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Move `from` into the source at `dest`, then replace `from` with a symlink to `dest`. Non-destructive:
/// refuses if `from` is missing or already a symlink, or if `dest` exists (never clobber a source item,
/// IND2). Creates `dest`'s parent directory. On a cross-device move (`EXDEV`), falls back to copy + remove
/// for a regular file.
///
/// This is the single apply step; the caller decides whether to call it (an explicit `--apply`) after
/// presenting the [`Promotion`] plan.
pub fn promote(from: &Path, dest: &Path) -> Result<(), PromoteError> {
    let meta = std::fs::symlink_metadata(from).map_err(|_| PromoteError::MissingSource)?;
    if meta.file_type().is_symlink() {
        return Err(PromoteError::AlreadyLinked);
    }
    // `dest` must not already exist (as a file, dir, or dangling link).
    if std::fs::symlink_metadata(dest).is_ok() {
        return Err(PromoteError::DestExists);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(PromoteError::Io)?;
    }
    move_path(from, dest, meta.file_type().is_file())?;
    symlink(dest, from).map_err(PromoteError::Io)?;
    Ok(())
}

/// Move `from` to `dest`, preferring an atomic `rename`; on a cross-device error for a regular file, copy
/// then remove so induction works when the assistant dir and the source live on different volumes.
fn move_path(from: &Path, dest: &Path, is_file: bool) -> Result<(), PromoteError> {
    match std::fs::rename(from, dest) {
        Ok(()) => Ok(()),
        Err(e) if is_file && e.raw_os_error() == Some(libc_exdev()) => {
            std::fs::copy(from, dest).map_err(PromoteError::Io)?;
            std::fs::remove_file(from).map_err(PromoteError::Io)?;
            Ok(())
        }
        Err(e) => Err(PromoteError::Io(e)),
    }
}

/// `EXDEV` ("cross-device link") is 18 on both Linux and macOS/BSD.
fn libc_exdev() -> i32 {
    18
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symlink-based induction is only supported on unix",
    ))
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("the-sync-induct-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn promote_moves_the_file_and_links_it_back() {
        let base = tmp("ok");
        let from = base.join("assistant").join("x.md");
        std::fs::create_dir_all(from.parent().unwrap()).unwrap();
        std::fs::write(&from, b"hello").unwrap();
        let dest = base.join("source").join("agents").join("x.md"); // parent does not exist yet

        promote(&from, &dest).unwrap();

        // The content now lives at dest, and `from` is a symlink to it.
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "hello");
        assert!(
            std::fs::symlink_metadata(&from)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&from).unwrap(), dest);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn promote_refuses_to_clobber_an_existing_source_item() {
        let base = tmp("clobber");
        let from = base.join("x.md");
        std::fs::write(&from, b"new").unwrap();
        let dest = base.join("source").join("x.md");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"existing").unwrap();

        assert!(matches!(
            promote(&from, &dest),
            Err(PromoteError::DestExists)
        ));
        // Untouched: the real file stays, the existing source item is intact.
        assert_eq!(std::fs::read_to_string(&from).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "existing");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn promote_refuses_an_already_linked_item() {
        let base = tmp("linked");
        let real = base.join("real.md");
        std::fs::write(&real, b"x").unwrap();
        let from = base.join("link.md");
        symlink(&real, &from).unwrap();
        let dest = base.join("source").join("link.md");

        assert!(matches!(
            promote(&from, &dest),
            Err(PromoteError::AlreadyLinked)
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn promote_errors_when_the_item_is_missing() {
        let base = tmp("missing");
        let from = base.join("nope.md");
        let dest = base.join("source").join("nope.md");
        assert!(matches!(
            promote(&from, &dest),
            Err(PromoteError::MissingSource)
        ));
        let _ = std::fs::remove_dir_all(&base);
    }
}
