//! The certificate the page is served with. wt makes its own once and keeps
//! it beside the state database. It hides the traffic from the network; a
//! reverse proxy in front has the certificate a phone trusts, and can be given
//! this one to know it talks to wt and not to something at wt's address.

use std::{
    fs,
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _};

/// The name the certificate carries, for a proxy that checks it.
pub const NAME: &str = "wt.local";

/// The certificate, without its key.
pub fn certificate_file(state_db: &Path) -> PathBuf {
    state_db.with_file_name("web-cert.pem")
}

fn key_file(state_db: &Path) -> PathBuf {
    state_db.with_file_name("web-key.pem")
}

/// The server's TLS settings, making the certificate if there is none.
/// Blocking.
pub fn config(state_db: &Path) -> Result<Arc<rustls::ServerConfig>> {
    let (cert_file, key_file) = (certificate_file(state_db), key_file(state_db));
    let stored = || Some((fs::read(&cert_file).ok()?, fs::read(&key_file).ok()?));
    if let Some((cert, key)) = stored()
        && let Ok(config) = server_config(&cert, &key)
    {
        return Ok(config);
    }
    let made = rcgen::generate_simple_self_signed(vec![NAME.into(), "localhost".into()])
        .context("make the page's certificate")?;
    let (cert, key) = (made.cert.pem(), made.signing_key.serialize_pem());
    write_private(&key_file, key.as_bytes())?;
    write_private(&cert_file, cert.as_bytes())?;
    server_config(cert.as_bytes(), key.as_bytes())
}

fn server_config(cert: &[u8], key: &[u8]) -> Result<Arc<rustls::ServerConfig>> {
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from_pem_slice(cert)?],
        PrivateKeyDer::from_pem_slice(key)?,
    )?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Readable by this user only from the moment it exists.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let _ = fs::remove_file(path);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    file.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn the_certificate_is_kept_private_and_replaced_only_when_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.sqlite");
        config(&db).unwrap();
        let (cert_file, key_file) = (certificate_file(&db), key_file(&db));
        let mode = fs::metadata(&key_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let first = fs::read(&cert_file).unwrap();
        config(&db).unwrap();
        assert_eq!(fs::read(&cert_file).unwrap(), first);
        fs::write(&key_file, b"damaged").unwrap();
        config(&db).unwrap();
        assert_ne!(fs::read(&cert_file).unwrap(), first);
    }
}
