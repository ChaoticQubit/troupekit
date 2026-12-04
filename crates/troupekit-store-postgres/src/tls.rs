use rustls::client::WebPkiServerVerifier;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use rustls_platform_verifier::BuilderVerifierExt;
use std::net::IpAddr;
use std::sync::Arc;
use tokio_postgres::Config;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres_rustls::MakeRustlsConnect;
use troupekit_core::error::CoreError;

/// How the store talks to the server. `Require` checks the certificate
/// chain and the host name (verify-full) and refuses a server without TLS.
/// `Disable` sends plain text and is allowed only to a local host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Tls {
    Require,
    Disable,
}

/// Tells whether `host` never leaves the machine: a Unix socket,
/// `localhost`, or a loopback address. Input: one configured host.
fn local_host(host: &Host) -> bool {
    match host {
        Host::Tcp(name) => {
            name.eq_ignore_ascii_case("localhost")
                || name
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        #[cfg(unix)]
        Host::Unix(_) => true,
    }
}

/// Tells whether every host and host address in `config` is local.
/// A config with no host is not local.
pub(crate) fn all_local(config: &Config) -> bool {
    !config.get_hosts().is_empty()
        && config.get_hosts().iter().all(local_host)
        && config.get_hostaddrs().iter().all(IpAddr::is_loopback)
}

/// Decides the TLS mode and sets the driver's `sslmode` to match. An
/// explicit `asked` mode wins, then the URL's `sslmode=disable` or
/// `require`; otherwise local hosts use `Disable` and all others
/// `Require`. Input: the config and the builder's mode. Output: the mode,
/// or `CoreError::Store` when plain text would leave the machine.
pub(crate) fn mode(config: &mut Config, asked: Option<Tls>) -> Result<Tls, CoreError> {
    let local = all_local(config);
    let from_url = match config.get_ssl_mode() {
        SslMode::Disable => Some(Tls::Disable),
        SslMode::Require => Some(Tls::Require),
        _ => None,
    };
    let tls = asked
        .or(from_url)
        .unwrap_or(if local { Tls::Disable } else { Tls::Require });
    if tls == Tls::Disable && !local {
        return Err(CoreError::Store(
            "postgres: TLS can be turned off only for localhost, loopback addresses and Unix sockets".into(),
        ));
    }
    assert!(local || tls == Tls::Require);
    config.ssl_mode(match tls {
        Tls::Require => SslMode::Require,
        Tls::Disable => SslMode::Disable,
    });
    Ok(tls)
}

/// Builds the rustls connector with the aws-lc-rs provider named
/// explicitly. With no `roots`, the platform verifier checks the chain;
/// with `roots`, only those PEM certificates are trusted. Both check the
/// host name. Output: the connector, or `CoreError::Store`.
pub(crate) fn connector(roots: &[Vec<u8>]) -> Result<MakeRustlsConnect, CoreError> {
    let tls_error = |what: &str| CoreError::Store(format!("postgres: TLS setup failed: {what}"));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|_| tls_error("no protocol version"))?;
    let config = if roots.is_empty() {
        builder
            .with_platform_verifier()
            .map_err(|_| tls_error("the platform verifier is not available"))?
            .with_no_client_auth()
    } else {
        let mut store = RootCertStore::empty();
        for pem in roots {
            for cert in CertificateDer::pem_slice_iter(pem) {
                let cert = cert.map_err(|_| tls_error("a root certificate is not valid PEM"))?;
                store
                    .add(cert)
                    .map_err(|_| tls_error("a root certificate is not valid"))?;
            }
        }
        if store.is_empty() {
            return Err(tls_error("tls_root_pem holds no certificate"));
        }
        let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider)
            .build()
            .map_err(|_| tls_error("the root certificates cannot verify a server"))?;
        builder.with_webpki_verifier(verifier).with_no_client_auth()
    };
    Ok(MakeRustlsConnect::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn decide(url: &str, asked: Option<Tls>) -> Result<Tls, CoreError> {
        let mut config = Config::from_str(url).unwrap();
        let tls = mode(&mut config, asked)?;
        let want = if tls == Tls::Require {
            SslMode::Require
        } else {
            SslMode::Disable
        };
        assert_eq!(config.get_ssl_mode(), want);
        Ok(tls)
    }

    #[test]
    fn tls_is_on_for_remote_hosts_and_off_only_for_local_ones() {
        assert_eq!(
            decide("postgres://u@db.example.com/a", None).unwrap(),
            Tls::Require
        );
        assert_eq!(
            decide("postgres://u@db.example.com/a?sslmode=prefer", None).unwrap(),
            Tls::Require
        );
        assert_eq!(
            decide("postgres://u@localhost/a", None).unwrap(),
            Tls::Disable
        );
        assert_eq!(
            decide("postgres://u@127.0.0.1/a", None).unwrap(),
            Tls::Disable
        );
        assert_eq!(decide("postgres://u@[::1]/a", None).unwrap(), Tls::Disable);
        assert_eq!(
            decide("postgres://u@localhost/a", Some(Tls::Require)).unwrap(),
            Tls::Require
        );
        assert_eq!(
            decide("postgres://u@localhost/a?sslmode=require", None).unwrap(),
            Tls::Require
        );
        assert!(decide("postgres://u@db.example.com/a?sslmode=disable", None).is_err());
        assert!(decide("postgres://u@db.example.com/a", Some(Tls::Disable)).is_err());
        assert!(
            decide(
                "postgres://u@localhost,db.example.com/a",
                Some(Tls::Disable)
            )
            .is_err()
        );
        assert!(
            decide(
                "host=localhost hostaddr=10.1.2.3 user=u sslmode=disable",
                None
            )
            .is_err()
        );
        assert!(decide("postgres://u@localhost.example.com/a", Some(Tls::Disable)).is_err());
    }

    #[test]
    fn a_root_file_without_a_certificate_is_refused() {
        let err = connector(&[b"not a certificate".to_vec()])
            .map(|_| ())
            .unwrap_err();
        assert!(err.to_string().contains("no certificate"), "{err}");
    }
}
