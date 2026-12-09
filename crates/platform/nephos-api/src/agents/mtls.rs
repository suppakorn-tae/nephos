//! The agent listener: mutual TLS against the panel CA; the client cert's fingerprint goes into each request.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;

use axum::Extension;
use axum::Router;
use hyper::service::Service as HyperService;
use rustls::server::WebPkiClientVerifier;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::TlsAcceptor;
use tower::Service as TowerService;
use tracing::{debug, info};

use super::ClientCertFingerprint;
use super::ca::{RcgenCa, cert_fingerprint};

/// Decodes a PEM certificate or key block into DER bytes.
fn pem_decode(pem: &str) -> io::Result<Vec<u8>> {
    use base64::Engine as _;
    let b64: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Adapts an axum `Router` (= `Router<()>`, which implements `tower::Service`)
/// to `hyper::service::Service<Request<Incoming>>` so it can be driven by
/// `hyper_util::server::conn::auto::Builder`.
struct AgentService {
    app: Router,
}

impl HyperService<http::Request<hyper::body::Incoming>> for AgentService {
    type Response = http::Response<axum::body::Body>;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, req: http::Request<hyper::body::Incoming>) -> Self::Future {
        let app = self.app.clone();
        Box::pin(async move {
            let (parts, body) = req.into_parts();
            let axum_body = axum::body::Body::new(body);
            let req = http::Request::from_parts(parts, axum_body);
            let mut svc = app;
            match TowerService::call(&mut svc, req).await {
                Ok(res) => Ok(res),
                Err(e) => {
                    let mut res = http::Response::new(axum::body::Body::empty());
                    *res.status_mut() = http::StatusCode::INTERNAL_SERVER_ERROR;
                    let _ = e;
                    Ok(res)
                }
            }
        })
    }
}

/// Serves `app` over mutual TLS on `listener`. Client certificates are verified
/// against `ca`; the verified leaf certificate's SHA-256 fingerprint is passed
/// to each request as a [`ClientCertFingerprint`] extension.
pub async fn serve_agent_tls(
    listener: tokio::net::TcpListener,
    app: Router,
    ca: Arc<RcgenCa>,
    host: &str,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    // Issue a fresh server certificate for this host.
    let (cert_pem, key_pem) = ca.issue_server_cert(host).map_err(io::Error::other)?;
    let cert_der = pem_decode(&cert_pem)?;
    let key_der = pem_decode(&key_pem)?;

    // Trust the panel CA as the root for client certificate verification.
    let ca_der = pem_decode(&ca.cert_pem())?;
    let mut root_store = rustls::RootCertStore::empty();
    root_store
        .add(CertificateDer::from(ca_der))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let verifier = WebPkiClientVerifier::builder(Arc::new(root_store))
        .build()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    let certs = vec![CertificateDer::from(cert_der)];
    let key_der: &'static [u8] = Box::leak(key_der.into_boxed_slice());
    let pkcs8 = PrivatePkcs8KeyDer::from(key_der);
    let key = PrivateKeyDer::Pkcs8(pkcs8);

    let mut config = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    let acceptor = TlsAcceptor::from(Arc::new(config));
    let mut shutdown = Box::pin(shutdown);

    info!("agent mTLS listener starting");

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("agent mTLS listener shutting down");
                break;
            }
            result = listener.accept() => {
                let (stream, addr) = match result {
                    Ok(conn) => conn,
                    Err(e) => {
                        debug!(%e, "agent listener accept failed");
                        continue;
                    }
                };
                let acceptor = acceptor.clone();
                let app = app.clone();
                tokio::spawn(async move {
                    match acceptor.accept(stream).await {
                        Ok(tls_conn) => {
                            let peer_certs = match tls_conn.get_ref().1.peer_certificates() {
                                Some(certs) => certs,
                                None => {
                                    debug!(%addr, "agent TLS connection had no peer certificate");
                                    return;
                                }
                            };
                            let der = peer_certs[0].as_ref();
                            let fp = cert_fingerprint(der);
                            let io = hyper_util::rt::TokioIo::new(tls_conn);
                            let app_with_fp = app.clone().layer(Extension(ClientCertFingerprint(fp)));
                            let service = AgentService { app: app_with_fp };
                            let builder =
                                hyper_util::server::conn::auto::Builder::new(
                                    hyper_util::rt::TokioExecutor::new(),
                                );
                            if let Err(e) = builder.serve_connection(io, service).await {
                                debug!(%addr, %e, "agent connection failed");
                            }
                        }
                        Err(e) => {
                            debug!(%addr, %e, "agent TLS handshake failed");
                        }
                    }
                });
            }
        }
    }

    Ok(())
}
