// SPDX-License-Identifier: Apache-2.0
//! The shared object namespace.
//!
//! Evidence bytes in local mode live in a 0700 directory belonging to one
//! operator, and the filesystem is the access control. A shared deployment
//! has many people and one store, so two guarantees have to be built rather
//! than inherited:
//!
//! 1. **Access is authorized independently of the ledger.** Knowing (or
//!    guessing) an object key is not permission to read it. A read needs a
//!    signed grant naming the tenant, the object and an expiry, and the
//!    signature is checked before a byte is opened.
//! 2. **A namespace is cryptographic, not just a path.** Each tenant's
//!    objects are sealed with a key derived from that tenant's id. A path
//!    traversal, a restore into the wrong directory or a misrouted request
//!    yields ciphertext that will not open — the AEAD tag fails rather than
//!    returning another tenant's plaintext.
//!
//! What this is NOT: a hosted object store. The adapter here is filesystem
//! backed. S3/GCS adapters would implement the same `ObjectStore` trait and
//! are not written or tested.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
// `Mac::new_from_slice` and `KeyInit::new_from_slice` share a name; the HMAC
// one is always meant here and is spelled out at each call site.
use hmac::{Hmac, Mac};
use korestra_domain::TenantId;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    #[error("io at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("object not found")]
    NotFound,
    #[error("object could not be opened with this tenant's key")]
    WrongNamespace,
    #[error("grant is not valid for this object")]
    BadSignature,
    #[error("grant expired at {0}")]
    Expired(i64),
    #[error("malformed object key")]
    MalformedKey,
    #[error("master key must be at least 32 bytes")]
    WeakMasterKey,
}

/// A signed, expiring permission to read one object.
///
/// Deliberately not "a URL that works": the grant names the tenant AND the
/// object AND an expiry, and all three are covered by the signature, so a
/// grant for one object cannot be edited into a grant for another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectGrant {
    pub tenant: TenantId,
    pub digest: String,
    pub expires_at: i64,
    pub signature: String,
}

impl ObjectGrant {
    /// Render as a relative URL a client can fetch.
    pub fn to_url(&self) -> String {
        format!(
            "/api/v1/objects/{}/{}?exp={}&sig={}",
            self.tenant, self.digest, self.expires_at, self.signature
        )
    }
}

/// The storage port. One implementation here; a hosted one would go beside it.
pub trait ObjectStore: Send + Sync {
    fn put(&self, tenant: TenantId, bytes: &[u8]) -> Result<String, ObjectError>;
    fn get(&self, tenant: TenantId, digest: &str) -> Result<Vec<u8>, ObjectError>;
    fn delete(&self, tenant: TenantId, digest: &str) -> Result<(), ObjectError>;
}

/// Filesystem-backed, per-tenant-sealed object store.
pub struct FsObjectStore {
    root: PathBuf,
    master_key: Vec<u8>,
}

/// `Debug` prints the root and nothing else: the master key seals every
/// tenant's objects, and a struct that derives `Debug` over it is one
/// `tracing::debug!` away from putting it in a log.
impl std::fmt::Debug for FsObjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsObjectStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl FsObjectStore {
    /// `master_key` seals every object and signs every grant. It comes from
    /// the OS keychain or the deployment's secret manager; it is never
    /// written into the ledger, a log or an archive manifest.
    pub fn new(root: impl Into<PathBuf>, master_key: &[u8]) -> Result<Self, ObjectError> {
        if master_key.len() < 32 {
            return Err(ObjectError::WeakMasterKey);
        }
        Ok(Self {
            root: root.into(),
            master_key: master_key.to_vec(),
        })
    }

    /// Per-tenant content key. Derived, never stored: losing the master key
    /// loses every tenant's objects, and that is the intended blast radius.
    fn tenant_key(&self, tenant: TenantId) -> Key {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.master_key)
            .expect("hmac accepts any key length");
        mac.update(format!("{}-object-key-v1:", korestra_domain::stored::label()).as_bytes());
        mac.update(tenant.as_uuid().as_bytes());
        let bytes = mac.finalize().into_bytes();
        let mut key = Key::default();
        key.copy_from_slice(&bytes);
        key
    }

    /// Reject anything that is not a lowercase hex digest before it reaches
    /// the filesystem: `..` and `/` never become path components.
    fn validate_digest(digest: &str) -> Result<(), ObjectError> {
        if digest.len() != 64
            || !digest
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(ObjectError::MalformedKey);
        }
        Ok(())
    }

    fn path_for(&self, tenant: TenantId, digest: &str) -> Result<PathBuf, ObjectError> {
        Self::validate_digest(digest)?;
        Ok(self
            .root
            .join(tenant.to_string())
            .join(&digest[..2])
            .join(digest))
    }

    /// Sign a time-limited grant for one object.
    pub fn grant(
        &self,
        tenant: TenantId,
        digest: &str,
        ttl_secs: i64,
        now: i64,
    ) -> Result<ObjectGrant, ObjectError> {
        Self::validate_digest(digest)?;
        let expires_at = now + ttl_secs;
        Ok(ObjectGrant {
            tenant,
            digest: digest.to_string(),
            expires_at,
            signature: self.sign(tenant, digest, expires_at),
        })
    }

    fn sign(&self, tenant: TenantId, digest: &str, expires_at: i64) -> String {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.master_key)
            .expect("hmac accepts any key length");
        mac.update(b"korestra-object-grant-v1:");
        mac.update(tenant.as_uuid().as_bytes());
        mac.update(digest.as_bytes());
        mac.update(expires_at.to_be_bytes().as_slice());
        hex::encode(mac.finalize().into_bytes())
    }

    /// Verify a presented grant. Expiry is checked, and the signature is
    /// compared in constant time so a caller cannot learn a correct prefix by
    /// timing repeated attempts.
    pub fn verify_grant(&self, grant: &ObjectGrant, now: i64) -> Result<(), ObjectError> {
        Self::validate_digest(&grant.digest)?;
        let expected = self.sign(grant.tenant, &grant.digest, grant.expires_at);
        use subtle::ConstantTimeEq;
        if expected
            .as_bytes()
            .ct_eq(grant.signature.as_bytes())
            .unwrap_u8()
            != 1
        {
            return Err(ObjectError::BadSignature);
        }
        // Expiry is checked AFTER the signature so an attacker cannot use the
        // error to distinguish "this object exists but your grant is old"
        // from "your signature is wrong" for an object they never had.
        if now > grant.expires_at {
            return Err(ObjectError::Expired(grant.expires_at));
        }
        Ok(())
    }

    /// Read an object THROUGH a grant. This is the only entry point a
    /// delivery path should use: it proves authorization before opening a
    /// byte, and it re-checks at the moment of delivery rather than at the
    /// moment the grant was minted.
    pub fn get_with_grant(&self, grant: &ObjectGrant, now: i64) -> Result<Vec<u8>, ObjectError> {
        self.verify_grant(grant, now)?;
        self.get(grant.tenant, &grant.digest)
    }
}

impl ObjectStore for FsObjectStore {
    fn put(&self, tenant: TenantId, bytes: &[u8]) -> Result<String, ObjectError> {
        // Content addressing is over the PLAINTEXT, so the same bytes have
        // the same name for a tenant across restores, while the stored form
        // differs (random nonce) and reveals nothing by comparison.
        let digest = hex::encode(Sha256::digest(bytes));
        let path = self.path_for(tenant, &digest)?;
        if path.exists() {
            return Ok(digest);
        }
        let dir = path.parent().expect("object path has a parent");
        std::fs::create_dir_all(dir).map_err(|source| ObjectError::Io {
            path: dir.to_path_buf(),
            source,
        })?;

        let cipher = ChaCha20Poly1305::new(&self.tenant_key(tenant));
        let mut nonce_bytes = [0u8; 12];
        {
            use rand::RngCore;
            rand::rng().fill_bytes(&mut nonce_bytes);
        }
        let mut nonce = Nonce::default();
        nonce.copy_from_slice(&nonce_bytes);
        // The tenant id is authenticated ADDITIONAL data: a file moved into
        // another tenant's directory fails to open even if the key somehow
        // matched.
        let sealed = cipher
            .encrypt(
                &nonce,
                chacha20poly1305::aead::Payload {
                    msg: bytes,
                    aad: tenant.to_string().as_bytes(),
                },
            )
            .map_err(|_| ObjectError::WrongNamespace)?;

        let mut blob = Vec::with_capacity(12 + sealed.len());
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&sealed);

        // Write-then-rename: a crash mid-write leaves no half object under a
        // name that claims to be complete.
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &blob).map_err(|source| ObjectError::Io {
            path: tmp.clone(),
            source,
        })?;
        std::fs::rename(&tmp, &path).map_err(|source| ObjectError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(digest)
    }

    fn get(&self, tenant: TenantId, digest: &str) -> Result<Vec<u8>, ObjectError> {
        let path = self.path_for(tenant, digest)?;
        let blob = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ObjectError::NotFound)
            }
            Err(source) => return Err(ObjectError::Io { path, source }),
        };
        if blob.len() < 12 {
            return Err(ObjectError::WrongNamespace);
        }
        let (nonce_bytes, sealed) = blob.split_at(12);
        let mut nonce = Nonce::default();
        nonce.copy_from_slice(nonce_bytes);
        let cipher = ChaCha20Poly1305::new(&self.tenant_key(tenant));
        cipher
            .decrypt(
                &nonce,
                chacha20poly1305::aead::Payload {
                    msg: sealed,
                    aad: tenant.to_string().as_bytes(),
                },
            )
            .map_err(|_| ObjectError::WrongNamespace)
    }

    fn delete(&self, tenant: TenantId, digest: &str) -> Result<(), ObjectError> {
        let path = self.path_for(tenant, digest)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(ObjectError::Io { path, source }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "korestra-objects-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn store(tag: &str) -> (FsObjectStore, PathBuf) {
        let root = tmp_root(tag);
        let store = FsObjectStore::new(root.clone(), &[7u8; 32]).unwrap();
        (store, root)
    }

    #[test]
    fn a_round_trip_returns_the_exact_bytes_and_stores_them_sealed() {
        let (s, root) = store("roundtrip");
        let tenant = TenantId::new();
        let secret = b"the decision was to use a token bucket";
        let digest = s.put(tenant, secret).unwrap();
        assert_eq!(s.get(tenant, &digest).unwrap(), secret);

        // On disk it is NOT the plaintext.
        let path = root
            .join(tenant.to_string())
            .join(&digest[..2])
            .join(&digest);
        let raw = std::fs::read(&path).unwrap();
        assert!(
            !raw.windows(secret.len()).any(|w| w == secret),
            "the plaintext must not be readable from the stored object"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn another_tenant_cannot_open_an_object_even_holding_its_exact_name() {
        let (s, root) = store("namespace");
        let a = TenantId::new();
        let b = TenantId::new();
        let digest = s.put(a, b"tenant a's minutes").unwrap();

        // The obvious attempt: ask as tenant B for tenant A's digest.
        assert!(matches!(s.get(b, &digest), Err(ObjectError::NotFound)));

        // The determined attempt: copy the sealed file into B's namespace.
        let src = root.join(a.to_string()).join(&digest[..2]).join(&digest);
        let dst_dir = root.join(b.to_string()).join(&digest[..2]);
        std::fs::create_dir_all(&dst_dir).unwrap();
        std::fs::copy(&src, dst_dir.join(&digest)).unwrap();
        assert!(
            matches!(s.get(b, &digest), Err(ObjectError::WrongNamespace)),
            "a sealed object moved between namespaces must refuse to open"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_grant_is_bound_to_one_object_and_expires() {
        let (s, root) = store("grant");
        let tenant = TenantId::new();
        let d1 = s.put(tenant, b"one").unwrap();
        let d2 = s.put(tenant, b"two").unwrap();
        let now = 1_700_000_000;

        let grant = s.grant(tenant, &d1, 300, now).unwrap();
        assert_eq!(s.get_with_grant(&grant, now).unwrap(), b"one");

        // negative: the same grant pointed at another object
        let forged = ObjectGrant {
            digest: d2.clone(),
            ..grant.clone()
        };
        assert!(matches!(
            s.verify_grant(&forged, now),
            Err(ObjectError::BadSignature)
        ));

        // negative: another tenant reusing the signature
        let forged = ObjectGrant {
            tenant: TenantId::new(),
            ..grant.clone()
        };
        assert!(matches!(
            s.verify_grant(&forged, now),
            Err(ObjectError::BadSignature)
        ));

        // negative: extending the expiry invalidates the signature
        let forged = ObjectGrant {
            expires_at: grant.expires_at + 86_400,
            ..grant.clone()
        };
        assert!(matches!(
            s.verify_grant(&forged, now),
            Err(ObjectError::BadSignature)
        ));

        // negative: a correctly signed grant past its expiry
        assert!(matches!(
            s.get_with_grant(&grant, grant.expires_at + 1),
            Err(ObjectError::Expired(_))
        ));

        // negative: no grant at all is not a usable shape — a caller must
        // present one, and a guessed signature does not verify.
        let guessed = ObjectGrant {
            signature: "0".repeat(64),
            ..grant.clone()
        };
        assert!(matches!(
            s.verify_grant(&guessed, now),
            Err(ObjectError::BadSignature)
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_key_that_is_not_a_digest_never_reaches_the_filesystem() {
        let (s, root) = store("traversal");
        let tenant = TenantId::new();
        for bad in [
            "../../etc/passwd",
            "../a",
            "",
            "ABCDEF",
            &"a".repeat(63),
            &"a".repeat(65),
            &format!("{}/x", "a".repeat(62)),
            &"A".repeat(64),
        ] {
            assert!(
                matches!(s.get(tenant, bad), Err(ObjectError::MalformedKey)),
                "{bad:?} must be refused as a key"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_short_master_key_is_refused_rather_than_padded() {
        assert!(matches!(
            FsObjectStore::new("/tmp", b"too-short"),
            Err(ObjectError::WeakMasterKey)
        ));
    }
}
