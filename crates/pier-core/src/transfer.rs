//! Password-protected transfer bundles.
//!
//! When a server is promoted to a standalone panel, the old panel sends it a
//! bundle with the server's services and the panel's shared settings,
//! secrets included in plain form (see `api::promote`). The bundle is sealed
//! with a password the operator picks, so it can travel and sit on disk; the
//! new panel asks for the password on `/setup`, imports the bundle and
//! encrypts the secrets with its own key.
//!
//! The sealed file is JSON: a few plain fields that say where it came from,
//! and the bundle encrypted with AES-256-GCM under a key derived from the
//! password with Argon2id. The plain fields are authenticated as well.

use std::io::Write;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::Context;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};

/// Value of [`Sealed::format`].
pub const FORMAT: &str = "pier-transfer-1";

/// Argon2id cost for new bundles: 64 MiB, 3 passes, 1 lane.
const M_KIB: u32 = 64 * 1024;
const T_COST: u32 = 3;
const P_COST: u32 = 1;
/// Upper bounds accepted when opening, so a crafted file cannot make the
/// panel allocate gigabytes or spin for minutes.
const MAX_M_KIB: u32 = 256 * 1024;
const MAX_T_COST: u32 = 10;
const MAX_P_COST: u32 = 4;

/// A sealed bundle as stored in a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sealed {
    pub format: String,
    /// Name of the server the bundle was made for.
    pub source_server_name: String,
    pub exported_at: String,
    pub pier_version: String,
    pub kdf: Kdf,
    pub nonce: String,
    pub ciphertext: String,
}

/// Argon2id parameters and salt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Kdf {
    pub algorithm: String,
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
    pub salt: String,
}

/// Why a bundle could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// Wrong password, or the file was changed after it was sealed.
    #[error("wrong transfer password, or the bundle was changed")]
    WrongPassword,
    #[error("not a valid transfer bundle: {0}")]
    Invalid(String),
}

/// Whether `v` looks like a sealed bundle (as opposed to a plain one made by
/// an older Pier).
pub fn is_sealed(v: &serde_json::Value) -> bool {
    v.get("format").and_then(|f| f.as_str()) == Some(FORMAT)
}

/// Seal `plain` with `password`.
pub fn seal(
    plain: &[u8],
    password: &str,
    source_server_name: &str,
    exported_at: &str,
) -> anyhow::Result<Sealed> {
    let salt: [u8; 16] = rand::random();
    let nonce: [u8; 12] = rand::random();
    let mut sealed = Sealed {
        format: FORMAT.into(),
        source_server_name: source_server_name.into(),
        exported_at: exported_at.into(),
        pier_version: env!("CARGO_PKG_VERSION").into(),
        kdf: Kdf {
            algorithm: "argon2id".into(),
            m_kib: M_KIB,
            t: T_COST,
            p: P_COST,
            salt: B64.encode(salt),
        },
        nonce: B64.encode(nonce),
        ciphertext: String::new(),
    };
    let key = derive_key(password, &salt, M_KIB, T_COST, P_COST)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| anyhow::anyhow!("{e}"))?;
    let aad = associated_data(&sealed);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plain,
                aad: &aad,
            },
        )
        .map_err(|e| anyhow::anyhow!("encrypt bundle: {e}"))?;
    sealed.ciphertext = B64.encode(ct);
    Ok(sealed)
}

/// Open a sealed bundle with `password`.
pub fn open(sealed: &Sealed, password: &str) -> Result<Vec<u8>, OpenError> {
    let invalid = |m: &str| OpenError::Invalid(m.to_string());
    if sealed.format != FORMAT {
        return Err(invalid("unknown format"));
    }
    let k = &sealed.kdf;
    if k.algorithm != "argon2id"
        || k.m_kib > MAX_M_KIB
        || k.t == 0
        || k.t > MAX_T_COST
        || k.p == 0
        || k.p > MAX_P_COST
    {
        return Err(invalid("unsupported key derivation parameters"));
    }
    let salt = B64.decode(&k.salt).map_err(|_| invalid("salt"))?;
    let nonce = B64.decode(&sealed.nonce).map_err(|_| invalid("nonce"))?;
    if nonce.len() != 12 {
        return Err(invalid("nonce"));
    }
    let ct = B64
        .decode(&sealed.ciphertext)
        .map_err(|_| invalid("ciphertext"))?;
    let key =
        derive_key(password, &salt, k.m_kib, k.t, k.p).map_err(|e| invalid(&e.to_string()))?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| invalid(&e.to_string()))?;
    cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &ct,
                aad: &associated_data(sealed),
            },
        )
        .map_err(|_| OpenError::WrongPassword)
}

/// Where a sealed bundle waits until the operator enters its password on
/// `/setup`.
pub fn pending_path(data_dir: &Path) -> PathBuf {
    data_dir.join("pending-transfer.json")
}

/// Put `sealed` where `/setup` will find it. The file is owner-only and owned
/// like the data directory, so the service user can read and remove it.
pub fn stage(data_dir: &Path, sealed: &Sealed) -> anyhow::Result<PathBuf> {
    let path = pending_path(data_dir);
    let tmp = data_dir.join("pending-transfer.json.tmp");
    let _ = std::fs::remove_file(&tmp);
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(&serde_json::to_vec_pretty(sealed)?)?;
        f.sync_all()?;
    }
    crate::system_backup::match_owner(&tmp, data_dir);
    std::fs::rename(&tmp, &path).with_context(|| format!("move to {}", path.display()))?;
    Ok(path)
}

/// The bundle waiting for its password, if any.
pub fn read_pending(data_dir: &Path) -> anyhow::Result<Option<Sealed>> {
    let path = pending_path(data_dir);
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let sealed = serde_json::from_slice(&raw)
        .with_context(|| format!("{} is not a transfer bundle", path.display()))?;
    Ok(Some(sealed))
}

/// Remove the waiting bundle once it has been imported.
pub fn remove_pending(data_dir: &Path) {
    let path = pending_path(data_dir);
    if let Err(e) = std::fs::remove_file(&path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!("Could not remove {}: {e}", path.display());
        }
    }
}

/// The plain fields, bound to the ciphertext so they cannot be edited.
fn associated_data(s: &Sealed) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!([
        s.format,
        s.source_server_name,
        s.exported_at,
        s.pier_version,
        s.kdf.algorithm,
        s.kdf.m_kib,
        s.kdf.t,
        s.kdf.p,
        s.kdf.salt,
    ]))
    .unwrap_or_default()
}

fn derive_key(password: &str, salt: &[u8], m: u32, t: u32, p: u32) -> anyhow::Result<[u8; 32]> {
    let params =
        argon2::Params::new(m, t, p, Some(32)).map_err(|e| anyhow::anyhow!("argon2: {e}"))?;
    let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut key = [0u8; 32];
    argon
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow::anyhow!("argon2: {e}"))?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_bundle_opens_only_with_its_password() {
        let s = seal(
            b"{\"tables\":{}}",
            "Transfer-Pass-2026!",
            "node-1",
            "2026-12-15",
        )
        .unwrap();
        assert!(is_sealed(&serde_json::to_value(&s).unwrap()));
        assert!(!String::from_utf8_lossy(&B64.decode(&s.ciphertext).unwrap()).contains("tables"));
        assert_eq!(open(&s, "Transfer-Pass-2026!").unwrap(), b"{\"tables\":{}}");
        assert!(matches!(open(&s, "wrong"), Err(OpenError::WrongPassword)));
    }

    #[test]
    fn editing_any_field_breaks_the_seal() {
        let s = seal(b"x", "pw", "node-1", "2026-12-15").unwrap();
        let mut renamed = s.clone();
        renamed.source_server_name = "other".into();
        assert!(matches!(
            open(&renamed, "pw"),
            Err(OpenError::WrongPassword)
        ));
        let mut flipped = s.clone();
        let mut ct = B64.decode(&flipped.ciphertext).unwrap();
        ct[0] ^= 1;
        flipped.ciphertext = B64.encode(ct);
        assert!(matches!(
            open(&flipped, "pw"),
            Err(OpenError::WrongPassword)
        ));
    }

    #[test]
    fn costly_parameters_are_refused_before_any_work() {
        let mut s = seal(b"x", "pw", "n", "t").unwrap();
        s.kdf.m_kib = 4 * 1024 * 1024;
        assert!(matches!(open(&s, "pw"), Err(OpenError::Invalid(_))));
    }

    #[test]
    fn a_staged_bundle_is_private_and_reads_back() {
        let dir = std::env::temp_dir().join(format!("pier-transfer-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_pending(&dir).unwrap().is_none());
        let s = seal(b"x", "pw", "node-1", "2026-12-15").unwrap();
        let path = stage(&dir, &s).unwrap();
        assert_eq!(path, pending_path(&dir));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let back = read_pending(&dir).unwrap().unwrap();
        assert_eq!(open(&back, "pw").unwrap(), b"x");
        remove_pending(&dir);
        assert!(read_pending(&dir).unwrap().is_none());
        std::fs::write(pending_path(&dir), b"not json").unwrap();
        assert!(read_pending(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn plain_bundles_are_not_mistaken_for_sealed_ones() {
        assert!(!is_sealed(
            &serde_json::json!({"schema_version": 1, "tables": {}})
        ));
    }
}
