use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use hyper::Request;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use crate::http::limits;

const ACCEPT_RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub header_read_timeout: Duration,
    pub max_connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_read_timeout: limits::HEADER_READ_TIMEOUT,
            max_connections: limits::MAX_CONNECTIONS,
        }
    }
}

pub async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
    drain: Duration,
) {
    let mut shutdown = pin!(shutdown);
    let (closing, _) = watch::channel(false);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, remote)) => {
                    while connections.try_join_next().is_some() {}
                    if connections.len() >= limits.max_connections {
                        continue;
                    }
                    if let Err(err) = stream.set_nodelay(true) {
                        tracing::debug!(error = %err, "cannot set TCP_NODELAY");
                    }
                    connections.spawn(connection(
                        stream,
                        remote,
                        router.clone(),
                        limits,
                        closing.subscribe(),
                    ));
                }
                Err(err) => {
                    if !matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) {
                        tracing::error!(error = %err, "accept failed");
                        tokio::time::sleep(ACCEPT_RETRY).await;
                    }
                }
            },
        }
    }
    drop(listener);
    let _ = closing.send(true);
    let drained = tokio::time::timeout(drain, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tracing::warn!("connections still open after the drain timeout; closing them");
    }
}

async fn connection(
    stream: TcpStream,
    remote: SocketAddr,
    router: Router,
    limits: Limits,
    mut closing: watch::Receiver<bool>,
) {
    let service = service_fn(move |mut request: Request<Incoming>| {
        request
            .extensions_mut()
            .insert(ConnectInfo::<SocketAddr>(remote));
        let router = router.clone();
        async move { router.oneshot(request).await }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout)
        .max_headers(limits::MAX_HEADERS)
        .max_header_size(limits::MAX_HEADER_BYTES)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades();
    let mut connection = pin!(connection);
    tokio::select! {
        result = connection.as_mut() => {
            if let Err(err) = result {
                tracing::debug!(%remote, error = %err, "connection closed with an error");
            }
        }
        _ = closing.changed() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::get;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_util::sync::CancellationToken;

    use super::*;

    async fn start(
        router: Router,
        limits: Limits,
    ) -> (SocketAddr, CancellationToken, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = CancellationToken::new();
        let shutdown = token.clone();
        let server = tokio::spawn(async move {
            serve(
                listener,
                router,
                limits,
                async move { shutdown.cancelled().await },
                Duration::from_secs(1),
            )
            .await;
        });
        (addr, token, server)
    }

    async fn request(addr: SocketAddr, headers: &[u8]) -> String {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(headers).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn a_client_that_never_finishes_its_headers_is_disconnected() {
        let router = Router::new().route("/", get(|| async { "ok" }));
        let limits = Limits {
            header_read_timeout: Duration::from_millis(50),
            ..Limits::default()
        };
        let (addr, stop, server) = start(router, limits).await;

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n")
            .await
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(30), async {
            let mut buf = [0u8; 64];
            loop {
                match client.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the unfinished request stayed open");

        stop.cancel();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_idle_keep_alive_connection_is_disconnected() {
        let router = Router::new().route("/", get(|| async { "ok" }));
        let limits = Limits {
            header_read_timeout: Duration::from_millis(50),
            ..Limits::default()
        };
        let (addr, stop, server) = start(router, limits).await;

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(30), async {
            let mut buf = [0u8; 1024];
            loop {
                match client.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the idle connection stayed open");

        stop.cancel();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn finished_connections_free_their_slot() {
        let router = Router::new().route("/", get(|| async { "ok" }));
        let limits = Limits {
            max_connections: 1,
            ..Limits::default()
        };
        let (addr, stop, server) = start(router, limits).await;

        for attempt in 0..5 {
            let response = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let response = request(
                        addr,
                        b"GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                    if !response.is_empty() {
                        return response;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the finished connection slot was not freed");
            assert!(
                response.starts_with("HTTP/1.1 200"),
                "attempt {attempt}: {response}"
            );
        }

        stop.cancel();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn handlers_see_the_peer_address() {
        let router = Router::new().route(
            "/",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
        );
        let (addr, stop, server) = start(router, Limits::default()).await;

        let response = request(
            addr,
            b"GET / HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("127.0.0.1:"), "{response}");

        stop.cancel();
        server.await.unwrap();
    }
}
