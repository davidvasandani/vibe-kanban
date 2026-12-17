use std::{
    borrow::Cow,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    extract::{
        FromRef, FromRequestParts,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::request::Parts,
    response::IntoResponse,
};
use deployment::Deployment;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use relay_control::signing::{RelaySigningService, RequestSignature};
use relay_ws::{SignedAxumSocket, signed_axum_websocket};

use crate::{DeploymentImpl, middleware::RelayRequestSignatureContext};

/// Default idle interval after which a keepalive Ping is sent. Cloudflare drops
/// websockets that carry no traffic for ~100-125s, so this must stay well below.
const DEFAULT_KEEPALIVE_SECS: u64 = 30;
/// Env override for the keepalive interval in seconds; `0` disables keepalive.
const KEEPALIVE_ENV: &str = "VK_WS_KEEPALIVE_SECS";
/// Upper bound for the env override.
const MAX_KEEPALIVE_SECS: u64 = 86_400;
/// A keepalive send must not park a stream task on a half-open peer.
const KEEPALIVE_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Distinct payload so the matching Pong is not confused with a handler's own
/// application-level ping (e.g. cluster metrics).
const KEEPALIVE_PAYLOAD: &[u8] = b"vk-keepalive";

fn keepalive_interval_from_env() -> Option<Duration> {
    let secs = std::env::var(KEEPALIVE_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_KEEPALIVE_SECS);
    // Cap so `Instant + interval` can never overflow.
    (secs > 0).then(|| Duration::from_secs(secs.min(MAX_KEEPALIVE_SECS)))
}

struct RelaySigningContext {
    request_signature: RequestSignature,
    signing: RelaySigningService,
}

enum SigningMode {
    LocalPlain,
    RelaySigned(RelaySigningContext),
    RelayMissingSession,
}

pub struct SignedWsUpgrade {
    ws: WebSocketUpgrade,
    signing_mode: SigningMode,
}

impl<S> FromRequestParts<S> for SignedWsUpgrade
where
    S: Send + Sync,
    DeploymentImpl: FromRef<S>,
{
    type Rejection = axum::extract::ws::rejection::WebSocketUpgradeRejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let ws = WebSocketUpgrade::from_request_parts(parts, state).await?;
        let deployment = DeploymentImpl::from_ref(state);
        let relay_ctx = parts
            .extensions
            .get::<RelayRequestSignatureContext>()
            .cloned();

        let signing_mode = if let Some(ctx) = relay_ctx {
            let peer_verify_key = deployment
                .relay_signing()
                .get_session_peer_key(ctx.signing_session_id)
                .await;
            if peer_verify_key.is_some() {
                SigningMode::RelaySigned(RelaySigningContext {
                    request_signature: ctx,
                    signing: deployment.relay_signing().clone(),
                })
            } else {
                SigningMode::RelayMissingSession
            }
        } else {
            SigningMode::LocalPlain
        };

        Ok(Self { ws, signing_mode })
    }
}

enum WebSocketInner {
    Plain(Box<WebSocket>),
    Signed(Box<SignedAxumSocket>),
}

impl SignedWsUpgrade {
    pub fn protocols<I>(mut self, protocols: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<Cow<'static, str>>,
    {
        self.ws = self.ws.protocols(protocols);
        self
    }

    pub fn on_upgrade<F, Fut>(self, callback: F) -> impl IntoResponse
    where
        F: FnOnce(MaybeSignedWebSocket) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let relay_signing = match self.signing_mode {
            SigningMode::RelaySigned(params) => Some(params),
            SigningMode::LocalPlain => None,
            SigningMode::RelayMissingSession => {
                tracing::warn!(
                    "Rejecting relayed WebSocket upgrade: signing session expired or missing"
                );
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            }
        };

        self.ws.on_upgrade(move |socket| async move {
            let inner = match relay_signing {
                Some(ctx) => {
                    match signed_axum_websocket(&ctx.signing, &ctx.request_signature, socket).await
                    {
                        Ok(signed) => WebSocketInner::Signed(Box::new(signed)),
                        Err(e) => {
                            tracing::warn!(
                                session_id = %ctx.request_signature.signing_session_id,
                                error = %e,
                                "Failed to create signed WebSocket"
                            );
                            return;
                        }
                    }
                }
                None => WebSocketInner::Plain(Box::new(socket)),
            };
            callback(MaybeSignedWebSocket::new(inner)).await;
        })
    }
}

pub struct MaybeSignedWebSocket {
    inner: WebSocketInner,
    keepalive: Option<Duration>,
    last_sent: tokio::time::Instant,
    /// Deadline for a keepalive Ping that is buffered but not yet flushed. It
    /// persists across `recv()` cancellation so a stalled write is still
    /// bounded and never re-queued.
    ping_write_deadline: Option<tokio::time::Instant>,
    /// A keepalive send stalled; the transport is dropped without a flush.
    broken: bool,
}

impl MaybeSignedWebSocket {
    fn new(inner: WebSocketInner) -> Self {
        Self {
            inner,
            keepalive: keepalive_interval_from_env(),
            last_sent: tokio::time::Instant::now(),
            ping_write_deadline: None,
            broken: false,
        }
    }

    /// Whether this socket wraps every frame in a signed envelope.
    ///
    /// Callers need this to know whether WebSocket **control** frames are
    /// usable: the signed wrapper encodes an outgoing frame as an application
    /// binary message and drops incoming `Ping`/`Pong` on receipt
    /// (`crates/relay-ws/src/signed.rs`), so a ping/pong liveness check works
    /// only on the plain path and would time out on a healthy relayed one.
    pub fn is_signed(&self) -> bool {
        matches!(self.inner, WebSocketInner::Signed(_))
    }

    /// Flush a buffered keepalive Ping under its deadline and clear the state,
    /// so application writes and `close()` are never bounded by (or blocked
    /// behind) a Ping left behind by a cancelled `recv()`.
    async fn settle_ping(&mut self) -> anyhow::Result<()> {
        let Some(deadline) = self.ping_write_deadline else {
            return Ok(());
        };
        match tokio::time::timeout_at(deadline, SinkExt::flush(&mut *self)).await {
            Ok(Ok(())) => {
                self.ping_write_deadline = None;
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(_) => {
                self.broken = true;
                Err(anyhow::anyhow!("websocket keepalive ping send stalled"))
            }
        }
    }

    async fn send_raw(&mut self, message: Message) -> anyhow::Result<()> {
        match &mut self.inner {
            WebSocketInner::Plain(ws) => SinkExt::send(ws, message)
                .await
                .map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => ws.send(message).await,
        }
    }

    pub async fn send(&mut self, message: Message) -> anyhow::Result<()> {
        if self.broken {
            return Err(anyhow::anyhow!("websocket keepalive ping send stalled"));
        }
        self.settle_ping().await?;
        let result = self.send_raw(message).await;
        self.last_sent = tokio::time::Instant::now();
        result
    }

    async fn recv_raw(&mut self) -> anyhow::Result<Option<Message>> {
        match &mut self.inner {
            WebSocketInner::Plain(ws) => match ws.next().await {
                Some(Ok(msg)) => Ok(Some(msg)),
                Some(Err(e)) => Err(anyhow::Error::from(e)),
                None => Ok(None),
            },
            WebSocketInner::Signed(ws) => ws.recv().await,
        }
    }

    /// Receive the next frame. While the connection is otherwise idle (nothing
    /// sent for the keepalive interval) a `Ping` is sent so intermediaries such
    /// as Cloudflare do not cull the socket. A failed ping is returned as an
    /// error, which callers already treat as a closed stream.
    ///
    /// On a relay-signed socket the ping travels inside a signed envelope and
    /// is dropped by the receiver, so it never surfaces as data.
    pub async fn recv(&mut self) -> anyhow::Result<Option<Message>> {
        let Some(interval) = self.keepalive else {
            return self.recv_raw().await;
        };
        loop {
            if self.broken {
                return Err(anyhow::anyhow!("websocket keepalive ping send stalled"));
            }
            // Finish a buffered keepalive Ping first, bounded by its deadline.
            if let Some(deadline) = self.ping_write_deadline {
                match tokio::time::timeout_at(deadline, SinkExt::flush(&mut *self)).await {
                    Ok(Ok(())) => self.ping_write_deadline = None,
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {
                        self.broken = true;
                        continue;
                    }
                }
            }
            let due = self.last_sent + interval;
            match tokio::time::timeout_at(due, self.recv_raw()).await {
                // Answer to our keepalive Ping; callers must not see it
                // (several treat any non-text frame as a disconnect).
                Ok(Ok(Some(Message::Pong(payload)))) if payload.as_ref() == KEEPALIVE_PAYLOAD => {}
                Ok(result) => return result,
                Err(_) => {
                    // Set the deadline and `last_sent` before the write so a
                    // cancelled `recv()` neither re-queues nor unbounds it.
                    self.last_sent = tokio::time::Instant::now();
                    self.ping_write_deadline = Some(self.last_sent + KEEPALIVE_SEND_TIMEOUT);
                    let ping = Message::Ping(KEEPALIVE_PAYLOAD.to_vec().into());
                    let deadline = self.last_sent + KEEPALIVE_SEND_TIMEOUT;
                    match tokio::time::timeout_at(deadline, SinkExt::feed(&mut *self, ping)).await {
                        Ok(result) => result?,
                        Err(_) => {
                            self.broken = true;
                            continue;
                        }
                    }
                }
            }
        }
    }

    pub async fn close(&mut self) -> anyhow::Result<()> {
        if self.settle_ping().await.is_err() || self.broken {
            // A flush would block on the same stalled write; dropping the
            // socket tears the transport down.
            return Ok(());
        }
        match &mut self.inner {
            WebSocketInner::Plain(ws) => SinkExt::close(ws).await.map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => ws.close().await,
        }
    }
}

impl Stream for MaybeSignedWebSocket {
    type Item = Result<Message, anyhow::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws)
                .poll_next(cx)
                .map(|opt| opt.map(|r| r.map_err(anyhow::Error::from))),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_next(cx),
        }
    }
}

impl Sink<Message> for MaybeSignedWebSocket {
    type Error = anyhow::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_ready(cx).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_ready(cx),
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).start_send(item).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).start_send(item),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_flush(cx).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        match &mut this.inner {
            WebSocketInner::Plain(ws) => Pin::new(ws).poll_close(cx).map_err(anyhow::Error::from),
            WebSocketInner::Signed(ws) => Pin::new(ws).poll_close(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, extract::ws::WebSocketUpgrade, response::Response, routing::get};
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::Message as ClientMessage;

    use super::*;

    async fn serve_forwarding(
        keepalive: Duration,
    ) -> (
        std::net::SocketAddr,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let tx = tx.clone();
                async move {
                    ws.on_upgrade(move |socket| async move {
                        let mut socket =
                            MaybeSignedWebSocket::new(WebSocketInner::Plain(Box::new(socket)));
                        socket.keepalive = Some(keepalive);
                        while let Ok(Some(msg)) = socket.recv().await {
                            let label = match msg {
                                Message::Text(t) => format!("text:{}", t.as_str()),
                                Message::Pong(_) => "pong".to_string(),
                                _ => "other".to_string(),
                            };
                            let _ = tx.send(label);
                        }
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, rx)
    }

    #[tokio::test]
    async fn keepalive_pong_is_not_surfaced_to_caller() {
        use futures_util::SinkExt as _;
        let (addr, mut rx) = serve_forwarding(Duration::from_millis(100)).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .unwrap();
        // tungstenite queues an automatic Pong while we read the Ping.
        let ping = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(ping, ClientMessage::Ping(_)));
        client.send(ClientMessage::Text("hi".into())).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, "text:hi", "Pong must not reach the handler");
    }

    async fn serve(keepalive: Option<Duration>) -> std::net::SocketAddr {
        async fn handler(
            ws: WebSocketUpgrade,
            axum::extract::State(keepalive): axum::extract::State<Option<Duration>>,
        ) -> Response {
            ws.on_upgrade(move |socket| async move {
                let mut socket = MaybeSignedWebSocket::new(WebSocketInner::Plain(Box::new(socket)));
                socket.keepalive = keepalive;
                while let Ok(Some(msg)) = socket.recv().await {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
                let _ = socket.close().await;
            })
        }
        let app = Router::new().route("/", get(handler)).with_state(keepalive);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    #[tokio::test]
    async fn idle_socket_receives_ping_after_interval() {
        let addr = serve(Some(Duration::from_millis(100))).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .expect("ping within timeout")
            .unwrap()
            .unwrap();
        assert!(matches!(msg, ClientMessage::Ping(_)), "got {msg:?}");
    }

    #[tokio::test]
    async fn keepalive_disabled_sends_no_ping() {
        let addr = serve(None).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .unwrap();
        let res = tokio::time::timeout(Duration::from_millis(400), client.next()).await;
        assert!(res.is_err(), "unexpected frame: {res:?}");
    }

    #[tokio::test]
    async fn still_closes_cleanly_when_client_closes() {
        let addr = serve(Some(Duration::from_millis(100))).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
            .await
            .unwrap();
        client.close(None).await.unwrap();
        let got_close = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.next().await {
                    Some(Ok(ClientMessage::Close(_))) => return true,
                    Some(Ok(_)) => {}
                    Some(Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed)) | None => {
                        return true;
                    }
                    Some(Err(_)) => return false,
                }
            }
        })
        .await
        .expect("close handshake within timeout");
        assert!(got_close, "close handshake must complete, not reset");
    }
}
