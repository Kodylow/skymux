use crate::args::ConnectArgs;
use crate::saved;
use anyhow::Result;
use rustls::RootCertStore;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use skymux_client::{ClientListenConfig, Registries};
use std::path::Path;

pub(crate) fn build_client_listen_config(args: &ConnectArgs) -> Result<ClientListenConfig> {
    Ok(ClientListenConfig {
        socks_listen: args.socks_listen.clone(),
        http_listen: args.http_listen.clone(),
        control_listen: Some(args.control_listen.clone()),
        direct_sites: args.without_relay.clone(),
        always_relay: args.always_relay,
        direct_when_down: args.direct_when_down,
        saved_pages: saved::pages(),
        learning: saved::learning(),
        packages: Some(Registries::new(
            args.packages_ca_cert
                .as_deref()
                .map(read_roots)
                .transpose()?,
        )),
        check_roots: args.check_ca_cert.as_deref().map(read_roots).transpose()?,
        ..ClientListenConfig::default()
    })
}

fn read_roots(path: &Path) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path)? {
        roots.add(cert?)?;
    }
    Ok(roots)
}
