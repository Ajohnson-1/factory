//! Load + validate + SHA-256 pin-check a directory of profiles.
//!
//! Layout (the plan's `modulation/` tree):
//!
//! ```text
//! <profile_dir>/
//!   lock.toml            # [profiles] "<file>.json" = "<sha256 hex>"
//!   profiles/
//!     <id>.json          # one ModulationProfile per file
//! ```
//!
//! # Trust model (mechanical, per the repo doctrine)
//!
//! The lock is a file-integrity manifest. For every `profiles/*.json` the
//! loader reads the raw bytes, hashes them, and **refuses to parse the file
//! unless its hash matches the pin recorded for that file name**. An
//! unpinned file is a hard failure — never a trust-by-omission — and a pin
//! mismatch is a hard failure. Only after a file's bytes are proven to be the
//! pinned bytes is it deserialized, so the loader never parses content that
//! has not been verified against the lock: every profile the registry hands
//! out is byte-identical to what a human pinned.
//!
//! Profile ids must be unique across the loaded set; a duplicate is a hard
//! failure (the resolver could not report which profile matched).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::profile::{ModulationProfile, PROFILE_SCHEMA};

/// The lock file: `profile file name -> SHA-256 hex of the file's bytes`.
///
/// Keyed by file name (not `profile_id`) so the pin can be verified *before*
/// the file is parsed — the file name is the only fact available from the
/// directory listing, and keying on it makes verify-before-parse possible.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lock {
    pub pins: BTreeMap<String, String>,
}

/// The `lock.toml` wire shape: a single `[profiles]` table. Strict — an
/// invented top-level table (or a `[profile]` typo) is a parse failure, never
/// a silently empty pin set.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LockFile {
    #[serde(default)]
    profiles: BTreeMap<String, String>,
}

impl Lock {
    /// Read + parse `lock.toml`. A missing or malformed lock is a hard
    /// failure: with no lock, no profile can be proven, so nothing loads.
    pub fn read(path: &Path) -> Result<Lock, LoadError> {
        let text = std::fs::read_to_string(path).map_err(|e| LoadError::LockRead {
            path: path.to_path_buf(),
            source: e,
        })?;
        let file = toml::from_str::<LockFile>(&text).map_err(|e| LoadError::LockParse {
            path: path.to_path_buf(),
            source: e,
        })?;
        Ok(Lock {
            pins: file.profiles,
        })
    }

    /// The pin recorded for `file_name`, if any.
    pub fn pin_for(&self, file_name: &str) -> Option<&str> {
        self.pins.get(file_name).map(String::as_str)
    }
}

/// SHA-256 hex of `bytes` — the same discipline as `factory_core::plan::
/// hash_body` (lowercase hex, no separators), so a pin is comparable to any
/// other content hash in the factory.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Load every profile under `profile_dir/profiles/*.json`, verifying each
/// against `profile_dir/lock.toml` before parsing it.
///
/// Returns the profiles in deterministic (file-name) order. Every failure
/// mode is fatal: the caller must not fall back to "load what parsed" — a
/// registry with a hole in it is a registry that cannot be trusted.
pub fn load(profile_dir: &Path) -> Result<Vec<ModulationProfile>, LoadError> {
    let lock = Lock::read(&profile_dir.join("lock.toml"))?;
    let profiles_dir = profile_dir.join("profiles");

    let mut entries: Vec<PathBuf> = std::fs::read_dir(&profiles_dir)
        .map_err(|e| LoadError::DirRead {
            path: profiles_dir.clone(),
            source: e,
        })?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    // Deterministic order: the resolver reports first-match, and a stable
    // file order keeps that match stable across loads.
    entries.sort();

    if entries.is_empty() {
        return Err(LoadError::NoProfiles { path: profiles_dir });
    }

    let mut profiles = Vec::with_capacity(entries.len());
    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();

    for path in entries {
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        // 1. Read the raw bytes and verify the pin BEFORE parsing anything.
        let bytes = std::fs::read(&path).map_err(|e| LoadError::ProfileRead {
            path: path.clone(),
            source: e,
        })?;
        let actual = sha256_hex(&bytes);
        match lock.pin_for(&file_name) {
            None => {
                return Err(LoadError::PinMissing {
                    path: path.clone(),
                    file_name,
                })
            }
            Some(expected) if expected != actual => {
                return Err(LoadError::PinMismatch {
                    path: path.clone(),
                    expected: expected.to_string(),
                    actual,
                })
            }
            Some(_) => {} // pinned bytes confirmed; safe to parse
        }

        // 2. Parse the verified bytes (from_slice validates UTF-8 + schema).
        let profile: ModulationProfile =
            serde_json::from_slice(&bytes).map_err(|e| LoadError::ProfileParse {
                path: path.clone(),
                source: e,
            })?;

        // 3. Validate the wire schema id + identity.
        if profile.schema != PROFILE_SCHEMA {
            return Err(LoadError::SchemaMismatch {
                path: path.clone(),
                got: profile.schema.clone(),
            });
        }
        if profile.profile_id.trim().is_empty() {
            return Err(LoadError::EmptyProfileId { path: path.clone() });
        }
        if let Some(first) = seen.get(&profile.profile_id) {
            return Err(LoadError::DuplicateProfileId {
                profile_id: profile.profile_id.clone(),
                first: first.clone(),
                second: path.clone(),
            });
        }
        seen.insert(profile.profile_id.clone(), path.clone());

        profiles.push(profile);
    }

    Ok(profiles)
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("modulation dir {}: {source}", path.display())]
    DirRead {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("lock {}: {source}", path.display())]
    LockRead {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("lock {} is not valid TOML: {source}", path.display())]
    LockParse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("no *.json profiles found in {} — an empty registry is a failure, not a dark launch", path.display())]
    NoProfiles { path: PathBuf },
    #[error("profile {}: {source}", path.display())]
    ProfileRead {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("profile {} is not valid UTF-8 / JSON for the v1 schema: {source}", path.display())]
    ProfileParse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("profile file {} has no SHA-256 pin in the lock — refusing to trust an unpinned profile", path.display())]
    PinMissing { path: PathBuf, file_name: String },
    #[error(
        "profile {} does not match its pin: lock says {expected}, file hashes to {actual}",
        path.display()
    )]
    PinMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("profile {}: schema {got:?} is not {expected:?}", path.display(), expected = PROFILE_SCHEMA)]
    SchemaMismatch { path: PathBuf, got: String },
    #[error("profile {}: empty profile_id", path.display())]
    EmptyProfileId { path: PathBuf },
    #[error("duplicate profile_id {profile_id:?}: {} and {}", first.display(), second.display())]
    DuplicateProfileId {
        profile_id: String,
        first: PathBuf,
        second: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal valid profile, serialized the way a hand-authored file looks.
    fn profile_json(profile_id: &str) -> String {
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": PROFILE_SCHEMA,
            "profile_id": profile_id,
            "version": 1,
            "match": { "roles": [], "models": [] },
            "sections": [],
            "gates": [],
            "provenance": { "source": "test" }
        }))
        .expect("test profile serializes")
    }

    /// Lay out a temp `modulation/` tree with the given (file name -> content)
    /// profiles and a lock pinning each with its true hash. Returns the dir.
    fn tree_with_pins(dir: &Path, profiles: &[(&str, String)]) {
        std::fs::create_dir_all(dir.join("profiles")).expect("mkdir profiles");
        let mut pins = String::from("[profiles]\n");
        for (name, content) in profiles {
            std::fs::write(dir.join("profiles").join(name), content.as_bytes())
                .expect("write profile");
            pins.push_str(&format!(
                "{name:?} = {:?}\n",
                sha256_hex(content.as_bytes())
            ));
        }
        std::fs::write(dir.join("lock.toml"), pins).expect("write lock");
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("factory-modulation-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn loads_a_pinned_valid_profile() {
        let dir = tmpdir("ok");
        tree_with_pins(&dir, &[("alpha.json", profile_json("alpha"))]);

        let profiles = load(&dir).expect("pinned valid profile loads");
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].profile_id, "alpha");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_mismatch_is_fatal() {
        let dir = tmpdir("mismatch");
        std::fs::create_dir_all(dir.join("profiles")).expect("mkdir");
        std::fs::write(
            dir.join("lock.toml"),
            "[profiles]\n\"alpha.json\" = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
        )
        .expect("write lock");
        std::fs::write(
            dir.join("profiles").join("alpha.json"),
            profile_json("alpha"),
        )
        .expect("write profile");

        let err = load(&dir).unwrap_err();
        assert!(
            matches!(err, LoadError::PinMismatch { .. }),
            "expected PinMismatch, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unpinned_profile_is_fatal() {
        let dir = tmpdir("unpinned");
        std::fs::create_dir_all(dir.join("profiles")).expect("mkdir");
        std::fs::write(dir.join("lock.toml"), "[profiles]\n").expect("write lock");
        std::fs::write(
            dir.join("profiles").join("alpha.json"),
            profile_json("alpha"),
        )
        .expect("write profile");

        let err = load(&dir).unwrap_err();
        assert!(
            matches!(err, LoadError::PinMissing { .. }),
            "expected PinMissing, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invented_field_is_fatal() {
        let dir = tmpdir("invented");
        let mut content = profile_json("alpha");
        content.insert_str(content.find('{').unwrap() + 1, "\"colour\": \"red\",");
        tree_with_pins(&dir, &[("alpha.json", content)]);

        let err = load(&dir).unwrap_err();
        assert!(
            matches!(err, LoadError::ProfileParse { .. }),
            "expected ProfileParse, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_schema_is_fatal() {
        let dir = tmpdir("schema");
        let content = serde_json::to_string(&serde_json::json!({
            "schema": "some-other-schema/v9",
            "profile_id": "alpha",
            "version": 1,
            "match": {},
            "provenance": { "source": "t" }
        }))
        .expect("serializes");
        tree_with_pins(&dir, &[("alpha.json", content)]);

        let err = load(&dir).unwrap_err();
        assert!(
            matches!(err, LoadError::SchemaMismatch { .. }),
            "expected SchemaMismatch, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_profile_id_is_fatal() {
        let dir = tmpdir("dup");
        tree_with_pins(
            &dir,
            &[
                ("a.json", profile_json("same")),
                ("b.json", profile_json("same")),
            ],
        );

        let err = load(&dir).unwrap_err();
        assert!(
            matches!(err, LoadError::DuplicateProfileId { .. }),
            "expected DuplicateProfileId, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_profiles_dir_is_fatal() {
        let dir = tmpdir("empty");
        std::fs::create_dir_all(dir.join("profiles")).expect("mkdir");
        std::fs::write(dir.join("lock.toml"), "[profiles]\n").expect("write lock");

        let err = load(&dir).unwrap_err();
        assert!(
            matches!(err, LoadError::NoProfiles { .. }),
            "expected NoProfiles, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_hex_matches_known_vectors() {
        // Stability vectors: the pin format must never drift.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn load_is_deterministic_in_file_order() {
        let dir = tmpdir("order");
        tree_with_pins(
            &dir,
            &[("z.json", profile_json("z")), ("a.json", profile_json("a"))],
        );
        let profiles = load(&dir).expect("loads");
        assert_eq!(profiles[0].profile_id, "a");
        assert_eq!(profiles[1].profile_id, "z");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
