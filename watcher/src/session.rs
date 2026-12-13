use crate::paging::UidIndex;
use imap_proto::{MailboxDatum, Response, ResponseCode};
use mailbox_watch_types::{ConfigError, MailboxError};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

pub type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;
pub type ImapSession = imap::Session<TlsStream>;

pub struct Endpoint<'a> {
    pub host: &'a str,
    pub port: u16,
    pub ca_pem: Option<&'a str>,
    pub keep_public_roots: bool,
    pub io_timeout: Duration,
}

/// Opens an implicit-TLS IMAP session and logs in. The server certificate is verified against
/// `ca_pem` when given, otherwise against the public web PKI roots; with `keep_public_roots`,
/// against both. Reads and writes fail after
/// `io_timeout` without progress.
pub fn open(endpoint: &Endpoint, user: &str, password: &str) -> Result<ImapSession, MailboxError> {
    let config = Arc::new(tls_config(endpoint.ca_pem, endpoint.keep_public_roots)?);
    let name = ServerName::try_from(endpoint.host.to_string()).map_err(|e| {
        MailboxError::InvalidConfig(ConfigError::InvalidHost {
            detail: e.to_string(),
        })
    })?;
    let conn = rustls::ClientConnection::new(config, name).map_err(|e| MailboxError::Tls {
        detail: e.to_string(),
    })?;
    let sock = connect(endpoint.host, endpoint.port, endpoint.io_timeout).map_err(|e| {
        MailboxError::Connection {
            detail: format!("connect {}:{}: {e}", endpoint.host, endpoint.port),
        }
    })?;
    sock.set_read_timeout(Some(endpoint.io_timeout))
        .and_then(|_| sock.set_write_timeout(Some(endpoint.io_timeout)))
        .map_err(|e| MailboxError::Connection {
            detail: format!("socket timeout: {e}"),
        })?;
    let mut client = imap::Client::new(rustls::StreamOwned::new(conn, sock));
    // rustls completes the handshake during the first read, so only the greeting can fail it.
    client
        .read_greeting()
        .map_err(|e| handshake_error("greeting", e))?;
    client
        .login(user, password)
        .map_err(|(e, _)| login_error(e))
}

/// Classifies a failed `LOGIN`: a `NO` with a temporary RFC 5530 response code is a server
/// problem, any other `NO` rejects the credentials.
pub fn login_error(error: imap::Error) -> MailboxError {
    match &error {
        imap::Error::No(no) if is_temporary(&no.information) => MailboxError::ServerUnavailable {
            detail: format!("login: {error}"),
        },
        imap::Error::No(_) => MailboxError::AuthenticationFailed {
            detail: format!("login: {error}"),
        },
        _ => imap_error("login", error),
    }
}

/// Whether a `NO` response starts with a response code that RFC 5530 gives for a condition that
/// passes without the operator: `[UNAVAILABLE]`, `[INUSE]`, `[LIMIT]` or `[SERVERBUG]`. The
/// `imap` crate keeps the response code at the start of the text.
fn is_temporary(information: &str) -> bool {
    information
        .trim_start()
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .is_some_and(|(code, _)| {
            ["UNAVAILABLE", "INUSE", "LIMIT", "SERVERBUG"]
                .iter()
                .any(|temporary| code.eq_ignore_ascii_case(temporary))
        })
}

/// What `EXAMINE` reports about a folder.
#[derive(Debug, PartialEq)]
pub struct Examined {
    pub exists: u32,
    pub uid_validity: Option<u32>,
    pub uid_next: Option<u32>,
}

/// Opens `folder` read-only. The `imap` crate's `examine` panics on an untagged `NO` or `BAD`,
/// which RFC 3501 allows as a warning in any response, so the response is parsed here.
pub fn examine<S: Read + Write>(
    session: &mut imap::Session<S>,
    folder: &str,
) -> Result<Examined, MailboxError> {
    let response = session
        .run_command_and_read_response(examine_command(folder))
        .map_err(|e| match e {
            imap::Error::No(_) => MailboxError::FolderUnavailable {
                folder: folder.to_string(),
                detail: e.to_string(),
            },
            e => imap_error(&format!("examine {folder}"), e),
        })?;
    let mut out = Examined {
        exists: 0,
        uid_validity: None,
        uid_next: None,
    };
    for_each_response(&response, |response| match response {
        Response::MailboxData(MailboxDatum::Exists(n)) => out.exists = n,
        Response::Data {
            code: Some(ResponseCode::UidValidity(v)),
            ..
        } => out.uid_validity = Some(v),
        Response::Data {
            code: Some(ResponseCode::UidNext(n)),
            ..
        } => out.uid_next = Some(n),
        _ => {}
    })?;
    Ok(out)
}

/// `EXAMINE` of `folder`, as a quoted string in modified UTF-7.
fn examine_command(folder: &str) -> String {
    let name = encode_folder(folder)
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("EXAMINE \"{name}\"")
}

/// `UID SEARCH query`. A server that completes the command without a `SEARCH` response has not
/// answered it, so that is an error rather than an empty result.
pub fn uid_search<S: Read + Write>(
    session: &mut imap::Session<S>,
    query: &str,
) -> Result<Vec<u32>, MailboxError> {
    let response = session
        .run_command_and_read_response(format!("UID SEARCH {query}"))
        .map_err(|e| imap_error("search", e))?;
    let mut found: Option<Vec<u32>> = None;
    for_each_response(&response, |response| {
        if let Response::MailboxData(MailboxDatum::Search(uids)) = response {
            found.get_or_insert_with(Vec::new).extend(uids);
        }
    })?;
    found.ok_or_else(|| MailboxError::Protocol {
        detail: format!("the server sent no SEARCH response to UID SEARCH {query}"),
    })
}

/// Parses the untagged responses of a command, as returned by `run_command_and_read_response`.
fn for_each_response(
    mut lines: &[u8],
    mut each: impl FnMut(Response<'_>),
) -> Result<(), MailboxError> {
    while !lines.is_empty() {
        match imap_proto::parser::parse_response(lines) {
            Ok((rest, response)) => {
                each(response);
                lines = rest;
            }
            Err(_) => {
                return Err(MailboxError::Protocol {
                    detail: format!(
                        "unparsable response: {}",
                        String::from_utf8_lossy(&lines[..lines.len().min(200)])
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Encodes a Unicode folder name as IMAP modified UTF-7 (RFC 3501 section 5.1.3).
pub fn encode_folder(name: &str) -> String {
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,";
    let mut out = String::new();
    let mut pending: Vec<u16> = Vec::new();
    let flush = |pending: &mut Vec<u16>, out: &mut String| {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|u| u.to_be_bytes()).collect();
        out.push('&');
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            }
        }
        out.push('-');
        pending.clear();
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut pending, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            pending.extend(c.encode_utf16(&mut [0; 2]).iter());
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Classifies an error of the first read, which runs the TLS handshake. rustls reports a failed
/// handshake, such as a rejected certificate, as an I/O error that wraps the `rustls::Error`.
fn handshake_error(step: &str, error: imap::Error) -> MailboxError {
    match &error {
        imap::Error::Io(io)
            if io
                .get_ref()
                .is_some_and(|inner| inner.is::<rustls::Error>()) =>
        {
            MailboxError::Tls {
                detail: format!("{step}: {error}"),
            }
        }
        _ => imap_error(step, error),
    }
}

/// Classifies an error of the IMAP step `step` after the handshake. A TLS error there, such as an
/// alert or a record that does not decrypt, ends the session like a lost connection.
pub fn imap_error(step: &str, error: imap::Error) -> MailboxError {
    let detail = format!("{step}: {error}");
    match &error {
        imap::Error::Io(_) | imap::Error::ConnectionLost | imap::Error::Bye(_) => {
            MailboxError::Connection { detail }
        }
        _ => MailboxError::Protocol { detail },
    }
}

fn tls_config(
    ca_pem: Option<&str>,
    keep_public_roots: bool,
) -> Result<rustls::ClientConfig, MailboxError> {
    let invalid =
        |detail: String| MailboxError::InvalidConfig(ConfigError::InvalidCaPem { detail });
    let mut roots = rustls::RootCertStore::empty();
    let ca_pem = ca_pem.filter(|pem| !pem.trim().is_empty());
    if ca_pem.is_none() || keep_public_roots {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let mut added = 0;
    for cert in CertificateDer::pem_slice_iter(ca_pem.unwrap_or_default().as_bytes()) {
        let cert = cert.map_err(|e| invalid(e.to_string()))?;
        roots.add(cert).map_err(|e| invalid(e.to_string()))?;
        added += 1;
    }
    if ca_pem.is_some() && added == 0 {
        return Err(invalid("caPem contains no PEM certificate".into()));
    }
    Ok(
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls_rustcrypto::provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| MailboxError::Tls {
                detail: e.to_string(),
            })?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// Connects to the first reachable address of `host` within `deadline` per address.
/// `TcpStream::connect_timeout` leaves the socket unconnected on wasm32-wasip2, so this starts a
/// non-blocking connect through wasi-libc and waits for it with `poll`.
fn connect(host: &str, port: u16, deadline: Duration) -> std::io::Result<TcpStream> {
    use std::net::ToSocketAddrs;
    let mut last = std::io::Error::other("the host has no addresses");
    for addr in (host, port).to_socket_addrs()? {
        match connect_addr(addr, deadline) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn connect_addr(addr: std::net::SocketAddr, deadline: Duration) -> std::io::Result<TcpStream> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let os_error = std::io::Error::last_os_error;
    // SAFETY: plain libc socket calls on a descriptor this function owns.
    unsafe {
        let family = if addr.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        let fd = libc::socket(family, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return Err(os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(os_error());
        }
        let mut storage: libc::sockaddr_storage = std::mem::zeroed();
        let len = match addr {
            std::net::SocketAddr::V4(a) => {
                let sa = &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in);
                sa.sin_family = libc::AF_INET as _;
                sa.sin_port = a.port().to_be();
                sa.sin_addr.s_addr = u32::from_ne_bytes(a.ip().octets());
                std::mem::size_of::<libc::sockaddr_in>()
            }
            std::net::SocketAddr::V6(a) => {
                let sa = &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in6);
                sa.sin6_family = libc::AF_INET6 as _;
                sa.sin6_port = a.port().to_be();
                sa.sin6_addr.s6_addr = a.ip().octets();
                std::mem::size_of::<libc::sockaddr_in6>()
            }
        };
        let rc = libc::connect(fd, &storage as *const _ as *const libc::sockaddr, len as _);
        if rc != 0 {
            let err = os_error();
            if err.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(err);
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let millis = deadline.as_millis().min(i32::MAX as u128) as i32;
            match libc::poll(&mut pfd, 1, millis) {
                0 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "connect timed out",
                    ));
                }
                n if n < 0 => return Err(os_error()),
                _ => {}
            }
            let mut so_error: libc::c_int = 0;
            let mut so_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            if libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut so_error as *mut _ as *mut _,
                &mut so_len,
            ) < 0
            {
                return Err(os_error());
            }
            if so_error != 0 {
                return Err(std::io::Error::from_raw_os_error(so_error));
            }
        }
        if libc::fcntl(fd, libc::F_SETFL, flags) < 0 {
            return Err(os_error());
        }
        Ok(TcpStream::from(owned))
    }
}

/// UID lookups and searches over the folder selected in `session`.
pub struct Index<'a, S: Read + Write>(pub &'a mut imap::Session<S>);

impl<S: Read + Write> UidIndex for Index<'_, S> {
    fn uids_at(&mut self, positions: &[u32]) -> Result<Vec<(u32, u32)>, MailboxError> {
        let set = positions
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let fetches = self
            .0
            .fetch(&set, "(UID)")
            .map_err(|e| imap_error("fetch", e))?;
        let expunged = self.0.take_all_unsolicited().any(|r| {
            matches!(
                r,
                imap::types::UnsolicitedResponse::Expunge(_)
                    | imap::types::UnsolicitedResponse::Vanished { .. }
            )
        });
        if expunged {
            return Err(MailboxError::Protocol {
                detail: "the server expunged messages while the watch read positions".into(),
            });
        }
        Ok(fetches
            .iter()
            .filter_map(|f| Some((f.message, f.uid?)))
            .collect())
    }

    fn search(
        &mut self,
        range: RangeInclusive<u32>,
        since: Option<&str>,
    ) -> Result<Vec<u32>, MailboxError> {
        let mut query = format!("UID {}:{}", range.start(), range.end());
        if let Some(since) = since {
            query.push_str(&format!(" SINCE {since}"));
        }
        uid_search(self.0, &query)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examine_quotes_and_escapes_the_folder_name() {
        assert_eq!(examine_command(r#"a"b\c"#), r#"EXAMINE "a\"b\\c""#);
        assert_eq!(examine_command("Entwürfe"), r#"EXAMINE "Entw&APw-rfe""#);
    }

    #[test]
    fn unparsable_responses_are_protocol_errors() {
        assert!(matches!(
            for_each_response(b"* garbage (\r\n", |_| {}),
            Err(MailboxError::Protocol { .. })
        ));
    }

    #[test]
    fn folder_names_use_modified_utf7() {
        assert_eq!(encode_folder("INBOX"), "INBOX");
        assert_eq!(encode_folder("Entwürfe"), "Entw&APw-rfe");
        assert_eq!(encode_folder("旅行"), "&ZcWITA-");
        assert_eq!(
            encode_folder("~peter/mail/台北/日本語"),
            "~peter/mail/&U,BTFw-/&ZeVnLIqe-"
        );
        assert_eq!(encode_folder("A&B"), "A&-B");
        assert_eq!(encode_folder("😀"), "&2D3eAA-");
    }

    #[test]
    fn only_unavailable_login_failures_are_temporary() {
        assert!(is_temporary(
            "[UNAVAILABLE] Temporary authentication backend failure"
        ));
        assert!(!is_temporary(
            "[AUTHENTICATIONFAILED] Invalid credentials (Failure)"
        ));
        assert!(!is_temporary("LOGIN failed. Invalid login/password"));
        assert!(!is_temporary("Invalid credentials [UNAVAILABLE]"));
        for code in ["[INUSE] busy", "[LIMIT] too many", "[ServerBug] oops"] {
            assert!(is_temporary(code), "{code}");
        }
        assert!(!is_temporary("[UNAVAILABLEX] no"));
        assert!(!is_temporary("[ALERT] Invalid credentials"));
        // `NO  [UNAVAILABLE]` with two spaces reaches here with a leading space.
        assert!(is_temporary(" [UNAVAILABLE] try later"));
    }

    #[test]
    fn tls_errors_block_only_during_the_handshake() {
        let tls = || {
            imap::Error::Io(std::io::Error::other(rustls::Error::General(
                "bad record".into(),
            )))
        };
        assert!(matches!(
            handshake_error("greeting", tls()),
            MailboxError::Tls { .. }
        ));
        assert!(matches!(
            imap_error("fetch", tls()),
            MailboxError::Connection { .. }
        ));
        assert!(matches!(
            handshake_error("greeting", imap::Error::ConnectionLost),
            MailboxError::Connection { .. }
        ));
    }

    #[test]
    fn a_ca_pem_without_certificates_is_invalid_config() {
        for pem in [
            "not a certificate",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        ] {
            assert!(
                matches!(
                    tls_config(Some(pem), false),
                    Err(MailboxError::InvalidConfig(
                        ConfigError::InvalidCaPem { .. }
                    ))
                ),
                "{pem}"
            );
        }
        assert!(tls_config(Some("  "), false).is_ok());
        assert!(tls_config(None, false).is_ok());
    }
}
