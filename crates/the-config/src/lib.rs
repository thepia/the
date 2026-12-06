//! `the-config` — the daemon-side configuration store (SPEC-0009 `CFG4`). A daemon (thepiad) owns the
//! plain config file and serializes writes through this `ConfigStore` so a `config set` is **atomic**.
//!
//! The file is plain TOML at `~/.thepia/config.toml` (overridable by `$THEPIA_CONFIG_FILE`), the same
//! file `the-use` records `[use] enabled` in. It is edited with `toml_edit`, so a user's comments and
//! layout and the-use's tables **survive** a `set`/`unset` round-trip (a whole-file rewrite would not).
//! Writes are atomic: render to a sibling temp file, then `rename` over the target. Keys are **dotted**
//! (`mesh.host`) and map to nested TOML tables; values are stored as strings (typed values are a later
//! refinement, SPEC-0009 CAP7).
//!
//! This crate is **daemon-side**: CLI / client code reaches config through `thepiad-client`, never here.

use std::io;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, Value, value};

/// The plain-TOML config store a daemon owns and serializes writes to.
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    /// A store bound to an explicit file (tests, or a daemon that resolves its own path).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The default plain config file: `$THEPIA_CONFIG_FILE`, else `~/.thepia/config.toml` (`CFG1`).
    pub fn default_path() -> PathBuf {
        if let Some(p) = std::env::var_os("THEPIA_CONFIG_FILE") {
            return PathBuf::from(p);
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        home.join(".thepia").join("config.toml")
    }

    /// The file this store reads and writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The string value at a dotted `key`, or `None` if unset.
    pub fn get(&self, key: &str) -> io::Result<Option<String>> {
        Ok(get_dotted(&self.load()?, key))
    }

    /// Set a dotted `key` to `val` (as a string) and persist atomically. Intermediate tables are
    /// created; other keys, tables, and comments in the file are preserved.
    pub fn set(&self, key: &str, val: &str) -> io::Result<()> {
        let mut doc = self.load()?;
        set_dotted(&mut doc, key, val)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.save(&doc)
    }

    /// Remove a dotted `key`; returns whether it existed. Persists atomically only if something changed.
    pub fn unset(&self, key: &str) -> io::Result<bool> {
        let mut doc = self.load()?;
        let existed = remove_dotted(&mut doc, key);
        if existed {
            self.save(&doc)?;
        }
        Ok(existed)
    }

    /// Every leaf as `(dotted-key, string-value)`, sorted.
    pub fn list(&self) -> io::Result<Vec<(String, String)>> {
        let doc = self.load()?;
        let mut out = Vec::new();
        flatten(doc.as_table(), "", &mut out);
        out.sort();
        Ok(out)
    }

    fn load(&self) -> io::Result<DocumentMut> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => s.parse::<DocumentMut>().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: invalid TOML: {e}", self.path.display()),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(DocumentMut::new()),
            Err(e) => Err(e),
        }
    }

    /// Atomic write: render to a sibling temp file, then rename over the target (`CFG4`).
    fn save(&self, doc: &DocumentMut) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = self.path.clone();
        tmp.set_extension("toml.tmp");
        std::fs::write(&tmp, doc.to_string())?;
        std::fs::rename(&tmp, &self.path)
    }
}

fn get_dotted(doc: &DocumentMut, key: &str) -> Option<String> {
    let segs: Vec<&str> = key.split('.').collect();
    let (leaf, parents) = segs.split_last()?;
    let mut tbl = doc.as_table();
    for &seg in parents {
        tbl = tbl.get(seg)?.as_table()?;
    }
    item_to_string(tbl.get(leaf)?)
}

fn set_dotted(doc: &mut DocumentMut, key: &str, val: &str) -> Result<(), String> {
    let segs: Vec<&str> = key.split('.').collect();
    if segs.iter().any(|s| s.is_empty()) {
        return Err(format!("`{key}` has an empty key segment"));
    }
    let (leaf, parents) = segs
        .split_last()
        .expect("split on non-empty always yields a leaf");
    let mut tbl: &mut Table = doc.as_table_mut();
    for &seg in parents {
        let entry = tbl.entry(seg).or_insert(Item::Table(Table::new()));
        if !entry.is_table() {
            *entry = Item::Table(Table::new());
        }
        tbl = entry.as_table_mut().expect("ensured a table above");
    }
    tbl.insert(leaf, value(val));
    Ok(())
}

fn remove_dotted(doc: &mut DocumentMut, key: &str) -> bool {
    let segs: Vec<&str> = key.split('.').collect();
    let Some((leaf, parents)) = segs.split_last() else {
        return false;
    };
    let mut tbl = doc.as_table_mut();
    for &seg in parents {
        match tbl.get_mut(seg).and_then(|i| i.as_table_mut()) {
            Some(t) => tbl = t,
            None => return false,
        }
    }
    tbl.remove(leaf).is_some()
}

fn item_to_string(item: &Item) -> Option<String> {
    let v = item.as_value()?;
    Some(match v {
        Value::String(s) => s.value().clone(),
        other => other.to_string().trim().to_string(),
    })
}

fn flatten(tbl: &Table, prefix: &str, out: &mut Vec<(String, String)>) {
    for (k, item) in tbl.iter() {
        let key = if prefix.is_empty() {
            k.to_string()
        } else {
            format!("{prefix}.{k}")
        };
        if let Some(t) = item.as_table() {
            flatten(t, &key, out);
        } else if let Some(s) = item_to_string(item) {
            out.push((key, s));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    /// A unique temp config path per test (parallel-safe), removed up front.
    fn temp_store() -> ConfigStore {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "the-config-test-{}-{n}/config.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        ConfigStore::at(path)
    }

    #[test]
    fn set_then_get_round_trips_and_persists() {
        let s = temp_store();
        assert_eq!(s.get("track").unwrap(), None);
        s.set("track", "work").unwrap();
        assert_eq!(s.get("track").unwrap(), Some("work".to_string()));
        // A fresh store on the same path reads what was persisted (it is on disk, not in memory).
        assert_eq!(
            ConfigStore::at(s.path()).get("track").unwrap(),
            Some("work".to_string())
        );
    }

    #[test]
    fn dotted_keys_nest_and_list_is_sorted() {
        let s = temp_store();
        s.set("mesh.host", "true").unwrap();
        s.set("track", "default").unwrap();
        assert_eq!(s.get("mesh.host").unwrap(), Some("true".to_string()));
        assert_eq!(
            s.list().unwrap(),
            vec![
                ("mesh.host".to_string(), "true".to_string()),
                ("track".to_string(), "default".to_string()),
            ]
        );
    }

    #[test]
    fn unset_reports_existence_and_removes() {
        let s = temp_store();
        s.set("track", "x").unwrap();
        assert!(s.unset("track").unwrap(), "existing key reports true");
        assert_eq!(s.get("track").unwrap(), None);
        assert!(!s.unset("track").unwrap(), "absent key reports false");
    }

    #[test]
    fn editing_preserves_other_tables_and_comments() {
        let s = temp_store();
        std::fs::create_dir_all(s.path().parent().unwrap()).unwrap();
        // A file the-use (or the user) authored: a comment + a `[use]` table.
        std::fs::write(
            s.path(),
            "# user config\n[use]\nenabled = [\"+language-server\"]\n",
        )
        .unwrap();
        s.set("track", "work").unwrap();
        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(text.contains("# user config"), "comment survives: {text}");
        assert!(
            text.contains("enabled = [\"+language-server\"]"),
            "the-use's [use] table survives: {text}"
        );
        assert!(text.contains("track = \"work\""), "new key present: {text}");
    }
}
