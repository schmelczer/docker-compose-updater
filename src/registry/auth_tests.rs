// Deterministic private-registry exchanges over TLS with an ephemeral trust root.
use super::*;
use openssl::{
    asn1::{Asn1Integer, Asn1Time},
    bn::BigNum,
    hash::MessageDigest,
    pkey::PKey,
    rsa::Rsa,
    ssl::{SslAcceptor, SslMethod},
    x509::{extension::SubjectAlternativeName, X509Name, X509},
};
use std::io::{BufRead, BufReader, Write};

fn tls_identity() -> (SslAcceptor, reqwest::Certificate) {
    let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let mut name = X509Name::builder().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();
    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_serial_number(&Asn1Integer::from_bn(&BigNum::from_u32(1).unwrap()).unwrap())
        .unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_pubkey(&key).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    let names = SubjectAlternativeName::new()
        .ip("127.0.0.1")
        .build(&cert.x509v3_context(None, None))
        .unwrap();
    cert.append_extension(names).unwrap();
    cert.sign(&key, MessageDigest::sha256()).unwrap();
    let cert = cert.build();
    let mut tls = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
    tls.set_certificate(&cert).unwrap();
    tls.set_private_key(&key).unwrap();
    (
        tls.build(),
        reqwest::Certificate::from_der(&cert.to_der().unwrap()).unwrap(),
    )
}

#[tokio::test]
async fn credentialed_registry_recovers_and_supports_bearer_and_basic() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let (tls, root) = tls_identity();
    let challenge = format!("WWW-Authenticate: Bearer realm=\"{url}/token\",service=\"test\",scope=\"repository:org/app:pull\"\r\n");
    let listing = tests::response("200 OK", "", r#"{"name":"org/app","tags":["2.0"]}"#);
    let bearer = tests::response("401 Unauthorized", &challenge, "");
    let steps = [
        ("GET /v2/", None, bearer.clone()),
        (
            "GET /token?",
            Some("Basic dXNlcjpwYXNz"),
            tests::response("503 Service Unavailable", "", ""),
        ),
        ("GET /v2/", None, bearer),
        (
            "GET /token?",
            Some("Basic dXNlcjpwYXNz"),
            tests::response("200 OK", "", r#"{"access_token":"fixture"}"#),
        ),
        ("GET /v2/", Some("Bearer fixture"), listing.clone()),
        (
            "GET /v2/",
            None,
            tests::response(
                "401 Unauthorized",
                "WWW-Authenticate: Basic realm=\"private\"\r\n",
                "",
            ),
        ),
        ("GET /v2/", Some("Basic dXNlcjpwYXNz"), listing),
    ];
    let server = std::thread::spawn(move || {
        for (path, auth, response) in steps {
            let (tcp, _) = listener.accept().unwrap();
            let mut socket = tls.accept(tcp).unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with(path));
            let mut authorization = None;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                if name.eq_ignore_ascii_case("authorization") {
                    authorization = Some(value.trim().to_owned());
                }
            }
            assert_eq!(authorization.as_deref(), auth);
            socket.write_all(response.as_bytes()).unwrap();
        }
    });
    let mut client = tests::client_for_mock(&url, 0);
    let registry = client.config.registries.get_mut("test.registry").unwrap();
    registry.username = Some("user".into());
    registry.auth_token = Some("pass".into());
    client.http_client = HttpClient::builder()
        .no_proxy()
        .add_root_certificate(root)
        .build()
        .unwrap();
    let image = ImageRef::parse("test.registry/org/app:1.0").unwrap();
    assert!(client.get_available_versions(&image).await.is_err());
    assert!(!client.has_rejected_credentials("test.registry"));
    for _ in 0..2 {
        assert_eq!(
            client.get_available_versions(&image).await.unwrap()[0].original,
            "2.0"
        );
    }
    server.join().unwrap();
}
