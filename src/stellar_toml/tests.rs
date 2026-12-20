use std::{io::Write, sync::Arc};

use rcgen::{generate_simple_self_signed, CertifiedKey};
use reqwest::Certificate;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use tokio_rustls::{
    rustls::{pki_types::PrivatePkcs8KeyDer, ServerConfig},
    TlsAcceptor,
};
use wiremock::{
    matchers::{header, method, path},
    Mock, MockServer, ResponseTemplate,
};

use super::*;

const SDF: &str = include_str!("../../tests/fixtures/stellar_toml/sdf-testanchor.toml");
const COMPLETE: &str = include_str!("../../tests/fixtures/stellar_toml/complete.toml");

#[test]
fn constructs_the_well_known_url_from_a_domain() {
    assert_eq!(
        stellar_toml_url("EXAMPLE.org", "https").unwrap().as_str(),
        "https://example.org/.well-known/stellar.toml"
    );
    assert_eq!(
        stellar_toml_url("bücher.example", "https")
            .unwrap()
            .as_str(),
        "https://xn--bcher-kva.example/.well-known/stellar.toml"
    );
}

#[test]
fn permits_only_public_addresses() {
    for address in ["8.8.8.8", "2606:4700::1111"] {
        assert!(is_public_address(address.parse().unwrap()), "{address}");
    }

    for address in [
        "0.0.0.0",
        "10.0.0.1",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.0.1",
        "172.16.0.1",
        "192.168.0.1",
        "198.18.0.1",
        "203.0.113.1",
        "224.0.0.1",
        "::1",
        "::ffff:127.0.0.1",
        "64:ff9b::1",
        "2001:db8::1",
        "2002::1",
        "3fff::1",
        "fc00::1",
        "fe80::1",
    ] {
        assert!(!is_public_address(address.parse().unwrap()), "{address}");
    }
}

#[tokio::test]
async fn reports_a_connection_error_when_dns_has_no_public_addresses() {
    for (allow_http, expected_scheme) in [(false, "https"), (true, "http")] {
        let options = StellarTomlResolveOptions {
            allow_http,
            ..Default::default()
        };
        let Err(StellarTomlError::Transport(error)) =
            StellarToml::resolve_with_options("localhost", options).await
        else {
            panic!("expected the resolver to reject localhost");
        };
        assert_eq!(error.url().unwrap().scheme(), expected_scheme);
        assert!(error.is_connect());
        let mut causes =
            std::iter::successors(std::error::Error::source(&error), |cause| cause.source());
        assert!(
            causes.any(|cause| cause.to_string() == "host has no public IP addresses"),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn follows_an_allowed_same_scheme_redirect() {
    let server = MockServer::start().await;
    let redirect = format!("{}/stellar.toml", server.uri());
    Mock::given(method("GET"))
        .and(path(WELL_KNOWN_PATH))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", redirect.as_str()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/stellar.toml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SDF))
        .expect(1)
        .mount(&server)
        .await;

    let options = StellarTomlResolveOptions {
        allow_http: true,
        allow_non_public_addresses: true,
        allowed_redirects: 1,
        ..Default::default()
    };
    let mut url = stellar_toml_url("localhost", options.scheme()).unwrap();
    url.set_port(Some(server.address().port())).unwrap();
    let info = resolve_url(client_builder(options).build().unwrap(), url)
        .await
        .unwrap();
    assert_eq!(info, StellarToml::parse(SDF).unwrap());
}

#[tokio::test]
async fn sends_a_user_agent_when_resolving_stellar_toml() {
    let server = MockServer::start().await;
    let user_agent = format!("soroban-client/{}", env!("CARGO_PKG_VERSION"));
    Mock::given(method("GET"))
        .and(path(WELL_KNOWN_PATH))
        .and(header("user-agent", user_agent.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_string(SDF))
        .expect(1)
        .mount(&server)
        .await;

    let options = StellarTomlResolveOptions {
        allow_http: true,
        allow_non_public_addresses: true,
        ..Default::default()
    };
    let mut url = stellar_toml_url("localhost", options.scheme()).unwrap();
    url.set_port(Some(server.address().port())).unwrap();
    let info = resolve_url(client_builder(options).build().unwrap(), url)
        .await
        .unwrap();
    assert_eq!(info, StellarToml::parse(SDF).unwrap());
}

#[tokio::test]
async fn honors_the_configured_request_timeout() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(WELL_KNOWN_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(SDF)
                .set_delay(Duration::from_millis(500)),
        )
        .mount(&server)
        .await;

    let options = StellarTomlResolveOptions {
        allow_http: true,
        allow_non_public_addresses: true,
        timeout: Duration::from_millis(50),
        ..Default::default()
    };
    let mut url = stellar_toml_url("localhost", options.scheme()).unwrap();
    url.set_port(Some(server.address().port())).unwrap();
    assert!(matches!(
        resolve_url(client_builder(options).build().unwrap(), url).await,
        Err(StellarTomlError::Transport(error)) if error.is_timeout()
    ));
}

#[tokio::test]
async fn rejects_redirects_beyond_the_configured_limit() {
    let server = MockServer::start().await;
    for (from, to, hits) in [
        (WELL_KNOWN_PATH, "/first", 2),
        ("/first", "/second", 1),
        ("/second", "/unused", 0),
    ] {
        Mock::given(method("GET"))
            .and(path(from))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", to))
            .expect(hits)
            .mount(&server)
            .await;
    }

    let mut options = StellarTomlResolveOptions {
        allow_http: true,
        allow_non_public_addresses: true,
        ..Default::default()
    };
    let mut url = stellar_toml_url("localhost", options.scheme()).unwrap();
    url.set_port(Some(server.address().port())).unwrap();

    for allowed_redirects in [options.allowed_redirects, 1] {
        options.allowed_redirects = allowed_redirects;
        assert!(matches!(
            resolve_url(client_builder(options).build().unwrap(), url.clone()).await,
            Err(StellarTomlError::Transport(error)) if error.is_redirect()
        ));
    }
}

#[tokio::test]
async fn rejects_an_http_to_https_redirect_in_http_mode() {
    let server = MockServer::start().await;
    let mut target = Url::parse(&server.uri()).unwrap();
    target.set_scheme("https").unwrap();
    Mock::given(method("GET"))
        .and(path(WELL_KNOWN_PATH))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", target.as_str()))
        .expect(1)
        .mount(&server)
        .await;

    let options = StellarTomlResolveOptions {
        allow_http: true,
        allow_non_public_addresses: true,
        allowed_redirects: 1,
        ..Default::default()
    };
    let mut url = stellar_toml_url("localhost", options.scheme()).unwrap();
    url.set_port(Some(server.address().port())).unwrap();
    assert!(matches!(
        resolve_url(client_builder(options).build().unwrap(), url).await,
        Err(StellarTomlError::Transport(error)) if error.is_redirect()
    ));
}

async fn mock_https(response: Vec<u8>) -> Result<StellarToml, StellarTomlError> {
    mock_https_with_redirects(response, 0).await
}

// Use a real local TLS connection. Override DNS only for the test server;
// redirect policy and the HTTPS-only setting still run as in production.
async fn mock_https_with_redirects(
    response: Vec<u8>,
    allowed_redirects: usize,
) -> Result<StellarToml, StellarTomlError> {
    const DOMAIN: &str = "sep1.test";
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec![DOMAIN.to_owned()]).unwrap();
    let certificate = Certificate::from_der(cert.der()).unwrap();
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let client = client_builder(StellarTomlResolveOptions {
        allowed_redirects,
        ..Default::default()
    })
    .add_root_certificate(certificate)
    .resolve(DOMAIN, address)
    .build()
    .unwrap();
    let mut url = stellar_toml_url(DOMAIN, "https").unwrap();
    url.set_port(Some(address.port())).unwrap();

    let server = async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = BufReader::new(acceptor.accept(socket).await.unwrap());
        let mut line = String::new();
        connection.read_line(&mut line).await.unwrap();
        assert_eq!(line, "GET /.well-known/stellar.toml HTTP/1.1\r\n");
        loop {
            line.clear();
            assert_ne!(connection.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        let socket = connection.get_mut();
        // The resolver can close the connection early after rejecting headers or a chunk.
        let _ = socket.write_all(&response).await;
        let _ = socket.shutdown().await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_, result) = tokio::join!(server, resolve_url(client, url));
        result
    })
    .await
    .expect("HTTPS mock timed out")
}

fn fixed_response(body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

#[tokio::test]
async fn fetches_the_well_known_path_and_keeps_linked_currency_as_data() {
    let document = COMPLETE.replace(
        "https://example.org/.well-known/OTHER.toml",
        "https://sep1.test/.well-known/OTHER.toml",
    );
    let info = mock_https(fixed_response(document.as_bytes()))
        .await
        .unwrap();
    assert_eq!(info, StellarToml::parse(&document).unwrap());
}

#[tokio::test]
async fn enforces_the_exact_size_limit() {
    let mut body = b"VERSION = '2.7.0'\n#".to_vec();
    body.extend_from_slice("é".as_bytes());
    body.resize(STELLAR_TOML_MAX_SIZE, b'x');
    let info = mock_https(fixed_response(&body)).await.unwrap();
    assert_eq!(info.version.as_deref(), Some("2.7.0"));

    body.push(b'x');
    assert!(matches!(
        mock_https(fixed_response(&body)).await,
        Err(StellarTomlError::TooLarge)
    ));
}

#[tokio::test]
async fn rejects_an_oversized_stream_without_content_length() {
    let mut body = vec![b'x'; STELLAR_TOML_MAX_SIZE + 1];
    body[0] = b'#';
    let mut response =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    for chunk in body.chunks(8192) {
        write!(&mut response, "{:x}\r\n", chunk.len()).unwrap();
        response.extend_from_slice(chunk);
        response.extend_from_slice(b"\r\n");
    }
    // Omit the terminating chunk: the limit must be detected before reading EOF.
    assert!(matches!(
        mock_https(response).await,
        Err(StellarTomlError::TooLarge)
    ));
}

#[tokio::test]
async fn distinguishes_http_utf8_and_toml_errors() {
    let not_found = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec();
    assert!(matches!(
        mock_https(not_found).await,
        Err(StellarTomlError::HttpStatus(StatusCode::NOT_FOUND))
    ));
    assert!(matches!(
        mock_https(fixed_response(b"# \xff")).await,
        Err(StellarTomlError::InvalidUtf8(_))
    ));
    assert!(matches!(
        mock_https(fixed_response(b"VERSION = [")).await,
        Err(StellarTomlError::InvalidToml(_))
    ));
}

#[tokio::test]
async fn rejects_an_https_to_http_redirect() {
    let insecure = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(WELL_KNOWN_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string(SDF))
        .expect(0)
        .mount(&insecure)
        .await;
    let mut target = Url::parse(&insecure.uri()).unwrap();
    target.set_host(Some("localhost")).unwrap();
    target.set_path(WELL_KNOWN_PATH);
    let redirect = format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n");
    assert!(matches!(
        mock_https_with_redirects(redirect.into_bytes(), 1).await,
        Err(StellarTomlError::Transport(error)) if error.is_redirect()
    ));
    insecure.verify().await;
}

#[tokio::test]
async fn rejects_an_https_redirect_to_an_ip_literal() {
    let redirect = b"HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1/\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n";
    let Err(StellarTomlError::Transport(error)) =
        mock_https_with_redirects(redirect.to_vec(), 1).await
    else {
        panic!("expected the redirect policy to reject an IP literal");
    };
    assert!(error.is_redirect(), "{error:?}");
}
