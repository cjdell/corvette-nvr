//! Load a complete replacement off the async executor, never a partial update.
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use corvette_config::HttpsConfig;
use corvette_security::confine_relative_path;
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::aws_lc_rs,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
        version,
    },
};
use zeroize::Zeroizing;

const MAX_PEM_BYTES: u64 = 1_048_576;

pub(crate) fn read_pem(base: &Path, relative: &Path) -> Option<Zeroizing<Vec<u8>>> {
    // Recheck confinement on every renewal, including symlink replacements.
    let path = confine_relative_path(base, relative)
        .ok()?
        .canonicalize()
        .ok()?;
    path.strip_prefix(base).ok()?;
    if !fs::metadata(&path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Zeroizing::new(Vec::new());
    fs::File::open(path)
        .ok()?
        .take(MAX_PEM_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() < MAX_PEM_BYTES as usize).then_some(bytes)
}

pub(crate) struct Identity {
    chain: Arc<[CertificateDer<'static>]>,
    pub(crate) acceptor: TlsAcceptor,
}

pub(crate) struct Files {
    pub(crate) base: PathBuf,
    pub(crate) config: HttpsConfig,
}

impl Files {
    pub(crate) async fn load(
        self: &Arc<Self>,
        previous: Option<&Identity>,
    ) -> Result<Option<Identity>, ()> {
        let files = Arc::clone(self);
        let active = previous.map(|id| id.chain.clone());
        tokio::task::spawn_blocking(move || files.read_identity(active.as_deref()))
            .await
            .map_err(|_| ())?
    }

    fn read_identity(
        &self,
        active: Option<&[CertificateDer<'static>]>,
    ) -> Result<Option<Identity>, ()> {
        let pem = read_pem(&self.base, &self.config.certificate).ok_or(())?;
        let chain = CertificateDer::pem_slice_iter(&pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ())?;
        if Some(chain.as_slice()) == active {
            // Avoid reading or parsing the private key when the chain hasn't changed.
            return Ok(None);
        }
        let secret = read_pem(&self.base, &self.config.private_key).ok_or(())?;
        let key = PrivateKeyDer::from_pem_slice(&secret).map_err(|_| ())?;
        let mut tls = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_protocol_versions(&[&version::TLS13, &version::TLS12])
            .map_err(|_| ())?
            .with_no_client_auth()
            // Rustls verifies the key matches the leaf before publication.
            .with_single_cert(chain.clone(), key)
            .map_err(|_| ())?;
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Some(Identity {
            chain: chain.into(),
            acceptor: TlsAcceptor::from(Arc::new(tls)),
        }))
    }
}
