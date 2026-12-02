//! Build identity: a content hash of a binary, so a caller can tell whether the resident thepiad was
//! built from the same bytes it would launch, and restart it if not ("ensure-fresh", ADR-0008). Not
//! cryptographic: equality/change detection only. Any rebuild changes the hash because the emitted
//! binary differs. Mirrors `cli`'s `thepia-core::build` (the public thin crate cannot depend on it).

use std::hash::{Hash, Hasher};
use std::path::Path;

/// A short hex id derived from the bytes of the file at `path`. `None` if it cannot be read (the
/// caller treats an unknown id as indeterminate, never a mismatch, so a daemon that cannot self-report
/// is not needlessly restarted).
pub fn exe_id(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

/// The build id of the currently running executable (resolving symlinks first), or `"unknown"` when it
/// cannot be determined.
pub fn current_exe_id() -> String {
    std::env::current_exe()
        .ok()
        .map(|exe| exe.canonicalize().unwrap_or(exe))
        .and_then(|exe| exe_id(&exe))
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_id_is_deterministic_and_content_sensitive() {
        let dir = std::env::temp_dir().join(format!("thepiad-build-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, b"same-bytes").unwrap();
        std::fs::write(&b, b"same-bytes").unwrap();
        // Identical bytes -> identical id, stable across calls (so two processes agree).
        assert_eq!(exe_id(&a), exe_id(&b));
        assert_eq!(exe_id(&a), exe_id(&a));
        // Different bytes -> different id.
        std::fs::write(&b, b"other-bytes").unwrap();
        assert_ne!(exe_id(&a), exe_id(&b));
        // Missing file -> None (indeterminate, never a false mismatch).
        assert_eq!(exe_id(&dir.join("absent")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
