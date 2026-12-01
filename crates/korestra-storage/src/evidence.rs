// SPDX-License-Identifier: Apache-2.0
//! Filesystem evidence object store.
//!
//! Content-addressed, recoverable blob storage backing
//! `source_revisions.object_ref` (`<name>-obj://sha256/<hex>`).
//!
//! Layout under `<root>/` (root itself mode 0700):
//! - `objects/<aa>/<bb>/<full-hex>` — immutable final blobs, mode 0600.
//! - `staging/<hex>.tmp-<unique>` — in-flight writes; leftovers mean a crash
//!   between blob write and ledger commit and are completed by [`recover`].
//! - `quarantine/<name>` — staging files whose bytes do not match their name
//!   hash; moved aside for inspection, never silently deleted.
//!
//! Recoverable protocol: `stage` (write + fsync staging file) then `commit`
//! (atomic rename into place + fsync parent dir). [`put`] is stage+commit.
//! Object paths are derived ONLY from the validated hex digest, never from
//! caller strings, so path traversal is impossible by construction.
//!
//! No secret material ever flows through this module; errors carry digests
//! and paths only.

use korestra_domain::{parse_object_ref, EvidenceObjectRef, ObjectRefError};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, thiserror::Error)]
pub enum EvidenceStoreError {
    #[error("evidence store io: {0}")]
    Io(String),
    #[error("invalid object ref")]
    InvalidRef(#[from] ObjectRefError),
    #[error("object bytes do not match recorded hash for {expected}")]
    CorruptHash { expected: String, actual: String },
    #[error("object not found: {0}")]
    NotFound(String),
    #[error("evidence root is not a usable directory: {0}")]
    RootInvalid(String),
}

impl EvidenceStoreError {
    fn io(path: &Path, err: std::io::Error) -> Self {
        Self::Io(format!("{}: {err}", path.display()))
    }
}

/// Content-addressed evidence object store rooted at a private directory.
#[derive(Debug, Clone)]
pub struct EvidenceStore {
    root: PathBuf,
    staging_dir: PathBuf,
    objects_dir: PathBuf,
    quarantine_dir: PathBuf,
}

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Outcome of a [`EvidenceStore::recover`] pass over leftover staging files.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// Staging blobs promoted to final objects (hex digests).
    pub promoted: Vec<String>,
    /// Staging blobs identical to an existing final object (staging removed).
    pub deduped: u32,
    /// Staging blobs moved to quarantine (hex or file name).
    pub quarantined: Vec<String>,
    /// Staging entries still present after the pass (foreign files).
    pub staging_remaining: usize,
}

impl EvidenceStore {
    /// Open (creating) the store at `root`, enforcing private permissions.
    pub fn open(root: &Path) -> Result<Self, EvidenceStoreError> {
        if root.as_os_str().is_empty() {
            return Err(EvidenceStoreError::RootInvalid("<empty>".into()));
        }
        if root.exists() && !root.is_dir() {
            return Err(EvidenceStoreError::RootInvalid(root.display().to_string()));
        }
        let staging_dir = root.join("staging");
        let objects_dir = root.join("objects");
        let quarantine_dir = root.join("quarantine");
        for dir in [root, &staging_dir, &objects_dir, &quarantine_dir] {
            fs::create_dir_all(dir).map_err(|e| EvidenceStoreError::io(dir, e))?;
            // Explicit chmod: umask must not leave group/other bits set.
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| EvidenceStoreError::io(dir, e))?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            staging_dir,
            objects_dir,
            quarantine_dir,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// SHA-256 hex digest of bytes (the content address).
    pub fn digest(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    fn final_path(&self, hex: &str) -> PathBuf {
        self.objects_dir.join(&hex[0..2]).join(&hex[2..4]).join(hex)
    }

    /// Stage bytes durably (write + fsync) without publishing.
    /// A crash after this point is completed later by [`recover`].
    pub fn stage(&self, bytes: &[u8]) -> Result<StagedObject, EvidenceStoreError> {
        let hex = Self::digest(bytes);
        let uniq = STAGE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let name = format!(
            "{hex}.tmp-{}-{uniq}",
            std::process::id(),
            uniq = uniq,
            // pid included for multi-process debuggability; counter for uniqueness
        );
        let path = self.staging_dir.join(&name);
        fs::write(&path, bytes).map_err(|e| EvidenceStoreError::io(&path, e))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .map_err(|e| EvidenceStoreError::io(&path, e))?;
        // Durability before commit: the staging file must survive a crash.
        let f = fs::File::open(&path).map_err(|e| EvidenceStoreError::io(&path, e))?;
        f.sync_all().map_err(|e| EvidenceStoreError::io(&path, e))?;
        drop(f);
        Ok(StagedObject {
            sha256_hex: hex,
            path,
        })
    }

    /// Atomically publish a staged object; idempotent for identical bytes.
    pub fn commit(&self, staged: &StagedObject) -> Result<EvidenceObjectRef, EvidenceStoreError> {
        self.commit_inner(staged, None)
    }

    /// Commit with an injectable rename failure (fault-injection seam for the
    /// ENOSPC negative test). `rename_err` is returned instead of renaming.
    fn commit_inner(
        &self,
        staged: &StagedObject,
        rename_err: Option<std::io::ErrorKind>,
    ) -> Result<EvidenceObjectRef, EvidenceStoreError> {
        // Reconstruct via the canonical prefix constant to avoid drift.
        let obj_ref = parse_object_ref(&format!(
            "{}{}",
            EvidenceObjectRef::scheme_prefix(),
            staged.sha256_hex
        ))?;
        let dest = self.final_path(&staged.sha256_hex);
        if dest.exists() {
            // Immutable address: existing bytes must match; never overwrite.
            let current = fs::read(&dest).map_err(|e| EvidenceStoreError::io(&dest, e))?;
            let actual = Self::digest(&current);
            if actual != staged.sha256_hex {
                return Err(EvidenceStoreError::CorruptHash {
                    expected: staged.sha256_hex.clone(),
                    actual,
                });
            }
            let _ = fs::remove_file(&staged.path);
            return Ok(obj_ref);
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| EvidenceStoreError::io(parent, e))?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
                .map_err(|e| EvidenceStoreError::io(parent, e))?;
            // Fan-out level may also need private bits.
            if let Some(grand) = parent.parent() {
                if grand != self.objects_dir {
                    let _ = fs::set_permissions(grand, fs::Permissions::from_mode(0o700));
                }
            }
        }
        if let Some(kind) = rename_err {
            return Err(EvidenceStoreError::io(
                &dest,
                std::io::Error::new(kind, "injected rename fault"),
            ));
        }
        fs::rename(&staged.path, &dest).map_err(|e| EvidenceStoreError::io(&dest, e))?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))
            .map_err(|e| EvidenceStoreError::io(&dest, e))?;
        // Best-effort parent fsync so the rename itself survives a crash.
        if let Some(parent) = dest.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                if let Err(e) = dir.sync_all() {
                    tracing::warn!("evidence store: parent fsync failed: {e}");
                }
            }
        }
        Ok(obj_ref)
    }

    /// Stage + commit in one call.
    pub fn put(&self, bytes: &[u8]) -> Result<EvidenceObjectRef, EvidenceStoreError> {
        let staged = self.stage(bytes)?;
        self.commit(&staged)
    }

    /// True when a final object exists for the ref (presence only, no read).
    pub fn exists(&self, obj_ref: &EvidenceObjectRef) -> bool {
        self.final_path(&obj_ref.sha256_hex).is_file()
    }

    /// Read and hash-verify the object. Corrupt bytes are never returned.
    pub fn get(&self, obj_ref: &EvidenceObjectRef) -> Result<Vec<u8>, EvidenceStoreError> {
        let path = self.final_path(&obj_ref.sha256_hex);
        // Defense in depth: the derived path must stay under objects_dir even
        // though hex was validated at parse time.
        if !path.starts_with(&self.objects_dir) {
            return Err(EvidenceStoreError::InvalidRef(ObjectRefError::Traversal));
        }
        let bytes = fs::read(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                EvidenceStoreError::NotFound(obj_ref.sha256_hex.clone())
            } else {
                EvidenceStoreError::io(&path, e)
            }
        })?;
        let actual = Self::digest(&bytes);
        if actual != obj_ref.sha256_hex {
            return Err(EvidenceStoreError::CorruptHash {
                expected: obj_ref.sha256_hex.clone(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// Parse a caller-supplied ref string (rejects traversal) then read.
    pub fn get_by_str(&self, s: &str) -> Result<Vec<u8>, EvidenceStoreError> {
        let obj_ref = parse_object_ref(s)?;
        self.get(&obj_ref)
    }

    /// Complete interrupted puts: promote valid leftovers, dedupe identical
    /// ones, quarantine hash-mismatched ones. Never deletes evidence bytes
    /// except identical staging duplicates of a verified final object.
    pub fn recover(&self) -> Result<RecoveryReport, EvidenceStoreError> {
        let mut report = RecoveryReport::default();
        let entries = fs::read_dir(&self.staging_dir)
            .map_err(|e| EvidenceStoreError::io(&self.staging_dir, e))?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some((hex, _)) = name.split_once(".tmp-") else {
                // Foreign file: leave alone, count as remaining.
                report.staging_remaining += 1;
                continue;
            };
            if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                self.quarantine(&entry.path(), &name, &mut report)?;
                continue;
            }
            let hex_lc = hex.to_lowercase();
            let bytes = match fs::read(entry.path()) {
                Ok(b) => b,
                Err(_) => {
                    report.staging_remaining += 1;
                    continue;
                }
            };
            if Self::digest(&bytes) != hex_lc {
                self.quarantine(&entry.path(), &hex_lc, &mut report)?;
                continue;
            }
            let dest = self.final_path(&hex_lc);
            if dest.exists() {
                // Final present: verify it before dropping the duplicate.
                match fs::read(&dest) {
                    Ok(current) if Self::digest(&current) == hex_lc => {
                        let _ = fs::remove_file(entry.path());
                        report.deduped += 1;
                    }
                    _ => {
                        // Final is corrupt; staging copy is evidence — quarantine it.
                        self.quarantine(&entry.path(), &hex_lc, &mut report)?;
                    }
                }
                continue;
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| EvidenceStoreError::io(parent, e))?;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
            match fs::rename(entry.path(), &dest) {
                Ok(()) => {
                    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
                    report.promoted.push(hex_lc);
                }
                Err(_) => {
                    report.staging_remaining += 1;
                }
            }
        }
        Ok(report)
    }

    fn quarantine(
        &self,
        path: &Path,
        label: &str,
        report: &mut RecoveryReport,
    ) -> Result<(), EvidenceStoreError> {
        let uniq = STAGE_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dest = self.quarantine_dir.join(format!(
            "quarantined-{uniq}-{}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        // Best effort: if even the move fails, leave the file and count it.
        match fs::rename(path, &dest) {
            Ok(()) => {
                report.quarantined.push(label.to_string());
                Ok(())
            }
            Err(_) => {
                report.staging_remaining += 1;
                Ok(())
            }
        }
    }
}

/// Durably staged (not yet published) evidence bytes.
#[derive(Debug, Clone)]
pub struct StagedObject {
    pub sha256_hex: String,
    path: PathBuf,
}

impl StagedObject {
    pub fn sha256_hex(&self) -> &str {
        &self.sha256_hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "korestra-evidence-{}-{}-{}",
            tag,
            std::process::id(),
            STAGE_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn put_get_roundtrips_exact_bytes() {
        let root = tmp_root("roundtrip");
        let store = EvidenceStore::open(&root).unwrap();
        let bytes = b"exact source bytes: line1\nline2\n\x00\xff binary";
        let obj_ref = store.put(bytes).unwrap();
        assert!(store.exists(&obj_ref));
        assert_eq!(store.get(&obj_ref).unwrap(), bytes);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn put_is_idempotent_for_identical_bytes() {
        let root = tmp_root("idempotent");
        let store = EvidenceStore::open(&root).unwrap();
        let a = store.put(b"same bytes").unwrap();
        let b = store.put(b"same bytes").unwrap();
        assert_eq!(a, b);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn private_permissions_on_root_objects_and_files() {
        let root = tmp_root("perms");
        let store = EvidenceStore::open(&root).unwrap();
        let obj_ref = store.put(b"private").unwrap();
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("staging")), 0o700);
        assert_eq!(mode(&root.join("objects")), 0o700);
        assert_eq!(mode(&store.final_path(&obj_ref.sha256_hex)), 0o600);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn get_rejects_traversal_without_touching_filesystem() {
        let root = tmp_root("traversal");
        let store = EvidenceStore::open(&root).unwrap();
        // Canonical valid ref for control.
        let hex = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        for evil in [
            "file:///etc/passwd".to_string(),
            format!(
                "{label}-obj://sha256/{hex}/../evil",
                label = korestra_domain::stored::label()
            ),
            format!(
                "{}-obj://sha256/../../etc/passwd",
                korestra_domain::stored::label()
            )
            .to_string(),
            format!("{}-obj://sha256/", korestra_domain::stored::label()).to_string(),
        ] {
            assert!(
                store.get_by_str(&evil).is_err(),
                "{evil:?} must be rejected"
            );
        }
        // No quarantine/staging side effects from rejected reads.
        assert!(store.recover().unwrap().promoted.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn get_detects_corrupt_bytes() {
        let root = tmp_root("corrupt");
        let store = EvidenceStore::open(&root).unwrap();
        let obj_ref = store.put(b"pristine bytes").unwrap();
        // Flip a byte behind the store's back (bitrot / disk fault).
        let path = store.final_path(&obj_ref.sha256_hex);
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 0xff;
        fs::write(&path, &bytes).unwrap();
        let err = store.get(&obj_ref).unwrap_err();
        assert!(
            matches!(err, EvidenceStoreError::CorruptHash { .. }),
            "expected CorruptHash, got {err:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn crash_between_stage_and_commit_is_recovered() {
        let root = tmp_root("crash");
        let store = EvidenceStore::open(&root).unwrap();
        let bytes = b"bytes written before the crash";
        // Simulate crash: stage durably, never commit.
        let staged = store.stage(bytes).unwrap();
        drop(staged);
        let report = store.recover().unwrap();
        assert_eq!(report.promoted.len(), 1);
        let hex = report.promoted[0].clone();
        let obj_ref =
            parse_object_ref(&format!("{}{hex}", EvidenceObjectRef::scheme_prefix())).unwrap();
        assert_eq!(store.get(&obj_ref).unwrap(), bytes);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_write_leaves_staging_for_later_recovery() {
        // Simulates a fault between stage and commit: `commit_inner` is
        // injected with an ENOSPC rename failure so the staging copy
        // provably survives; `recover` then publishes it.
        // (A mode-based read-only fault is not used: rename into a 0500 dir
        // still succeeds for the owner on Linux, so it cannot model ENOSPC.)
        let root = tmp_root("diskfull");
        let store = EvidenceStore::open(&root).unwrap();
        let bytes = b"recoverable after fault";
        let staged = store.stage(bytes).unwrap();
        let hex = staged.sha256_hex().to_string();
        // Fault injection: rename fails with ENOSPC.
        let failed = store.commit_inner(&staged, Some(std::io::ErrorKind::StorageFull));
        assert!(failed.is_err(), "injected ENOSPC fault must fail commit");
        // Staging file survived the fault (commit only renames on success).
        assert!(
            staged.path.exists(),
            "staging copy must survive a failed commit"
        );
        // Once the fault clears, recovery publishes the staged bytes.
        let report = store.recover().unwrap();
        assert!(
            report.promoted.contains(&hex) || report.deduped == 1,
            "staged bytes must be recoverable, got {report:?}"
        );
        let obj_ref =
            parse_object_ref(&format!("{}{hex}", EvidenceObjectRef::scheme_prefix())).unwrap();
        assert_eq!(store.get(&obj_ref).unwrap(), bytes);
        // And the production path still works after the fault clears.
        let staged3 = store.stage(bytes).unwrap();
        let ok = store.commit(&staged3).unwrap();
        assert_eq!(ok.sha256_hex, hex);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_staging_is_quarantined_never_deleted() {
        let root = tmp_root("quarantine");
        let store = EvidenceStore::open(&root).unwrap();
        // Attacker/fault: staging file whose name hash mismatches its bytes.
        let bad_hex = "0".repeat(64);
        let bad_path = store.staging_dir.join(format!("{bad_hex}.tmp-999"));
        fs::write(&bad_path, b"these bytes do not match the name").unwrap();
        let report = store.recover().unwrap();
        assert_eq!(report.quarantined.len(), 1);
        assert!(!bad_path.exists());
        // Bytes preserved under quarantine for inspection.
        let kept: Vec<PathBuf> = fs::read_dir(&store.quarantine_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(
            fs::read(&kept[0]).unwrap(),
            b"these bytes do not match the name"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn open_rejects_file_as_root() {
        let root = tmp_root("fileroot");
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        fs::write(&root, b"i am a file").unwrap();
        assert!(matches!(
            EvidenceStore::open(&root).unwrap_err(),
            EvidenceStoreError::RootInvalid(_)
        ));
        let _ = fs::remove_file(&root);
    }

    #[test]
    fn missing_object_is_not_found_not_corrupt() {
        let root = tmp_root("notfound");
        let store = EvidenceStore::open(&root).unwrap();
        let hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let obj_ref =
            parse_object_ref(&format!("{}{hex}", EvidenceObjectRef::scheme_prefix())).unwrap();
        assert!(matches!(
            store.get(&obj_ref).unwrap_err(),
            EvidenceStoreError::NotFound(_)
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn error_strings_carry_no_secret_material() {
        // Defense assertion: digests/paths are safe to log; there is no
        // channel here by which secret bytes could enter an error.
        let root = tmp_root("redact");
        let store = EvidenceStore::open(&root).unwrap();
        let err = store
            .get_by_str(&format!(
                "{}-obj://sha256/../../etc/passwd",
                korestra_domain::stored::label()
            ))
            .unwrap_err();
        let rendered = format!("{err:?}");
        assert!(!rendered.contains("passwd"));
        let _ = fs::remove_dir_all(&root);
    }
}
