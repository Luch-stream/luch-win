//! The web receiver's HTTPS identity (luchd's web_tls.rs): a self-signed certificate kept in %APPDATA%\Luch across
//! restarts, for localhost, 127.0.0.1 and every address of this PC a browser came to; a new address issues it again
//! with the same key. WebCodecs needs a secure context, so the page is HTTPS even on the LAN.

use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

pub struct Identity {
    pub config: Arc<rustls::ServerConfig>,
    names: Vec<String>,
    dir: PathBuf,
}

impl Identity {
    pub fn load(dir: &Path, ip: Option<IpAddr>) -> io::Result<Self> {
        let mut names: Vec<String> = vec!["localhost".into(), "127.0.0.1".into()];
        if let Some(ip) = ip {
            names.push(ip.to_string());
        }
        let saved = std::fs::read(dir.join("web-names.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok());
        let previous = saved.clone();
        if let Some(saved) = saved {
            let missing: Vec<String> = names
                .iter()
                .filter(|n| !saved.contains(n))
                .cloned()
                .collect();
            names = saved;
            names.extend(missing);
        }
        if previous.as_ref() != Some(&names) || !dir.join("web-cert.pem").exists() {
            issue(dir, &names)?;
        }
        Ok(Identity {
            config: config(dir)?,
            names,
            dir: dir.to_path_buf(),
        })
    }

    /// The configuration for a connection that came to `ip`: a PC may move to another network while Luch runs.
    pub fn for_ip(&mut self, ip: IpAddr) -> io::Result<Arc<rustls::ServerConfig>> {
        if !self.names.contains(&ip.to_string()) {
            let mut names = self.names.clone();
            names.push(ip.to_string());
            issue(&self.dir, &names)?;
            self.config = config(&self.dir)?;
            self.names = names;
        }
        Ok(self.config.clone())
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }
}

fn issue(dir: &Path, names: &[String]) -> io::Result<()> {
    let path = dir.join("web-key.pem");
    let key = match std::fs::read_to_string(&path) {
        Ok(pem) => rcgen::KeyPair::from_pem(&pem).map_err(io::Error::other)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let key = rcgen::KeyPair::generate().map_err(io::Error::other)?;
            crate::pair::write_private(&path, key.serialize_pem().as_bytes())?;
            key
        }
        Err(e) => return Err(e),
    };
    let mut params = rcgen::CertificateParams::new(names.to_vec()).map_err(io::Error::other)?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Luch local receiver");
    let cert = params.self_signed(&key).map_err(io::Error::other)?;
    // The names last: an interrupted update is made again on the next start.
    std::fs::write(dir.join("web-cert.pem"), cert.pem())?;
    std::fs::write(dir.join("web-names.json"), serde_json::to_vec(names)?)?;
    Ok(())
}

fn config(dir: &Path) -> io::Result<Arc<rustls::ServerConfig>> {
    let certs = CertificateDer::pem_file_iter(dir.join("web-cert.pem"))
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let key = PrivateKeyDer::from_pem_file(dir.join("web-key.pem")).map_err(io::Error::other)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(io::Error::other)?;
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_certificate_is_kept_and_grows_with_new_addresses() {
        let d = crate::web::auth::tests_dir();
        let a: IpAddr = "192.168.1.2".parse().unwrap();
        let b: IpAddr = "10.0.0.7".parse().unwrap();
        drop(Identity::load(&d, Some(a)).unwrap());
        let key = std::fs::read(d.join("web-key.pem")).unwrap();
        let cert = std::fs::read(d.join("web-cert.pem")).unwrap();
        // The same names again: nothing issued.
        let mut id = Identity::load(&d, Some(a)).unwrap();
        assert_eq!(std::fs::read(d.join("web-cert.pem")).unwrap(), cert);
        id.for_ip(b).unwrap();
        assert_ne!(std::fs::read(d.join("web-cert.pem")).unwrap(), cert);
        assert_eq!(
            std::fs::read(d.join("web-key.pem")).unwrap(),
            key,
            "the key stays"
        );
        assert_eq!(
            id.names(),
            ["localhost", "127.0.0.1", "192.168.1.2", "10.0.0.7"]
        );
        // Started on the first network again: both kept.
        let id = Identity::load(&d, Some(a)).unwrap();
        assert_eq!(id.names().len(), 4);
        std::fs::remove_dir_all(d).unwrap();
    }
}
