//! This device's long-lived TLS identity.
//!
//! A self-signed certificate is generated on first run. Its SHA-256
//! fingerprint is what paired peers pin, and the first 20 hex characters of
//! it are the device id.

use anyhow::{Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone)]
pub struct Identity {
    pub cert: CertificateDer<'static>,
    key_der: Vec<u8>,
    pub fingerprint: [u8; 32],
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").field("id", &self.device_id()).finish()
    }
}

pub fn fingerprint(cert: &[u8]) -> [u8; 32] {
    Sha256::digest(cert).into()
}

pub fn device_id_from_fingerprint(fp: &[u8; 32]) -> String {
    hex::encode(&fp[..10])
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let ck = rcgen::generate_simple_self_signed(vec!["tether".to_string()])?;
        let cert = CertificateDer::from(ck.cert.der().to_vec());
        let key_der = ck.signing_key.serialize_der();
        let fingerprint = fingerprint(&cert);
        Ok(Self { cert, key_der, fingerprint })
    }

    /// Load the identity stored in `dir`, creating it on first run.
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        let cert_path = dir.join("identity.cert.der");
        let key_path = dir.join("identity.key.der");
        if cert_path.exists() && key_path.exists() {
            let cert = CertificateDer::from(std::fs::read(&cert_path)?);
            let key_der = std::fs::read(&key_path)?;
            let fingerprint = fingerprint(&cert);
            return Ok(Self { cert, key_der, fingerprint });
        }
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let id = Self::generate()?;
        std::fs::write(&cert_path, id.cert.as_ref())?;
        write_private(&key_path, &id.key_der)?;
        Ok(id)
    }

    pub fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }

    pub fn device_id(&self) -> String {
        device_id_from_fingerprint(&self.fingerprint)
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(data)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    // The per-user config directory on Windows is already private to the user.
    std::fs::write(path, data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_identity() {
        let dir = tempfile::tempdir().unwrap();
        let a = Identity::load_or_create(dir.path()).unwrap();
        let b = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.device_id().len(), 20);
    }
}
