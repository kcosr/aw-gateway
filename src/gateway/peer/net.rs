//! Minimal HTTP/1.1 + rustls transport for the peer execution API.
//!
//! Server binds an existing TCP listener (TLS required outside loopback) with
//! bounded concurrency, handshake/header timeouts, and cooperative shutdown.
//! Client sends one verified, non-redirecting streaming request per call.
use super::SHUTDOWN_GRACE;
use access_async_contracts::{AccessCancellation, BoxAccessFuture};
use access_tls_trust::{
    TlsClientTrustPlan, TlsTrustFileSource, TlsTrustGeneration, TlsTrustLoadLimits,
    TlsTrustLoadWorkspace, TlsTrustRevalidationProgress,
};
use anyhow::{Context, Result, bail, ensure};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Request, Uri, header};
use axum::response::Response;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;

const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const TRUST_WORK_BYTES: u64 = 64 * 1024 * 1024;
const TRUST_DESCRIPTORS: u64 = 16;

struct NeverCancel;

impl AccessCancellation for NeverCancel {
    fn is_cancelled(&self) -> bool {
        false
    }

    fn cancelled(&self) -> BoxAccessFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

fn ensure_loopback_ip(ip: IpAddr) -> Result<()> {
    ensure!(
        ip.is_loopback(),
        "plaintext listener requires loopback address"
    );
    Ok(())
}

fn load_server_tls(cert_chain: &Path, private_key: &Path) -> Result<TlsAcceptor> {
    let certs = CertificateDer::pem_file_iter(cert_chain)
        .with_context(|| format!("open TLS certificate chain {}", cert_chain.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("parse TLS certificate chain {}", cert_chain.display()))?;
    ensure!(!certs.is_empty(), "TLS certificate chain is empty");
    let key = PrivateKeyDer::from_pem_file(private_key)
        .with_context(|| format!("load TLS private key {}", private_key.display()))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configure server TLS versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("configure server TLS identity")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn serve_connection<IO>(io: IO, router: Router, shutdown: CancellationToken) -> Result<()>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT);
    let conn = builder
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(router))
        .with_upgrades();
    tokio::pin!(conn);
    tokio::select! {
        result = &mut conn => result.context("HTTP/1 connection failed"),
        () = shutdown.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, &mut conn).await;
            Ok(())
        }
    }
}

pub(super) async fn serve(
    listener: TcpListener,
    router: Router,
    tls: Option<(&Path, &Path)>,
    shutdown: CancellationToken,
) -> Result<()> {
    let acceptor = match tls {
        Some((cert, key)) => Some(load_server_tls(cert, key)?),
        None => {
            ensure_loopback_ip(listener.local_addr()?.ip())?;
            None
        }
    };

    tracing::info!(address = %listener.local_addr()?, tls = tls.is_some(), "http listener started");
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();

    loop {
        while connections.try_join_next().is_some() {}
        let permit = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            permit = permits.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };
        let stream = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(err) => {
                    tracing::warn!(%err, "peer listener accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let _ = stream.set_nodelay(true);
        let acceptor = acceptor.clone();
        let router = router.clone();
        let conn_shutdown = shutdown.clone();
        connections.spawn(async move {
            let _permit = permit;
            let result = match acceptor {
                Some(acceptor) => {
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(tls_stream)) => {
                            serve_connection(tls_stream, router, conn_shutdown).await
                        }
                        Ok(Err(err)) => Err(err).context("TLS handshake failed"),
                        Err(_) => Err(anyhow::anyhow!("TLS handshake timed out")),
                    }
                }
                None => serve_connection(stream, router, conn_shutdown).await,
            };
            if let Err(err) = result {
                tracing::debug!(%err, "peer server connection closed");
            }
        });
    }

    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(SHUTDOWN_GRACE, drain).await.is_err() {
        connections.abort_all();
    }
    Ok(())
}

struct Endpoint {
    tls: bool,
    host: String,
    connect_host: String,
    port: u16,
    host_header: HeaderValue,
    base_path: String,
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_endpoint(endpoint: &str) -> Result<Endpoint> {
    let uri: Uri = endpoint.parse().context("invalid peer endpoint URI")?;
    ensure!(
        uri.query().is_none(),
        "peer endpoint must not contain a query"
    );
    let (tls, default_port) = match uri.scheme_str() {
        Some("https") => (true, 443),
        Some("http") => (false, 80),
        _ => bail!("peer endpoint scheme must be https or loopback http"),
    };
    let authority = uri
        .authority()
        .context("peer endpoint requires a host authority")?;
    ensure!(
        !authority.as_str().contains('@'),
        "peer endpoint must not contain userinfo"
    );
    let raw_host = authority.host();
    ensure!(!raw_host.is_empty(), "peer endpoint host is empty");
    let connect_host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    if !tls {
        ensure!(
            is_loopback_host(connect_host),
            "plaintext http endpoint is allowed only on loopback"
        );
    }
    let port = authority.port_u16().unwrap_or(default_port);
    ensure!(port != 0, "peer endpoint port must be nonzero");
    let host_value = if port == default_port {
        raw_host.to_owned()
    } else {
        format!("{raw_host}:{port}")
    };
    let host_header = HeaderValue::from_str(&host_value).context("invalid Host header")?;
    let base_path = uri.path().trim_end_matches('/').to_owned();
    Ok(Endpoint {
        tls,
        host: raw_host.to_owned(),
        connect_host: connect_host.to_owned(),
        port,
        host_header,
        base_path,
    })
}

fn build_request_uri(base_path: &str, uri: &Uri) -> Result<Uri> {
    ensure!(
        uri.scheme().is_none() && uri.authority().is_none(),
        "request URI must be origin-form"
    );
    let pq = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("");
    ensure!(
        pq.starts_with('/') && !pq.starts_with("//"),
        "request URI must start with a single '/'"
    );
    let combined = if base_path.is_empty() {
        pq.to_owned()
    } else {
        format!("{base_path}{pq}")
    };
    let parsed: Uri = combined.parse().context("invalid combined request URI")?;
    ensure!(
        parsed.scheme().is_none() && parsed.authority().is_none(),
        "combined request URI must remain origin-form"
    );
    Ok(parsed)
}

fn build_client_tls(
    trust: crate::config::TlsClientTrustMode,
    ca: Option<&Path>,
) -> Result<TlsConnector> {
    use crate::config::TlsClientTrustMode;

    match trust {
        TlsClientTrustMode::Insecure => bail!("insecure TLS trust mode is not supported"),
        TlsClientTrustMode::System => {
            ensure!(
                ca.is_none(),
                "system trust mode does not accept a custom CA path"
            );
        }
        TlsClientTrustMode::Custom | TlsClientTrustMode::SystemPlusCustom => {
            ensure!(ca.is_some(), "custom trust mode requires a CA path");
        }
    }

    let source = ca
        .map(|path| TlsTrustFileSource::new(path).context("invalid custom CA path"))
        .transpose()?;
    let plan = TlsClientTrustPlan::new(
        trust,
        source.as_ref().map(TlsTrustFileSource::authored_source_id),
    )
    .context("invalid TLS trust plan")?;
    let limits = TlsTrustLoadLimits::new(TRUST_WORK_BYTES, TRUST_DESCRIPTORS)
        .context("invalid TLS trust limits")?;
    let generation = TlsTrustGeneration::new(1).context("invalid TLS trust generation")?;
    let mut workspace =
        TlsTrustLoadWorkspace::new(generation, [plan], limits).context("prepare TLS workspace")?;
    let cancel = NeverCancel;

    if matches!(
        trust,
        TlsClientTrustMode::System | TlsClientTrustMode::SystemPlusCustom
    ) {
        workspace
            .load_system(&cancel)
            .context("load system TLS roots")?;
    }
    if let Some(source) = &source {
        workspace
            .load_custom(source, &cancel)
            .context("load custom TLS CA bundle")?;
    }
    while workspace
        .revalidate_next(&cancel)
        .context("revalidate custom TLS CA bundle")?
        != TlsTrustRevalidationProgress::Complete
    {}

    let candidate = workspace.finalize().context("finalize TLS trust")?;
    let prepared = candidate
        .prepared(&plan)
        .context("prepared TLS trust missing")?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configure client TLS versions")?;
    let mut config = prepared
        .install_into_rustls_builder(builder)
        .context("install TLS certificate verifier")?
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn connect_tcp(host: &str, port: u16, loopback_only: bool) -> Result<TcpStream> {
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .context("resolve peer endpoint timed out")?
            .context("resolve peer endpoint failed")?
            .collect();
    ensure!(!addrs.is_empty(), "peer endpoint resolved to no addresses");
    if loopback_only {
        ensure!(
            addrs.iter().all(|addr| addr.ip().is_loopback()),
            "plaintext endpoint resolved to a non-loopback address"
        );
    }
    let mut last_err = None;
    for addr in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(err)) => last_err = Some(err.into()),
            Err(_) => last_err = Some(anyhow::anyhow!("connect to {addr} timed out")),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to connect to peer endpoint")))
}

async fn send_http1<IO>(
    io: IO,
    request: Request<Body>,
    header_timeout: Duration,
) -> Result<Response>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .context("HTTP/1 client handshake failed")?;
    let driver = tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!(%err, "peer HTTP/1 client driver closed");
        }
    });
    // An upload has no response headers until the copier has verified its
    // entire input. Bound time without progress, not total transfer length.
    let progress = Arc::new(tokio::sync::Notify::new());
    let request = if request.uri().path().ends_with("/upload") {
        use futures_util::TryStreamExt;
        let progress = progress.clone();
        request.map(|body| {
            Body::from_stream(body.into_data_stream().inspect_ok(move |bytes| {
                if !bytes.is_empty() {
                    progress.notify_one();
                }
            }))
        })
    } else {
        request
    };
    let response = sender.send_request(request);
    tokio::pin!(response);
    let response = loop {
        tokio::select! {
            result = &mut response => match result {
                Ok(r) => break r,
                Err(error) => {
                    driver.abort();
                    return Err(error).context("HTTP/1 request failed");
                }
            },
            _ = progress.notified() => continue,
            _ = tokio::time::sleep(header_timeout) => {
                driver.abort();
                bail!("HTTP/1 response header timed out");
            }
        }
    };
    Ok(response.map(Body::new))
}

pub(super) async fn request(
    endpoint: &str,
    token: &str,
    trust: crate::config::TlsClientTrustMode,
    ca: Option<&Path>,
    request: Request<Body>,
) -> Result<Response> {
    request_with_timeout(endpoint, token, trust, ca, request, CLIENT_HEADER_TIMEOUT).await
}

async fn request_with_timeout(
    endpoint: &str,
    token: &str,
    trust: crate::config::TlsClientTrustMode,
    ca: Option<&Path>,
    mut request: Request<Body>,
    header_timeout: Duration,
) -> Result<Response> {
    ensure!(!token.is_empty(), "bearer token must not be empty");
    let mut auth =
        HeaderValue::from_str(&format!("Bearer {token}")).context("invalid bearer token")?;
    auth.set_sensitive(true);
    let endpoint = parse_endpoint(endpoint)?;
    *request.uri_mut() = build_request_uri(&endpoint.base_path, request.uri())?;
    request.headers_mut().insert(header::AUTHORIZATION, auth);
    request
        .headers_mut()
        .insert(header::HOST, endpoint.host_header.clone());

    let connector = if endpoint.tls {
        let ca_owned = ca.map(Path::to_path_buf);
        let connector =
            tokio::task::spawn_blocking(move || build_client_tls(trust, ca_owned.as_deref()))
                .await
                .context("TLS trust task failed")??;
        Some(connector)
    } else {
        None
    };

    let tcp = connect_tcp(&endpoint.connect_host, endpoint.port, !endpoint.tls).await?;
    if let Some(connector) = connector {
        let server_name = ServerName::try_from(endpoint.connect_host.clone())
            .with_context(|| format!("invalid TLS server name {}", endpoint.host))?;
        let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .context("client TLS handshake timed out")?
            .context("client TLS handshake failed")?;
        send_http1(tls, request, header_timeout).await
    } else {
        send_http1(tcp, request, header_timeout).await
    }
}

#[cfg(test)]
mod tests {
    mod workspaces;
    use super::*;
    use crate::config::TlsClientTrustMode;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use http_body_util::BodyExt;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    // Synthetic Ed25519 loopback test certificates (valid 2025-2036, SAN DNS:localhost, IP:127.0.0.1).
    const TEST_CA_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIBOzCB7qADAgECAhQQbNPytAUY5yr9eFOdmTaPWgZLNjAFBgMrZXAwHDEaMBgG
A1UEAwwRQVcgUGVlciBUZXN0IFJvb3QwHhcNMjUwMTAxMDAwMDAwWhcNMzYxMjMx
MDAwMDAwWjAcMRowGAYDVQQDDBFBVyBQZWVyIFRlc3QgUm9vdDAqMAUGAytlcAMh
AIVq/bvaV2mLyCcRmOREu1Blt1XxFsqs2IvmDXsRuDAWo0IwQDAPBgNVHRMBAf8E
BTADAQH/MA4GA1UdDwEB/wQEAwICBDAdBgNVHQ4EFgQU9KWRASDE5ss72ti12l2E
AU+erlswBQYDK2VwA0EA1BSO8Cu9m1lEZ8JLVcEFJ5bk4HdP8j1u2jl2IrtVmMhO
UYc2S09QuSJVfM2jYI6mbsoZib+FrkfprLCugqCxAQ==
-----END CERTIFICATE-----
"#;

    const TEST_LEAF_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIBhTCCATegAwIBAgIUQwWSLBE3jZsPCqkIOVZ2PeK20AMwBQYDK2VwMBwxGjAY
BgNVBAMMEUFXIFBlZXIgVGVzdCBSb290MB4XDTI1MDEwMTAwMDAwMFoXDTM2MTIz
MTAwMDAwMFowFDESMBAGA1UEAwwJbG9jYWxob3N0MCowBQYDK2VwAyEAPtPW+cim
xinxPJs9KGSZSsJJZClfrd96fvDGwaokyIKjgZIwgY8wDAYDVR0TAQH/BAIwADAO
BgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMwEYIJ
bG9jYWxob3N0hwR/AAABMB0GA1UdDgQWBBQtQdPaUHzARJWonDfGBtjJrT+ooDAf
BgNVHSMEGDAWgBT0pZEBIMTmyzva2LXaXYQBT56uWzAFBgMrZXADQQALalpnOkRA
mf9wUJViL+Oc+O+ByfRTUXkSZECBzt7jWf9BUdpU4UMrEKqyWAv1kdzbf0xnLLT7
+A4x49UbOLsM
-----END CERTIFICATE-----
"#;

    const TEST_KEY_PEM: &str = r#"-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEIIkHys3UQQAGVFpc469Hyc/WX7kVgB7Gvl1u5q5cSe+P
-----END PRIVATE KEY-----
"#;

    const TEST_OTHER_CA_PEM: &str = r#"-----BEGIN CERTIFICATE-----
MIIBPTCB8KADAgECAhRE9jdFioaLQt0VY4frIY4ZaYgrajAFBgMrZXAwHTEbMBkG
A1UEAwwSQVcgUGVlciBPdGhlciBSb290MB4XDTI1MDEwMTAwMDAwMFoXDTM2MTIz
MTAwMDAwMFowHTEbMBkGA1UEAwwSQVcgUGVlciBPdGhlciBSb290MCowBQYDK2Vw
AyEAX0nlGbJj2TqA6n+LbhtYB4L126ORynQABY1D9YeVDLOjQjBAMA8GA1UdEwEB
/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgIEMB0GA1UdDgQWBBRRLuF8HkxpU1qGPB70
DwU8voQ9ezAFBgMrZXADQQBJ37EZFDk4icdV7m8Y7iMXsbCWhWYUL80xQH7CYuad
AO/DvB/7oIMC69ucOPE2jDYXNWN2gqBL7qmZV+nBCDoP
-----END CERTIFICATE-----
"#;

    fn write_private(dir: &Path, name: &str, contents: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn test_router() -> Router {
        Router::new()
            .route(
                "/echo",
                post(|headers: HeaderMap, body: axum::body::Bytes| async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let host = headers
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    (
                        StatusCode::OK,
                        [("x-seen-auth", auth), ("x-seen-host", host)],
                        body,
                    )
                }),
            )
            .route(
                "/redirect",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "https://example.invalid/elsewhere")],
                    )
                }),
            )
            .route(
                "/stream",
                get(|| async {
                    let (tx, rx) =
                        tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(2);
                    tokio::spawn(async move {
                        let _ = tx
                            .send(Ok(axum::body::Bytes::from_static(b"chunk-1\0")))
                            .await;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        let _ = tx
                            .send(Ok(axum::body::Bytes::from_static(b"chunk-2\xff")))
                            .await;
                    });
                    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                        rx.recv().await.map(|item| (item, rx))
                    });
                    (StatusCode::OK, Body::from_stream(stream))
                }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    StatusCode::OK
                }),
            )
    }

    #[tokio::test]
    async fn https_verified_round_trip_rejects_untrusted_and_no_redirects() {
        // Access Runtime checks every CA path component, including the
        // parent of this directory. A shared /tmp is deliberately untrusted.
        let home = std::env::var_os("HOME").expect("HOME is set");
        let dir = tempfile::Builder::new()
            .prefix(".aw-gateway-peer-tls-test-")
            .tempdir_in(home)
            .unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ca = write_private(&root, "ca.pem", TEST_CA_PEM);
        let cert = write_private(&root, "leaf.pem", TEST_LEAF_PEM);
        let key = write_private(&root, "leaf.key", TEST_KEY_PEM);
        let other = write_private(&root, "other.pem", TEST_OTHER_CA_PEM);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            serve(
                listener,
                test_router(),
                Some((&cert, &key)),
                server_shutdown,
            )
            .await
        });

        let endpoint = format!("https://127.0.0.1:{port}");
        let payload: Vec<u8> = (0u8..=255).cycle().take(128 * 1024).collect();
        let req = Request::builder()
            .method("POST")
            .uri("/echo")
            .body(Body::from(payload.clone()))
            .unwrap();
        let resp = request(
            &endpoint,
            "tok-secret",
            TlsClientTrustMode::Custom,
            Some(&ca),
            req,
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-seen-auth").unwrap(),
            "Bearer tok-secret"
        );
        assert_eq!(
            resp.headers().get("x-seen-host").unwrap(),
            &format!("127.0.0.1:{port}")
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), payload.as_slice());

        // Binary streaming response arrives incrementally through the self-contained driver.
        let streamed = request(
            &endpoint,
            "tok-secret",
            TlsClientTrustMode::Custom,
            Some(&ca),
            Request::builder()
                .uri("/stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(streamed.status(), StatusCode::OK);
        let streamed_bytes = streamed.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(streamed_bytes.as_ref(), b"chunk-1\0chunk-2\xff");

        // Redirects are returned verbatim, never followed.
        let redir = request(
            &endpoint,
            "tok-secret",
            TlsClientTrustMode::Custom,
            Some(&ca),
            Request::builder()
                .uri("/redirect")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(redir.status(), StatusCode::FOUND);

        // Untrusted CA fails TLS verification.
        let bad_ca = request(
            &endpoint,
            "tok-secret",
            TlsClientTrustMode::Custom,
            Some(&other),
            Request::builder()
                .uri("/redirect")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(bad_ca.is_err());

        // Insecure mode and non-origin-form URIs are refused before connecting.
        assert!(
            request(
                &endpoint,
                "tok-secret",
                TlsClientTrustMode::Insecure,
                None,
                Request::builder().uri("/echo").body(Body::empty()).unwrap(),
            )
            .await
            .is_err()
        );
        assert!(
            request(
                &endpoint,
                "tok-secret",
                TlsClientTrustMode::Custom,
                Some(&ca),
                Request::builder()
                    .uri("https://evil.invalid/echo")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .is_err()
        );

        shutdown.cancel();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn loopback_plaintext_guards_and_header_timeout() {
        assert!(ensure_loopback_ip("192.0.2.10".parse().unwrap()).is_err());
        assert!(
            request(
                "http://192.0.2.10:9443",
                "tok",
                TlsClientTrustMode::System,
                None,
                Request::builder().uri("/echo").body(Body::empty()).unwrap(),
            )
            .await
            .is_err()
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server =
            tokio::spawn(
                async move { serve(listener, test_router(), None, server_shutdown).await },
            );

        let endpoint = format!("http://127.0.0.1:{port}");
        let resp = request(
            &endpoint,
            "dev-token",
            TlsClientTrustMode::System,
            None,
            Request::builder()
                .method("POST")
                .uri("/echo")
                .body(Body::from(&b"hello\0world"[..]))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-seen-auth").unwrap(),
            "Bearer dev-token"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"hello\0world");

        // Header timeout fires cleanly on a stalled handler.
        let timed_out = request_with_timeout(
            &endpoint,
            "dev-token",
            TlsClientTrustMode::System,
            None,
            Request::builder().uri("/slow").body(Body::empty()).unwrap(),
            Duration::from_millis(80),
        )
        .await;
        assert!(timed_out.is_err());

        shutdown.cancel();
        server.await.unwrap().unwrap();
    }
    #[tokio::test(start_paused = true)]
    async fn a_progressing_upload_can_outlast_the_response_header_deadline() {
        let (server, client) = tokio::io::duplex(4096);
        let router = Router::new().route(
            "/upload",
            post(|body: axum::body::Bytes| async move {
                assert_eq!(body.len(), 5);
                axum::http::StatusCode::OK
            }),
        );
        let host = tokio::spawn(serve_connection(server, router, CancellationToken::new()));
        let stream = futures_util::stream::unfold(0, |sent| async move {
            if sent == 5 {
                return None;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            Some((Ok::<_, std::convert::Infallible>("x"), sent + 1))
        });
        let req = Request::post("/upload")
            .header("host", "localhost")
            .body(Body::from_stream(stream))
            .unwrap();
        let response = send_http1(client, req, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        host.abort();
    }
}
