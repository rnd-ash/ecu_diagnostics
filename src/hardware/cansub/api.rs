//! HTTPS (REST API) and WebSocket connections to a CANsub, verified against
//! the CANsub root certificate.
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore,
    SignatureScheme, StreamOwned,
};
use serde_json::Value;

use crate::hardware::{HardwareError, HardwareResult as Result};

/// Device and network errors are reported as API errors, with the HTTP status
/// as the code where there is one.
pub(crate) fn api_error(code: u32, desc: impl std::fmt::Display) -> HardwareError {
    HardwareError::APIError {
        code,
        desc: format!("CANsub: {desc}"),
    }
}

/// CANsub root certificate, also available from the CANsub documentation.
const ROOT_CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBkDCCATegAwIBAgIUXNdJNtJWKeOF1jo//9d5b4ogt8MwCgYIKoZIzj0EAwIw
FjEUMBIGA1UEAwwLQ0FOc3ViIHJvb3QwHhcNMjYwNDIxMDQ1NDQwWhcNNDYwNDE2
MDQ1NDQwWjAWMRQwEgYDVQQDDAtDQU5zdWIgcm9vdDBZMBMGByqGSM49AgEGCCqG
SM49AwEHA0IABE/d9+b3ev4iv6R2K75IE+V+6Tiy7F0FZCOfh/XgcUDrHjGRFdG1
HM7g77ca+yBXebiZOLAhSaDgVghdF4nCLy6jYzBhMB0GA1UdDgQWBBQLrD8RSEnY
1TuXPi9/acQRBcMD9zAfBgNVHSMEGDAWgBQLrD8RSEnY1TuXPi9/acQRBcMD9zAP
BgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwICBDAKBggqhkjOPQQDAgNHADBE
AiAknEW1MJy1PUO5I8T94ruNSqoFJ0aqrBXM8qBSEmWYhQIgc1wRS3jTucldvwKZ
yXf3o3Cmm+ebthFrKw7Bk5LtbkY=
-----END CERTIFICATE-----
";

const NET_TIMEOUT: Duration = Duration::from_secs(3);

pub type TlsStream = StreamOwned<ClientConnection, TcpStream>;
pub type WebSocket = tungstenite::WebSocket<TlsStream>;

/// The device certificate names the device hostnames, so an IP address can
/// only be checked against the certificate chain.
#[derive(Debug)]
struct ChainOnlyVerifier(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnlyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        // The chain is verified before the name.
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            result => result,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

fn tls_error(error: impl std::fmt::Display) -> HardwareError {
    api_error(0, format!("TLS error: {error}"))
}

/// A CANsub device, addressed by hostname or IP address.
#[derive(Debug)]
pub struct Device {
    /// Host (and non-default port) for the HTTP `Host` header.
    host: String,
    addr: SocketAddr,
    server_name: ServerName<'static>,
    tls: Arc<ClientConfig>,
}

impl Device {
    pub fn new(address: &str) -> Result<Self> {
        let invalid = || api_error(0, format!("invalid device address {address}"));
        let (hostname, port) = match address.rsplit_once(':') {
            Some((hostname, port)) => (hostname, port.parse().map_err(|_| invalid())?),
            None => (address, 443),
        };
        // Resolve once; mDNS lookups can be slow.
        let addr = (hostname, port)
            .to_socket_addrs()
            .map_err(|_| invalid())?
            .find(SocketAddr::is_ipv4)
            .ok_or_else(invalid)?;
        let server_name = ServerName::try_from(hostname.to_string()).map_err(|_| invalid())?;

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(ROOT_CERT.as_bytes()).map_err(tls_error)?)
            .map_err(tls_error)?;
        let verifier =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .build()
                .map_err(tls_error)?;
        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(tls_error)?;
        let tls = if hostname.parse::<IpAddr>().is_ok() {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(ChainOnlyVerifier(verifier)))
        } else {
            builder.with_webpki_verifier(verifier)
        }
        .with_no_client_auth();

        Ok(Self {
            host: if port == 443 {
                hostname.to_string()
            } else {
                address.to_string()
            },
            addr,
            server_name,
            tls: Arc::new(tls),
        })
    }

    fn connect(&self) -> Result<TlsStream> {
        let io = |e: std::io::Error| api_error(0, e);
        let socket = TcpStream::connect_timeout(&self.addr, NET_TIMEOUT).map_err(io)?;
        socket.set_read_timeout(Some(NET_TIMEOUT)).map_err(io)?;
        socket.set_write_timeout(Some(NET_TIMEOUT)).map_err(io)?;
        socket.set_nodelay(true).map_err(io)?;
        let connection =
            ClientConnection::new(self.tls.clone(), self.server_name.clone()).map_err(tls_error)?;
        let mut stream = StreamOwned::new(connection, socket);
        while stream.conn.is_handshaking() {
            stream
                .conn
                .complete_io(&mut stream.sock)
                .map_err(tls_error)?;
        }
        Ok(stream)
    }

    /// Perform a REST API request on a new connection and return the JSON
    /// response body, if any.
    pub fn request(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Option<Value>> {
        let body = body.map(Value::to_string).unwrap_or_default();
        let mut request = format!(
            "{method} /api{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.host,
            body.len()
        );
        if !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
        }
        request.push_str("\r\n");
        request.push_str(&body);

        let mut stream = self.connect()?;
        stream
            .write_all(request.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| api_error(0, e))?;
        let (status, body) = read_response(&mut stream)
            .ok_or_else(|| api_error(0, format!("invalid response to {method} {path}")))?;
        if !(200..300).contains(&status) {
            return Err(api_error(
                status as u32,
                format!("{method} {path} failed with HTTP status {status}"),
            ));
        }
        if body.is_empty() {
            return Ok(None);
        }
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|_| api_error(0, format!("invalid response to {method} {path}")))
    }

    /// Connect the channel WebSocket, which opens the CAN channel.
    pub fn websocket(&self, channel: u8) -> Result<WebSocket> {
        let stream = self.connect()?;
        let url = format!("wss://{}/api/can/{channel}/ws", self.host);
        let (websocket, _) = tungstenite::client(url, stream)
            .map_err(|error| api_error(0, format!("WebSocket error: {error}")))?;
        Ok(websocket)
    }
}

/// Read an HTTP/1.1 response. Returns `None` if it is malformed.
fn read_response(stream: &mut impl Read) -> Option<(u16, Vec<u8>)> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut read_more = |data: &mut Vec<u8>| -> Option<usize> {
        match stream.read(&mut chunk) {
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
                Some(n)
            }
            // A server closing without a TLS close_notify ends the response.
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Some(0),
            Err(_) => None,
        }
    };

    let header_end = loop {
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if read_more(&mut data)? == 0 {
            return None;
        }
    };
    let head = std::str::from_utf8(&data[..header_end]).ok()?;
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = Some(value.parse::<usize>().ok()?);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.eq_ignore_ascii_case("chunked");
            }
        }
    }

    let mut body = data.split_off(header_end);
    if chunked {
        let mut decoded = Vec::new();
        let mut pos = 0;
        loop {
            let Some(line_end) = body[pos..].windows(2).position(|w| w == b"\r\n") else {
                if read_more(&mut body)? == 0 {
                    return None;
                }
                continue;
            };
            let size_line = std::str::from_utf8(&body[pos..pos + line_end]).ok()?;
            let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
            let start = pos + line_end + 2;
            while body.len() < start + size + 2 {
                if read_more(&mut body)? == 0 {
                    return None;
                }
            }
            if size == 0 {
                return Some((status, decoded));
            }
            decoded.extend_from_slice(&body[start..start + size]);
            pos = start + size + 2;
        }
    }
    match content_length {
        Some(len) => {
            while body.len() < len {
                if read_more(&mut body)? == 0 {
                    return None;
                }
            }
            body.truncate(len);
        }
        None => while read_more(&mut body)? > 0 {},
    }
    Some((status, body))
}
