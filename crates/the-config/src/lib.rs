//! `the-config` — the daemon-side configuration store (SPEC-0009 `CFG4`). A daemon (thepiad) owns the
//! plain config file and serializes writes through this `ConfigStore` so a `config set` is **atomic**.
//!
//! The file is plain TOML at `~/.thepia/config.toml` (overridable by `$THEPIA_CONFIG_FILE`), the same
//! file `the-use` records `[use] enabled` in. It is edited with `toml_edit`, so a user's comments and
//! layout and the-use's tables **survive** a `set`/`unset` round-trip (a whole-file rewrite would not).
//! Writes are atomic: render to a sibling temp file, then `rename` over the target. Keys are **dotted**
//! (`mesh.host`) and map to nested TOML tables; values are stored as strings.
//!
//! ## Typed, schema-validated keys (SPEC-0009 CAP7)
//!
//! A [`ConfigStore`] is permissive by default (any dotted key, any string value). A consumer MAY attach
//! a [`Schema`] via [`ConfigStore::with_schema`] for **typed validation**: a declared key's value is
//! checked against its [`Kind`] on every `set`, and [`ConfigStore::get_as`] reads it as a typed `T`. The
//! schema is **mechanism, not policy** (the consumer owns the key list): a **lenient** schema validates
//! declared keys' values but allows other keys/tables (so `the`'s shared config.toml keeps the-use's
//! `[use]` and user keys), while a **strict** schema (`reject_unknown`) rejects any undeclared key (a
//! consumer owning its whole file, e.g. a future `cli` `Settings`). No schema = unchanged behavior.
//!
//! This crate is **daemon-side**: CLI / client code reaches config through `thepiad-client`, never here.

use std::io;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, Value, value};

/// The value type a schema-declared config key holds (CAP7). A `set` validates the string value parses
/// as this; keys not in the schema are governed by [`Schema::reject_unknown`].
#[derive(Debug, Clone)]
pub enum Kind {
    /// Any string (no constraint).
    Str,
    /// `true` / `false`.
    Bool,
    /// A signed integer (`i64`).
    Int,
    /// One of a fixed set of string values.
    Enum(&'static [&'static str]),
    /// An `array<string>` (SPEC-0009 CFG7). On `set`, the value is decoded by [`decode_array`] (a
    /// comma-separated list or a bracketed array literal, disambiguated by a leading `[`) and stored as
    /// a canonical TOML array; [`ConfigStore::get_array`] reads it back.
    Array,
}

impl Kind {
    /// Validate `val` against this kind; `Err(reason)` if it does not match.
    fn check(&self, key: &str, val: &str) -> Result<(), String> {
        match self {
            Kind::Str => Ok(()),
            Kind::Bool => val
                .parse::<bool>()
                .map(|_| ())
                .map_err(|_| format!("`{key}` must be a bool (true/false), got `{val}`")),
            Kind::Int => val
                .parse::<i64>()
                .map(|_| ())
                .map_err(|_| format!("`{key}` must be an integer, got `{val}`")),
            Kind::Enum(vals) => {
                if vals.contains(&val) {
                    Ok(())
                } else {
                    Err(format!("`{key}` must be one of {vals:?}, got `{val}`"))
                }
            }
            // The value must decode as an array<string> in one of the CFG7 encodings.
            Kind::Array => decode_array(val)
                .map(|_| ())
                .map_err(|e| format!("`{key}`: {e}")),
        }
    }
}

/// Decode a `config set` string value for an `array<string>` key into its elements (SPEC-0009 CFG7).
/// The encoding is disambiguated by the **first non-space char**: a leading `[` is a **bracketed array
/// literal** (parsed as a TOML/JSON literal, so quoted elements and an element containing a comma work,
/// e.g. `["a,b","c"]`; an all-bare unquoted `[a, b]` is also accepted as a convenience), anything else is
/// a **comma-separated** list (`a,b,c`). An empty value (or `[]`) is the empty list. Comma/convenience
/// forms trim each element and drop empties; an explicit TOML literal is taken verbatim (so `["a","",
/// "b"]` keeps the empty element). This is the decidable half of CFG7; the tests are its conformance
/// vectors.
pub fn decode_array(val: &str) -> Result<Vec<String>, String> {
    let s = val.trim();
    if s.is_empty() {
        return Ok(Vec::new());
    }
    if s.starts_with('[') {
        // Prefer a real TOML/JSON array literal: it is the only form that can carry a quoted element
        // (and thus an element containing a comma). A successful parse (array of strings, or an error for
        // a non-string element) is authoritative; a parse failure falls through to the unquoted path.
        let literal = format!("__x = {s}")
            .parse::<DocumentMut>()
            .ok()
            .and_then(|doc| {
                doc.get("__x").and_then(|i| i.as_array()).map(|arr| {
                    arr.iter()
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .ok_or_else(|| format!("array element must be a string, got `{v}`"))
                        })
                        .collect::<Result<Vec<String>, String>>()
                })
            });
        if let Some(res) = literal {
            return res;
        }
        // Unquoted convenience `[a, b]`: strip the brackets and comma-split the interior.
        let inner = s
            .strip_prefix('[')
            .and_then(|x| x.strip_suffix(']'))
            .ok_or_else(|| format!("unterminated array literal: `{val}`"))?;
        Ok(split_comma(inner))
    } else {
        Ok(split_comma(s))
    }
}

/// Split a comma-separated list: trim each element, drop empties (so a trailing comma is harmless).
fn split_comma(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// One known key: its dotted name and the [`Kind`] its value must be.
#[derive(Debug, Clone)]
pub struct KeySpec {
    pub key: &'static str,
    pub kind: Kind,
}

/// A consumer-declared schema over a [`ConfigStore`]. Mechanism, not policy: the consumer lists its
/// known keys + kinds; the store validates values on `set`. `reject_unknown` picks the mode: **lenient**
/// (`false`) validates declared keys but allows others (the shared config.toml case), **strict**
/// (`true`) rejects any key not in `keys` (a consumer owning its whole file).
#[derive(Debug, Clone)]
pub struct Schema {
    keys: &'static [KeySpec],
    reject_unknown: bool,
}

impl Schema {
    /// A lenient schema: validate declared keys' values, allow any other key/table.
    pub const fn lenient(keys: &'static [KeySpec]) -> Self {
        Self {
            keys,
            reject_unknown: false,
        }
    }

    /// A strict schema: additionally reject a `set` of any key not declared in `keys`.
    pub const fn strict(keys: &'static [KeySpec]) -> Self {
        Self {
            keys,
            reject_unknown: true,
        }
    }

    /// Validate `key = val`: a declared key's value must match its [`Kind`]; an undeclared key is
    /// rejected only in strict mode.
    fn validate(&self, key: &str, val: &str) -> Result<(), String> {
        match self.keys.iter().find(|k| k.key == key) {
            Some(spec) => spec.kind.check(key, val),
            None if self.reject_unknown => Err(format!("`{key}` is not a known config key")),
            None => Ok(()),
        }
    }

    /// The declared [`Kind`] of `key`, or `None` if `key` is not in the schema.
    fn kind_of(&self, key: &str) -> Option<&Kind> {
        self.keys.iter().find(|k| k.key == key).map(|s| &s.kind)
    }
}

/// The plain-TOML config store a daemon owns and serializes writes to.
pub struct ConfigStore {
    path: PathBuf,
    schema: Option<Schema>,
}

impl ConfigStore {
    /// A store bound to an explicit file (tests, or a daemon that resolves its own path). Permissive:
    /// no schema, any key/value (today's behavior).
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            schema: None,
        }
    }

    /// A store bound to `path` that validates every `set` against `schema` (CAP7).
    pub fn with_schema(path: impl Into<PathBuf>, schema: Schema) -> Self {
        Self {
            path: path.into(),
            schema: Some(schema),
        }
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
    /// created; other keys, tables, and comments in the file are preserved. If a [`Schema`] is attached,
    /// the value is validated against the key's [`Kind`] first (and, in strict mode, the key must be
    /// declared), so an invalid write is rejected before touching the file.
    pub fn set(&self, key: &str, val: &str) -> io::Result<()> {
        let is_array = if let Some(schema) = &self.schema {
            schema
                .validate(key, val)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            matches!(schema.kind_of(key), Some(Kind::Array))
        } else {
            false
        };
        let mut doc = self.load()?;
        if is_array {
            // A schema-declared array<string> is stored as a canonical TOML array (CFG7: flexible
            // input encoding in, one canonical form out), decoded from whichever encoding was given.
            let items =
                decode_array(val).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            set_dotted_array(&mut doc, key, &items)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        } else {
            set_dotted(&mut doc, key, val)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        self.save(&doc)
    }

    /// Read a dotted `key` as an `array<string>` (CFG7). An array item yields its string elements; a
    /// hand-edited **scalar string** is leniently decoded by [`decode_array`] too (so `daemons =
    /// "agentd,hwd"` in a user-edited file still reads as a list); anything else (or unset) is empty.
    pub fn get_array(&self, key: &str) -> io::Result<Vec<String>> {
        Ok(get_dotted_array(&self.load()?, key))
    }

    /// Read a dotted `key` parsed as a typed `T` (CAP7): `Ok(None)` if unset, `Err` if the stored string
    /// does not parse as `T`. Works for any `T: FromStr` (`bool`, `i64`, `String`, a consumer enum).
    pub fn get_as<T>(&self, key: &str) -> io::Result<Option<T>>
    where
        T: std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        match self.get(key)? {
            None => Ok(None),
            Some(s) => s.parse::<T>().map(Some).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("config key `{key}`: {e}"),
                )
            }),
        }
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

    /// Atomic write: render to a sibling temp file, then rename over the target (`CFG4`). A link is
    /// followed first (SPEC-0001 `USE8`), so the rename replaces the file it points at, not the link.
    fn save(&self, doc: &DocumentMut) -> io::Result<()> {
        let path = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp = path.clone();
        tmp.set_extension("toml.tmp");
        std::fs::write(&tmp, doc.to_string())?;
        std::fs::rename(&tmp, &path)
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

/// Like [`set_dotted`] but writes a TOML **array** of strings at the leaf (CFG7 canonical storage).
fn set_dotted_array(doc: &mut DocumentMut, key: &str, items: &[String]) -> Result<(), String> {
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
    let mut arr = toml_edit::Array::new();
    for s in items {
        arr.push(s.as_str());
    }
    tbl.insert(leaf, value(arr));
    Ok(())
}

/// Read the leaf at a dotted `key` as a list of strings: a TOML array yields its string elements; a
/// scalar string is leniently decoded via [`decode_array`]; anything else (or absent) is empty.
fn get_dotted_array(doc: &DocumentMut, key: &str) -> Vec<String> {
    let segs: Vec<&str> = key.split('.').collect();
    let Some((leaf, parents)) = segs.split_last() else {
        return Vec::new();
    };
    let mut tbl = doc.as_table();
    for &seg in parents {
        match tbl.get(seg).and_then(|i| i.as_table()) {
            Some(t) => tbl = t,
            None => return Vec::new(),
        }
    }
    match tbl.get(leaf).and_then(|i| i.as_value()) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Some(Value::String(s)) => decode_array(s.value()).unwrap_or_default(),
        _ => Vec::new(),
    }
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

    #[cfg(unix)]
    #[test]
    fn saving_keeps_a_linked_config_linked() {
        let real = temp_store();
        real.set("kept", "yes").unwrap();
        let link = real.path().with_extension("link.toml");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(real.path(), &link).unwrap();

        ConfigStore::at(&link).set("added", "yes").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(real.get("added").unwrap().as_deref(), Some("yes"));
        assert_eq!(real.get("kept").unwrap().as_deref(), Some("yes"));
        let _ = std::fs::remove_file(&link);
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
        std::fs::write(s.path(), "# user config\n[use]\nenabled = [\"+vscode\"]\n").unwrap();
        s.set("track", "work").unwrap();
        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(text.contains("# user config"), "comment survives: {text}");
        assert!(
            text.contains("enabled = [\"+vscode\"]"),
            "the-use's [use] table survives: {text}"
        );
        assert!(text.contains("track = \"work\""), "new key present: {text}");
    }

    fn temp_store_with(schema: Schema) -> ConfigStore {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "the-config-schema-{}-{n}/config.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        ConfigStore::with_schema(path, schema)
    }

    const SCHEMA_KEYS: &[KeySpec] = &[
        KeySpec {
            key: "autostart",
            kind: Kind::Bool,
        },
        KeySpec {
            key: "track",
            kind: Kind::Str,
        },
        KeySpec {
            key: "level",
            kind: Kind::Int,
        },
        KeySpec {
            key: "channel",
            kind: Kind::Enum(&["release", "dev"]),
        },
        KeySpec {
            key: "daemons",
            kind: Kind::Array,
        },
    ];

    #[test]
    fn lenient_schema_validates_declared_values_but_allows_other_keys() {
        let s = temp_store_with(Schema::lenient(SCHEMA_KEYS));
        // Declared keys are type-checked.
        s.set("autostart", "true").unwrap();
        assert!(s.set("autostart", "yes").is_err(), "bad bool rejected");
        s.set("channel", "dev").unwrap();
        assert!(s.set("channel", "uat").is_err(), "out-of-enum rejected");
        // An UNDECLARED key is allowed (lenient): `the`'s shared config.toml holds foreign tables.
        s.set("use.enabled", "x").unwrap();
        assert_eq!(s.get("use.enabled").unwrap(), Some("x".to_string()));
    }

    #[test]
    fn strict_schema_rejects_unknown_keys() {
        let s = temp_store_with(Schema::strict(SCHEMA_KEYS));
        s.set("track", "work").unwrap();
        let err = s.set("nope", "x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("not a known config key"));
        assert!(s.set("level", "high").is_err(), "bad int still rejected");
    }

    #[test]
    fn invalid_value_is_rejected_before_touching_the_file() {
        let s = temp_store_with(Schema::lenient(SCHEMA_KEYS));
        assert!(s.set("autostart", "nope").is_err());
        assert!(!s.path().exists(), "a rejected set never wrote the file");
    }

    #[test]
    fn get_as_reads_typed_values() {
        let s = temp_store_with(Schema::lenient(SCHEMA_KEYS));
        s.set("autostart", "true").unwrap();
        s.set("level", "7").unwrap();
        assert_eq!(s.get_as::<bool>("autostart").unwrap(), Some(true));
        assert_eq!(s.get_as::<i64>("level").unwrap(), Some(7));
        assert_eq!(s.get_as::<String>("track").unwrap(), None);
        // A value that does not parse as the requested T is an error, not a silent None.
        s.set("track", "notabool").unwrap();
        assert!(s.get_as::<bool>("track").is_err());
    }

    // ---- CFG7 conformance vectors (SPEC-0009): typed array<string> decode + canonical storage ----

    /// The decode grammar: each input encoding -> the same element list.
    #[test]
    fn cfg7_decode_array_vectors() {
        // comma-separated (the common form); trims + drops empties incl. a trailing comma.
        assert_eq!(decode_array("agentd,hwd").unwrap(), ["agentd", "hwd"]);
        assert_eq!(decode_array(" agentd , hwd ").unwrap(), ["agentd", "hwd"]);
        assert_eq!(decode_array("agentd,hwd,").unwrap(), ["agentd", "hwd"]);
        // bracketed TOML/JSON literal (quoted) — the only form that carries a comma-in-value.
        assert_eq!(
            decode_array(r#"["agentd","hwd"]"#).unwrap(),
            ["agentd", "hwd"]
        );
        assert_eq!(decode_array(r#"["a,b","c"]"#).unwrap(), ["a,b", "c"]);
        // an explicit TOML literal keeps an empty element (verbatim), unlike the convenience forms.
        assert_eq!(decode_array(r#"["a","","b"]"#).unwrap(), ["a", "", "b"]);
        // unquoted convenience `[a, b]`.
        assert_eq!(decode_array("[agentd, hwd]").unwrap(), ["agentd", "hwd"]);
        // paths are fine (no commas): name | relative | ~ | absolute entries round-trip.
        assert_eq!(
            decode_array("agentd,./bin/hwd,~/t/d,/usr/local/bin/x").unwrap(),
            ["agentd", "./bin/hwd", "~/t/d", "/usr/local/bin/x"]
        );
        // empty forms -> empty list.
        assert_eq!(decode_array("").unwrap(), Vec::<String>::new());
        assert_eq!(decode_array("[]").unwrap(), Vec::<String>::new());
        // a non-string element in a TOML literal is rejected (array<string>: these parse as integers).
        assert!(
            decode_array("[1, 2]").is_err(),
            "integer elements are not array<string>"
        );
    }

    /// `set` of an Array key stores a CANONICAL TOML array regardless of the input encoding, and
    /// `get_array` reads it back (persisted on disk, not in memory).
    #[test]
    fn cfg7_array_set_stores_canonical_toml_and_get_array_reads_it() {
        let s = temp_store_with(Schema::lenient(SCHEMA_KEYS));
        // comma input -> canonical TOML array on disk.
        s.set("daemons", "agentd,hwd").unwrap();
        let text = std::fs::read_to_string(s.path()).unwrap();
        assert!(
            text.contains(r#"daemons = ["agentd", "hwd"]"#),
            "stored canonically as a TOML array: {text}"
        );
        assert_eq!(s.get_array("daemons").unwrap(), ["agentd", "hwd"]);
        // a fresh store reads the persisted array.
        assert_eq!(
            ConfigStore::with_schema(s.path(), Schema::lenient(SCHEMA_KEYS))
                .get_array("daemons")
                .unwrap(),
            ["agentd", "hwd"]
        );
        // the bracketed-literal encoding yields the identical stored array.
        s.set("daemons", r#"["agentd","hwd"]"#).unwrap();
        assert_eq!(s.get_array("daemons").unwrap(), ["agentd", "hwd"]);
    }

    /// `get_array` leniently decodes a hand-edited SCALAR string value too (CFG7 read tolerance).
    #[test]
    fn cfg7_get_array_tolerates_a_hand_edited_scalar_string() {
        let s = temp_store();
        std::fs::create_dir_all(s.path().parent().unwrap()).unwrap();
        std::fs::write(s.path(), "daemons = \"agentd,hwd\"\n").unwrap();
        assert_eq!(s.get_array("daemons").unwrap(), ["agentd", "hwd"]);
    }

    /// An empty value clears an Array key to an empty TOML array.
    #[test]
    fn cfg7_array_empty_is_empty_list() {
        let s = temp_store_with(Schema::lenient(SCHEMA_KEYS));
        s.set("daemons", "agentd").unwrap();
        s.set("daemons", "").unwrap();
        assert_eq!(s.get_array("daemons").unwrap(), Vec::<String>::new());
    }
}
