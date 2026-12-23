// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Shared rustls connector for pooled and one-shot Postgres connections.

use std::path::Path;
use std::str::FromStr;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};
use tokio_postgres::Config;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::error::ConnError;
use crate::resolve::ConnectionParams;

/// Whether the libpq sslmode string requires TLS (not NoTls).
pub fn sslmode_needs_tls(sslmode: Option<&str>) -> bool {
    matches!(
        sslmode.map(str::to_ascii_lowercase).as_deref(),
        Some("require") | Some("verify-ca") | Some("verify-full")
    )
}

/// Whether resolved params require a TLS connector.
pub fn connection_needs_tls(params: &ConnectionParams) -> bool {
    sslmode_needs_tls(params.sslmode.as_deref())
}

/// Parse connection URL into a tokio-postgres config (shared by pool + connect_once).
///
/// tokio-postgres only understands `disable` / `prefer` / `require`; map verify-* to
/// `require` so Config parsing succeeds while rustls still verifies CAs.
pub fn pg_config_from_params(params: &ConnectionParams) -> Result<Config, ConnError> {
    let mut url = params.to_url()?;
    if let Some(mode) = params.sslmode.as_deref() {
        match mode.to_ascii_lowercase().as_str() {
            "verify-ca" | "verify-full" => {
                url = url
                    .replace("sslmode=verify-ca", "sslmode=require")
                    .replace("sslmode=verify-full", "sslmode=require");
            }
            _ => {}
        }
    }
    let mut config = Config::from_str(&url).map_err(|e| ConnError::Pool(e.to_string()))?;
    // `--sslmode` or PGSSLMODE beside a URL without its own never reaches the
    // URL. Left at `prefer`, a server that declines TLS would get plaintext.
    if connection_needs_tls(params) {
        config.ssl_mode(SslMode::Require);
    }
    Ok(config)
}

/// What to tell the user when a connection to another machine is not
/// encrypted. `None` for TLS modes, an explicit `disable`, loopback hosts and
/// unix sockets.
///
/// Unlike libpq, unset and `prefer` never use TLS here (see
/// [`sslmode_needs_tls`]), so this states it as a fact rather than a risk.
pub fn unencrypted_connection_warning(params: &ConnectionParams) -> Option<String> {
    let weak = matches!(
        params
            .sslmode
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        None | Some("prefer") | Some("allow")
    );
    (weak && connects_to_remote_host(params)).then(|| {
        // Over SSH, loopback names are the SSH server itself, and the part up
        // to it is encrypted.
        let which = if params.ssh.is_some() {
            "is not encrypted from the SSH server to the database"
        } else {
            "is not encrypted"
        };
        format!(
            "the connection to {} {which}: nexql-mcp does not use TLS when sslmode is \
unset or 'prefer', even if the server offers it. Set sslmode=verify-full in the connection URL \
or profile, or sslmode=require (encrypts, but does not check the server's certificate).",
            crate::pool::connection_target(params)
        )
    })
}

fn connects_to_remote_host(params: &ConnectionParams) -> bool {
    // The parsed config also sees hosts given as `?host=` in a URL. It does
    // not parse every sslmode, so fall back to the plain field.
    let config = pg_config_from_params(params).ok();
    match config.as_ref().map(Config::get_hosts) {
        Some(hosts) if !hosts.is_empty() => hosts.iter().any(|host| match host {
            Host::Tcp(name) => is_remote_name(name),
            #[cfg(unix)]
            Host::Unix(_) => false,
        }),
        _ => params.host.as_deref().is_some_and(is_remote_name),
    }
}

fn is_remote_name(name: &str) -> bool {
    let name = name.trim_start_matches('[').trim_end_matches(']');
    if name.is_empty()
        || name.starts_with('/')
        || name.to_ascii_lowercase().starts_with("%2f")
        || name.eq_ignore_ascii_case("localhost")
    {
        return false;
    }
    name.parse::<std::net::IpAddr>()
        .map_or(true, |ip| !ip.is_loopback() && !ip.is_unspecified())
}

/// Build a rustls connector for TLS sslmodes (`require`, `verify-ca`, `verify-full`).
pub fn build_rustls_connector(params: &ConnectionParams) -> Result<MakeRustlsConnect, ConnError> {
    if !connection_needs_tls(params) {
        return Err(ConnError::Pool(
            "build_rustls_connector called for non-TLS sslmode".into(),
        ));
    }

    let is_require_only = matches!(
        params
            .sslmode
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("require")
    ) && params.sslrootcert.is_none();

    let client_auth = if let (Some(cert_path), Some(key_path)) =
        (params.sslcert.as_deref(), params.sslkey.as_deref())
    {
        let certs = load_certs(Path::new(cert_path))?;
        let key = load_private_key(Path::new(key_path))?;
        Some((certs, key))
    } else if params.sslcert.is_some() || params.sslkey.is_some() {
        return Err(ConnError::Config(
            "sslcert and sslkey must both be set for client certificate auth".into(),
        ));
    } else {
        None
    };

    let tls_config = if is_require_only {
        let builder = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(NoServerCertVerifier));
        if let Some((certs, key)) = client_auth {
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| ConnError::Config(format!("client auth TLS config: {e}")))?
        } else {
            builder.with_no_client_auth()
        }
    } else {
        let root_store = load_root_store(params)?;
        let builder = ClientConfig::builder().with_root_certificates(root_store);
        if let Some((certs, key)) = client_auth {
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| ConnError::Config(format!("client auth TLS config: {e}")))?
        } else {
            builder.with_no_client_auth()
        }
    };

    Ok(MakeRustlsConnect::new(tls_config))
}

#[derive(Debug)]
struct NoServerCertVerifier;

impl rustls::client::danger::ServerCertVerifier for NoServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
        ]
    }
}

fn load_root_store(params: &ConnectionParams) -> Result<RootCertStore, ConnError> {
    let mut root_store = RootCertStore::empty();
    if let Some(root_path) = params.sslrootcert.as_deref() {
        add_pem_roots(Path::new(root_path), &mut root_store)?;
        if root_store.is_empty() {
            return Err(ConnError::Config(format!(
                "sslrootcert {root_path} contained no valid CA certificates"
            )));
        }
        return Ok(root_store);
    }

    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = root_store.add(cert);
    }
    if root_store.is_empty() {
        return Err(ConnError::Config(
            "no native root certificates available for TLS".into(),
        ));
    }
    Ok(root_store)
}

fn add_pem_roots(path: &Path, store: &mut RootCertStore) -> Result<(), ConnError> {
    for item in CertificateDer::pem_file_iter(path)
        .map_err(|e| ConnError::Config(format!("sslrootcert {}: {e}", path.display())))?
    {
        let der = item.map_err(|e| ConnError::Config(format!("sslrootcert PEM: {e}")))?;
        store
            .add(der)
            .map_err(|e| ConnError::Config(format!("sslrootcert CA: {e}")))?;
    }
    Ok(())
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, ConnError> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .map_err(|e| ConnError::Config(format!("sslcert {}: {e}", path.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ConnError::Config(format!("sslcert PEM: {e}")))?;
    if certs.is_empty() {
        return Err(ConnError::Config(format!(
            "sslcert {} contained no certificates",
            path.display()
        )));
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, ConnError> {
    let key = PrivateKeyDer::from_pem_file(path)
        .map_err(|e| ConnError::Config(format!("sslkey {}: {e}", path.display())))?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::params_from_url;

    #[test]
    fn sslmode_needs_tls_mapping() {
        assert!(!sslmode_needs_tls(Some("disable")));
        assert!(!sslmode_needs_tls(Some("prefer")));
        assert!(sslmode_needs_tls(Some("require")));
        assert!(sslmode_needs_tls(Some("verify-ca")));
        assert!(sslmode_needs_tls(Some("verify-full")));
    }

    #[test]
    fn build_rustls_connector_accepts_require_without_custom_ca() {
        let params = params_from_url("postgres://u@h:5432/db?sslmode=require").unwrap();
        assert!(build_rustls_connector(&params).is_ok());
    }

    #[test]
    fn build_rustls_connector_accepts_verify_full_with_native_roots() {
        let params = params_from_url("postgres://u@h:5432/db?sslmode=verify-full").unwrap();
        assert!(build_rustls_connector(&params).is_ok());
    }

    fn warns(url: &str) -> bool {
        unencrypted_connection_warning(&params_from_url(url).unwrap()).is_some()
    }

    #[test]
    fn warns_for_unencrypted_modes_to_remote_hosts() {
        for host in ["db.example.com", "10.0.0.5", "192.168.1.9", "[2001:db8::1]"] {
            for query in ["", "?sslmode=prefer", "?sslmode=allow"] {
                let url = format!("postgres://u@{host}:5432/db{query}");
                assert!(warns(&url), "{url}");
            }
        }
    }

    #[test]
    fn no_warning_for_local_hosts() {
        for url in [
            "postgres://u@localhost:5432/db",
            "postgres://u@LocalHost/db",
            "postgres://u@127.0.0.1/db",
            "postgres://u@127.8.0.1/db?sslmode=prefer",
            "postgres://u@[::1]:5432/db",
            "postgres://u@%2Fvar%2Frun%2Fpostgresql/db",
            "postgres:///db?host=/var/run/postgresql",
        ] {
            assert!(!warns(url), "{url}");
        }
    }

    #[test]
    fn no_warning_for_tls_modes_or_explicit_disable() {
        for mode in ["disable", "require", "verify-ca", "verify-full"] {
            let url = format!("postgres://u@db.example.com/db?sslmode={mode}");
            assert!(!warns(&url), "{url}");
        }
    }

    #[test]
    fn warning_names_the_target_and_the_fix_without_the_password() {
        let params = params_from_url("postgres://app:s3cretpw@db.example.com/shop").unwrap();
        let text = unencrypted_connection_warning(&params).unwrap();
        assert!(text.contains("app@db.example.com:5432/shop"), "{text}");
        assert!(text.contains("sslmode=verify-full"), "{text}");
        assert!(!text.contains("s3cretpw"), "{text}");
    }

    #[test]
    fn tls_mode_set_beside_a_url_is_enforced() {
        let mut params = params_from_url("postgres://u@db.example.com/db").unwrap();
        params.sslmode = Some("require".into());
        let config = pg_config_from_params(&params).unwrap();
        assert_eq!(config.get_ssl_mode(), SslMode::Require);
    }

    #[test]
    fn pg_config_from_params_accepts_verify_full() {
        let params = params_from_url("postgres://u@h:5432/db?sslmode=verify-full").unwrap();
        assert!(pg_config_from_params(&params).is_ok());
    }

    #[test]
    fn over_ssh_only_the_part_beyond_the_server_is_a_warning() {
        let params = |host: &str| {
            let mut params = params_from_url(&format!("postgres://u@{host}/db")).unwrap();
            params.ssh = Some(crate::SshParams {
                host: "bastion.example.com".into(),
                port: 22,
                user: "ops".into(),
                key: None,
                known_hosts: None,
            });
            params
        };
        for loopback in ["localhost", "127.0.0.1", "[::1]"] {
            assert_eq!(unencrypted_connection_warning(&params(loopback)), None);
        }
        let warning = unencrypted_connection_warning(&params("db.internal")).unwrap();
        assert!(
            warning.contains("from the SSH server to the database"),
            "{warning}"
        );
        assert!(warning.contains("via ops@bastion.example.com"), "{warning}");
    }
}
