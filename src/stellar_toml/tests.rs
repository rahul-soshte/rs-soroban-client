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
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

use super::*;

const SDF: &str = include_str!("../../tests/fixtures/stellar_toml/sdf-testanchor.toml");
const COMPLETE: &str = include_str!("../../tests/fixtures/stellar_toml/complete.toml");

#[test]
fn constructs_the_well_known_url_from_a_domain() {
    assert_eq!(
        stellar_toml_url("EXAMPLE.org").unwrap().as_str(),
        "https://example.org/.well-known/stellar.toml"
    );
    assert_eq!(
        stellar_toml_url("bücher.example").unwrap().as_str(),
        "https://xn--bcher-kva.example/.well-known/stellar.toml"
    );
}

// Use a real local TLS connection so the same reqwest HTTPS-only setting used
// in production is exercised. Only the test certificate and port are injected.
async fn mock_https(response: Vec<u8>) -> Result<StellarToml, StellarTomlError> {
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
    let client = client_builder()
        .no_proxy()
        .add_root_certificate(certificate)
        .resolve(DOMAIN, address)
        .build()
        .unwrap();
    let mut url = stellar_toml_url(DOMAIN).unwrap();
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
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: {}{WELL_KNOWN_PATH}\r\nContent-Length: 0\r\n\r\n",
        insecure.uri()
    );
    assert!(matches!(
        mock_https(redirect.into_bytes()).await,
        Err(StellarTomlError::Transport(_))
    ));
    insecure.verify().await;
}
