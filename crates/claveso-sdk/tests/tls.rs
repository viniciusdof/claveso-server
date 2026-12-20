use std::sync::Arc;

use claveso_sdk::{Client, SdkError};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::error::TlsError;

#[tokio::test]
async fn wss_rejects_an_untrusted_certificate() {
    let cert = CertificateDer::from(include_bytes!("../testdata/self-signed-cert.der").to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        include_bytes!("../testdata/self-signed-key.der").to_vec(),
    ));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let _ = acceptor.accept(stream).await;
        }
    });
    let client = Client::builder(format!("https://{addr}")).build().unwrap();
    let Err(SdkError::WebSocket(err)) = client.connect(true).await else {
        panic!("self-signed certificate was accepted");
    };
    let rejected = match err.as_ref() {
        WsError::Tls(TlsError::Rustls(err)) => err.as_ref(),
        WsError::Io(err) => match err
            .get_ref()
            .and_then(|err| err.downcast_ref::<rustls::Error>())
        {
            Some(err) => err,
            None => panic!("expected a TLS error, got {err:?}"),
        },
        other => panic!("expected a TLS error, got {other:?}"),
    };
    assert!(
        matches!(rejected, rustls::Error::InvalidCertificate(_)),
        "{rejected:?}"
    );
}
