// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! `Host` and `Origin` checks for the HTTP servers.
//!
//! A server on the loopback interface answers only to loopback names, plus
//! any the user lists. Any port is accepted, so SSH forwards and container
//! port maps keep working. MCP clients send no `Origin`; a browser does, and
//! then it must be the server's own or a listed one.

use axum::http::{HeaderMap, StatusCode, Uri, header};

use crate::error::ProtoError;

const LOOPBACK_NAMES: &[&str] = &["127.0.0.1", "localhost", "[::1]"];

/// Which `Host` and `Origin` values a server accepts.
#[derive(Clone, Debug)]
pub struct HttpGuard {
    /// `None` accepts any single, well-formed `Host`.
    hosts: Option<Vec<Authority>>,
    origins: Vec<Origin>,
}

/// Why a request was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardRejection {
    pub status: StatusCode,
    pub message: String,
}

impl GuardRejection {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

/// `name[:port]`, lowercase. IPv6 names keep their brackets.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Authority {
    name: String,
    port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: Authority,
}

impl HttpGuard {
    /// `loopback` says the server listens on a loopback address. Elsewhere
    /// `Host` is checked only when `allowed_hosts` is not empty.
    ///
    /// Hosts are `name` (any port) or `name:port`; origins are
    /// `scheme://name[:port]`.
    pub fn new(
        loopback: bool,
        allowed_hosts: &[String],
        allowed_origins: &[String],
    ) -> Result<Self, ProtoError> {
        let mut hosts: Vec<Authority> = LOOPBACK_NAMES
            .iter()
            .map(|name| Authority {
                name: (*name).to_owned(),
                port: None,
            })
            .collect();
        for value in allowed_hosts {
            hosts.push(Authority::parse(value.trim()).ok_or_else(|| {
                ProtoError::Other(format!(
                    "invalid allowed host \"{value}\": use a name such as nexql.local, without http://"
                ))
            })?);
        }
        let origins = allowed_origins
            .iter()
            .map(|value| {
                Origin::parse(value.trim().trim_end_matches('/')).ok_or_else(|| {
                    ProtoError::Other(format!(
                        "invalid allowed origin \"{value}\": use scheme://name[:port]"
                    ))
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            hosts: (loopback || !allowed_hosts.is_empty()).then_some(hosts),
            origins,
        })
    }

    /// Check one request.
    pub fn check(&self, uri: &Uri, headers: &HeaderMap) -> Result<(), GuardRejection> {
        let host = requested_host(uri, headers)?;
        if let Some(allowed) = &self.hosts
            && !allowed
                .iter()
                .any(|a| a.name == host.name && (a.port.is_none() || a.port == host.port))
        {
            return Err(GuardRejection::new(
                StatusCode::FORBIDDEN,
                format!(
                    "Host \"{name}\" is not allowed. If you use this name on purpose, start the server with --http-allowed-host {name}",
                    name = host.name
                ),
            ));
        }
        self.check_origin(&host, headers)
    }

    fn check_origin(&self, host: &Authority, headers: &HeaderMap) -> Result<(), GuardRejection> {
        let mut values = headers.get_all(header::ORIGIN).iter();
        let Some(first) = values.next() else {
            return Ok(());
        };
        let forbidden = |message: String| GuardRejection::new(StatusCode::FORBIDDEN, message);
        if values.next().is_some() {
            return Err(forbidden("more than one Origin header".into()));
        }
        let Some(origin) = first.to_str().ok().and_then(Origin::parse) else {
            return Err(forbidden(
                "Origin is not a web address. Browser pages without an origin cannot use this server".into(),
            ));
        };
        let own = origin.default_port().is_some()
            && origin.host.name == host.name
            && origin.port() == host.port.or(origin.default_port());
        if own || self.origins.iter().any(|allowed| allowed.same(&origin)) {
            return Ok(());
        }
        Err(forbidden(
            "Origin is not allowed. If this page is yours, start the server with --http-allowed-origin and its origin".into(),
        ))
    }
}

/// The one host the request is for: the `Host` header, or the authority of
/// the request target when there is no header (HTTP/2).
fn requested_host(uri: &Uri, headers: &HeaderMap) -> Result<Authority, GuardRejection> {
    let bad = |message: &str| GuardRejection::new(StatusCode::BAD_REQUEST, message);
    let target = match uri.authority() {
        Some(authority) => Some(
            Authority::parse(authority.as_str()).ok_or_else(|| bad("invalid request target"))?,
        ),
        None => None,
    };
    let mut values = headers.get_all(header::HOST).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(bad("more than one Host header"));
    }
    let named = match first {
        Some(value) => Some(
            value
                .to_str()
                .ok()
                .and_then(Authority::parse)
                .ok_or_else(|| bad("invalid Host header"))?,
        ),
        None => None,
    };
    match (named, target) {
        (Some(host), Some(target)) if host != target => {
            Err(bad("Host header does not match the request target"))
        }
        (Some(host), _) | (None, Some(host)) => Ok(host),
        (None, None) => Err(bad("missing Host header")),
    }
}

impl Authority {
    fn parse(value: &str) -> Option<Self> {
        let (name, port) = if let Some(rest) = value.strip_prefix('[') {
            let (address, after) = rest.split_once(']')?;
            address.parse::<std::net::Ipv6Addr>().ok()?;
            let port = match after {
                "" => None,
                _ => Some(after.strip_prefix(':')?),
            };
            (format!("[{}]", address.to_ascii_lowercase()), port)
        } else {
            let (name, port) = match value.split_once(':') {
                Some((name, port)) => (name, Some(port)),
                None => (value, None),
            };
            let valid = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
            if !valid {
                return None;
            }
            (name.to_ascii_lowercase(), port)
        };
        let port = match port {
            // `u16::from_str` also takes a leading `+`.
            Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => Some(p.parse().ok()?),
            Some(_) => return None,
            None => None,
        };
        Some(Self { name, port })
    }
}

impl Origin {
    fn parse(value: &str) -> Option<Self> {
        let (scheme, host) = value.split_once("://")?;
        let valid = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if !valid {
            return None;
        }
        Some(Self {
            scheme: scheme.to_ascii_lowercase(),
            host: Authority::parse(host)?,
        })
    }

    fn default_port(&self) -> Option<u16> {
        match self.scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        }
    }

    fn port(&self) -> Option<u16> {
        self.host.port.or(self.default_port())
    }

    fn same(&self, other: &Self) -> bool {
        self.scheme == other.scheme
            && self.host.name == other.host.name
            && self.port() == other.port()
    }
}

/// Compare a secret without revealing, through timing, how much matched.
pub fn token_matches(expected: &str, given: &str) -> bool {
    expected.len() == given.len()
        && expected
            .bytes()
            .zip(given.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(loopback: bool, hosts: &[&str], origins: &[&str]) -> HttpGuard {
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        HttpGuard::new(loopback, &own(hosts), &own(origins)).unwrap()
    }

    fn status(guard: &HttpGuard, hosts: &[&str], origins: &[&str]) -> u16 {
        let mut headers = HeaderMap::new();
        for host in hosts {
            headers.append(header::HOST, host.parse().unwrap());
        }
        for origin in origins {
            headers.append(header::ORIGIN, origin.parse().unwrap());
        }
        match guard.check(&Uri::from_static("/mcp"), &headers) {
            Ok(()) => 200,
            Err(rejection) => rejection.status.as_u16(),
        }
    }

    #[test]
    fn host_on_a_loopback_bind() {
        let g = guard(true, &["nexql.local", "db.test:9000"], &[]);
        for (hosts, want) in [
            (&["127.0.0.1:8899"][..], 200),
            (&["localhost:8899"], 200),
            (&["LOCALHOST"], 200),
            (&["[::1]:8899"], 200),
            (&["[::1]"], 200),
            // A forwarded port.
            (&["localhost:9000"], 200),
            (&["nexql.local"], 200),
            (&["nexql.local:1234"], 200),
            (&["db.test:9000"], 200),
            (&["db.test:9001"], 403),
            (&["example.com"], 403),
            (&["example.com:8899"], 403),
            (&["localhost.example.com:8899"], 403),
            (&["127.0.0.1.example.com"], 403),
            (&["0.0.0.0:8899"], 403),
            (&[], 400),
            (&["localhost", "localhost"], 400),
            (&["localhost", "example.com"], 400),
            (&["example.com@localhost"], 400),
            (&["localhost:80:80"], 400),
            (&["localhost:+80"], 400),
            (&["localhost:99999"], 400),
            (&["localhost/x"], 400),
            (&[""], 400),
            (&["[::1"], 400),
        ] {
            assert_eq!(status(&g, hosts, &[]), want, "{hosts:?}");
        }
    }

    #[test]
    fn host_on_another_bind() {
        let open = guard(false, &[], &[]);
        assert_eq!(status(&open, &["db.example.com"], &[]), 200);
        assert_eq!(status(&open, &[], &[]), 400);
        assert_eq!(status(&open, &["a", "b"], &[]), 400);
        let listed = guard(false, &["db.example.com"], &[]);
        assert_eq!(status(&listed, &["db.example.com"], &[]), 200);
        assert_eq!(status(&listed, &["other.example.com"], &[]), 403);
        assert_eq!(status(&listed, &["localhost:8899"], &[]), 200);
    }

    #[test]
    fn origin_on_both_kinds_of_bind() {
        for loopback in [true, false] {
            let g = guard(
                loopback,
                &["nexql.local"],
                &["https://app.example.com/", "vscode-webview://abc"],
            );
            for (host, origins, want) in [
                ("localhost:8899", &[][..], 200),
                ("localhost:8899", &["http://localhost:8899"], 200),
                ("LocalHost:8899", &["http://localhost:8899"], 200),
                ("[::1]:8899", &["http://[::1]:8899"], 200),
                ("nexql.local", &["https://nexql.local"], 200),
                ("nexql.local", &["https://nexql.local:443"], 200),
                ("localhost:8899", &["https://app.example.com"], 200),
                ("localhost:8899", &["https://app.example.com:443"], 200),
                ("localhost:8899", &["vscode-webview://abc"], 200),
                ("localhost:8899", &["http://app.example.com"], 403),
                ("localhost:8899", &["http://localhost:3000"], 403),
                ("localhost:8899", &["http://localhost"], 403),
                ("localhost:8899", &["http://127.0.0.1:8899"], 403),
                ("localhost:8899", &["https://example.com"], 403),
                ("localhost:8899", &["ftp://localhost:8899"], 403),
                ("localhost:8899", &["null"], 403),
                ("localhost:8899", &[""], 403),
                ("localhost:8899", &["http://localhost:8899/x"], 403),
                ("localhost:8899", &["http://a@localhost:8899"], 403),
                (
                    "localhost:8899",
                    &["http://localhost:8899", "http://localhost:8899"],
                    403,
                ),
            ] {
                assert_eq!(status(&g, &[host], origins), want, "{host} {origins:?}");
            }
        }
        // The same foreign name in both headers is still a foreign name.
        let g = guard(true, &[], &[]);
        assert_eq!(
            status(&g, &["example.com:8899"], &["http://example.com:8899"]),
            403
        );
    }

    #[test]
    fn request_target_stands_in_for_a_missing_host() {
        let g = guard(true, &[], &[]);
        let mut headers = HeaderMap::new();
        let local: Uri = "http://localhost:8899/mcp".parse().unwrap();
        let foreign: Uri = "http://example.com/mcp".parse().unwrap();
        assert!(g.check(&local, &headers).is_ok());
        assert_eq!(g.check(&foreign, &headers).unwrap_err().status, 403);
        headers.insert(header::HOST, "localhost:8899".parse().unwrap());
        assert!(g.check(&local, &headers).is_ok());
        assert_eq!(g.check(&foreign, &headers).unwrap_err().status, 400);
    }

    #[test]
    fn rejections_name_the_flag() {
        let g = guard(true, &[], &[]);
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "nexql.local:8899".parse().unwrap());
        let err = g.check(&Uri::from_static("/"), &headers).unwrap_err();
        assert!(err.message.contains("--http-allowed-host nexql.local"));
        headers.insert(header::HOST, "localhost:8899".parse().unwrap());
        headers.insert(header::ORIGIN, "https://example.com".parse().unwrap());
        let err = g.check(&Uri::from_static("/"), &headers).unwrap_err();
        assert!(err.message.contains("--http-allowed-origin"));
    }

    #[test]
    fn bad_settings_are_errors() {
        for host in ["http://nexql.local", "", "a b", "*"] {
            assert!(HttpGuard::new(true, &[host.into()], &[]).is_err(), "{host}");
        }
        for origin in ["nexql.local", "*", "null"] {
            assert!(
                HttpGuard::new(true, &[], &[origin.into()]).is_err(),
                "{origin}"
            );
        }
    }

    #[test]
    fn token_comparison() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abc", "abd"));
        assert!(!token_matches("abc", "ab"));
    }
}
