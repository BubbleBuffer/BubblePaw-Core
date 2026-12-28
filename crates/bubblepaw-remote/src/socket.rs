//! The WebSocket a device dials: tokio-tungstenite's, or the browser's own.
#[cfg(target_arch = "wasm32")]
pub(crate) use bubblepaw_web::socket::{DialStream, WebSocketStream, dial};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::*;

#[cfg(not(target_arch = "wasm32"))]
mod native {
    pub(crate) use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::{Error, protocol::WebSocketConfig};

    pub(crate) type DialStream = tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>;

    pub(crate) async fn dial(
        url: &str,
        config: WebSocketConfig,
    ) -> Result<WebSocketStream<DialStream>, Error> {
        tokio_tungstenite::connect_async_with_config(url, Some(config), false)
            .await
            .map(|(socket, _)| socket)
    }
}
