//! HTTP/3 (QUIC) listener for the same Axum router as HTTPS.
//!
//! Browsers discover HTTP/3 through `Alt-Svc` on the TCP HTTPS port. Console
//! and event WebSockets stay on HTTP/1.1 because browsers still open `wss://`
//! over TCP.

use std::fs::File;
use std::io::BufReader;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::sync::watch;

use crate::DaemonError;

pub fn with_alt_svc(app: Router, port: u16) -> Router {
    let value = format!("h3=\":{port}\"; ma=86400");
    app.layer(middleware::from_fn(move |req: Request, next: Next| {
        let value = value.clone();
        async move {
            let mut response: Response = next.run(req).await;
            if let Ok(header_value) = HeaderValue::from_str(&value) {
                response.headers_mut().insert(header::ALT_SVC, header_value);
            }
            response
        }
    }))
}

pub async fn serve(
    addr: SocketAddr,
    cert: &Path,
    key: &Path,
    app: Router,
    mut stop: watch::Receiver<bool>,
) -> Result<(), DaemonError> {
    crate::install_rustls_provider();
    let endpoint = bind_endpoint(addr, cert, key)?;
    tracing::info!(%addr, "pertiskd https (http/3 quic)");

    loop {
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => {
                endpoint.close(0u32.into(), b"shutdown");
                break;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break;
                };
                let app = app.clone();
                tokio::spawn(async move {
                    if let Err(err) = serve_connection(incoming, app).await {
                        tracing::debug!(error = %err, "http/3 connection ended");
                    }
                });
            }
        }
    }

    let _ = tokio::time::timeout(Duration::from_secs(5), endpoint.wait_idle()).await;
    Ok(())
}

fn bind_endpoint(
    addr: SocketAddr,
    cert: &Path,
    key: &Path,
) -> Result<quinn::Endpoint, DaemonError> {
    let server_config = quic_server_config(cert, key)?;
    quinn::Endpoint::server(server_config, addr)
        .map_err(|err| std::io::Error::other(format!("http/3 bind {addr}: {err}")).into())
}

fn quic_server_config(cert: &Path, key: &Path) -> Result<quinn::ServerConfig, DaemonError> {
    let certs = load_certs(cert)?;
    let key = load_key(key)?;
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    // API writes (login, VM power) must not ride 0-RTT replay.
    tls.max_early_data_size = 0;

    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)
            .map_err(|err| std::io::Error::other(err.to_string()))?,
    ));
    let transport = Arc::get_mut(&mut server_config.transport).expect("fresh quic transport");
    transport.max_concurrent_bidi_streams(256u32.into());
    transport.max_concurrent_uni_streams(256u32.into());
    transport.max_idle_timeout(Some(
        Duration::from_secs(90)
            .try_into()
            .map_err(|err| std::io::Error::other(format!("{err}")))?,
    ));
    Ok(server_config)
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, DaemonError> {
    let mut reader = BufReader::new(std::fs::File::open(path)?);
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| std::io::Error::other(format!("tls cert {}: {err}", path.display())))?;
    if certs.is_empty() {
        return Err(std::io::Error::other(format!(
            "tls cert {} has no certificates",
            path.display()
        ))
        .into());
    }
    Ok(certs)
}

fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>, DaemonError> {
    let file = File::open(path)?;
    rustls_pemfile::private_key(&mut BufReader::new(file))
        .map_err(|err| std::io::Error::other(format!("tls key {}: {err}", path.display())))?
        .ok_or_else(|| {
            std::io::Error::other(format!("tls key {} has no private key", path.display())).into()
        })
}

async fn serve_connection(incoming: quinn::Incoming, app: Router) -> Result<(), String> {
    let conn = incoming.await.map_err(|err| err.to_string())?;
    let h3_conn = h3::server::builder()
        .build(h3_quinn::Connection::new(conn))
        .await
        .map_err(|err| err.to_string())?;
    h3_axum::serve_h3_connection_with_axum(app, h3_conn)
        .await
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use bytes::{Buf, Bytes};
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};

    #[derive(Debug)]
    struct SkipVerify;

    impl ServerCertVerifier for SkipVerify {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    async fn h3_get(
        addr: SocketAddr,
        path: &str,
    ) -> Result<(axum::http::StatusCode, Bytes), String> {
        crate::install_rustls_provider();
        let mut tls = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SkipVerify))
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let mut client_config = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls)
                .map_err(|err| err.to_string())?,
        ));
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(
            Duration::from_secs(10)
                .try_into()
                .map_err(|err| format!("{err}"))?,
        ));
        client_config.transport_config(Arc::new(transport));

        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap())
            .map_err(|err| err.to_string())?;
        endpoint.set_default_client_config(client_config);
        let conn = endpoint
            .connect(addr, "localhost")
            .map_err(|err| err.to_string())?
            .await
            .map_err(|err| err.to_string())?;
        let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
            .await
            .map_err(|err| err.to_string())?;
        tokio::spawn(async move {
            let _ = driver.wait_idle().await;
        });
        let req = axum::http::Request::builder()
            .method("GET")
            .uri(format!("https://localhost{path}"))
            .body(())
            .map_err(|err| err.to_string())?;
        let mut stream = send_request
            .send_request(req)
            .await
            .map_err(|err| err.to_string())?;
        stream.finish().await.map_err(|err| err.to_string())?;
        let response = stream
            .recv_response()
            .await
            .map_err(|err| err.to_string())?;
        let mut body = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.map_err(|err| err.to_string())? {
            while chunk.has_remaining() {
                let bytes = chunk.chunk();
                body.extend_from_slice(bytes);
                let n = bytes.len();
                chunk.advance(n);
            }
        }
        Ok((response.status(), Bytes::from(body)))
    }

    #[tokio::test]
    async fn http3_health_uses_quic() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        crate::tls::ensure_self_signed(&cert, &key).unwrap();

        let app = with_alt_svc(
            Router::new().route("/v1/health", get(|| async { "ok" })),
            7443,
        );
        let endpoint = bind_endpoint("127.0.0.1:0".parse().unwrap(), &cert, &key).unwrap();
        let addr = endpoint.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let app = app.clone();
                tokio::spawn(async move {
                    let _ = serve_connection(incoming, app).await;
                });
            }
        });

        let mut last_err = None;
        for _ in 0..40 {
            match tokio::time::timeout(Duration::from_secs(2), h3_get(addr, "/v1/health")).await {
                Ok(Ok((status, body))) => {
                    assert_eq!(status, axum::http::StatusCode::OK);
                    assert_eq!(&body[..], b"ok");
                    return;
                }
                Ok(Err(err)) => {
                    last_err = Some(err);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => {
                    last_err = Some(err.to_string());
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        }
        panic!("http/3 health failed: {last_err:?}");
    }
}
