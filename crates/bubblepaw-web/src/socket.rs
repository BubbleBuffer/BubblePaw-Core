//! The browser's WebSocket as a stream and sink of tungstenite messages.
//!
//! The browser does TLS, the upgrade, masking and pongs. Three things differ
//! from a native socket: a page cannot send pings (they are dropped here; the
//! tunnel's own keepalives keep a session alive), it does not see the peer's
//! pings, and the browser buffers without limit in both directions.
//! A `web_sys::WebSocket` stays on its thread, so one local task owns it and
//! the stream talks to that task through channels.
use futures_util::{Sink, Stream};
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::{mpsc, oneshot};
use tungstenite::error::CapacityError;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Error, Message};
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{BinaryType, CloseEvent, Event, MessageEvent, WebSocket};

/// The byte stream under a native socket. A page has none; this only fills
/// the type parameter.
pub type DialStream = tokio::io::DuplexStream;

type Received = Result<Message, Error>;

/// Named like tokio-tungstenite's, with the calls the client makes on it.
pub struct WebSocketStream<T> {
    config: WebSocketConfig,
    outgoing: mpsc::UnboundedSender<Vec<u8>>,
    incoming: mpsc::UnboundedReceiver<Received>,
    io: PhantomData<fn() -> T>,
}

impl<T> WebSocketStream<T> {
    pub fn get_config(&self) -> &WebSocketConfig {
        &self.config
    }
}

impl<T> Stream for WebSocketStream<T> {
    type Item = Received;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Received>> {
        self.incoming.poll_recv(cx)
    }
}

impl<T> Sink<Message> for WebSocketStream<T> {
    type Error = Error;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, message: Message) -> Result<(), Error> {
        match message {
            Message::Binary(bytes) => self
                .outgoing
                .send(bytes.to_vec())
                .map_err(|_| Error::AlreadyClosed),
            // The page can neither send a ping nor needs to answer one.
            Message::Ping(_) | Message::Pong(_) => Ok(()),
            _ => Err(failed("only binary messages are sent")),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }
}

fn failed(message: impl Into<String>) -> Error {
    Error::Io(std::io::Error::other(message.into()))
}

/// Open a socket. The browser gives no reason when it cannot connect.
pub async fn dial(
    url: &str,
    config: WebSocketConfig,
) -> Result<WebSocketStream<DialStream>, Error> {
    let (opened, wait) = oneshot::channel();
    let (outgoing, requests) = mpsc::unbounded_channel();
    let (deliver, incoming) = mpsc::unbounded_channel();
    let limit = config.max_message_size.unwrap_or(usize::MAX);
    wasm_bindgen_futures::spawn_local(own(url.to_owned(), limit, opened, requests, deliver));
    wait.await.map_err(|_| Error::ConnectionClosed)??;
    Ok(WebSocketStream {
        config,
        outgoing,
        incoming,
        io: PhantomData,
    })
}

enum Happened {
    Open,
    Message(Received),
    Closed(u16),
}

fn received(event: &MessageEvent, limit: usize) -> Received {
    let Ok(buffer) = event.data().dyn_into::<js_sys::ArrayBuffer>() else {
        return Ok(Message::Text(String::new().into()));
    };
    let size = buffer.byte_length() as usize;
    if size > limit {
        return Err(Error::Capacity(CapacityError::MessageTooLong {
            size,
            max_size: limit,
        }));
    }
    Ok(Message::Binary(
        js_sys::Uint8Array::new(&buffer).to_vec().into(),
    ))
}

/// Own the socket until the peer closes it, the stream is dropped, or the
/// dial is given up (`opened` dropped).
async fn own(
    url: String,
    limit: usize,
    opened: oneshot::Sender<Result<(), Error>>,
    mut requests: mpsc::UnboundedReceiver<Vec<u8>>,
    deliver: mpsc::UnboundedSender<Received>,
) {
    let socket = match WebSocket::new(&url) {
        Ok(socket) => socket,
        Err(_) => {
            let _ = opened.send(Err(failed("the browser refused this WebSocket address")));
            return;
        }
    };
    socket.set_binary_type(BinaryType::Arraybuffer);
    let (happened, mut events) = mpsc::unbounded_channel();
    let sender = happened.clone();
    let on_open = Closure::<dyn FnMut(Event)>::new(move |_| {
        let _ = sender.send(Happened::Open);
    });
    let sender = happened.clone();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        let _ = sender.send(Happened::Message(received(&event, limit)));
    });
    let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |event: CloseEvent| {
        let _ = happened.send(Happened::Closed(event.code()));
    });
    socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

    let mut opened = Some(opened);
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(Happened::Open) => {
                    if opened.take().is_none_or(|opened| opened.send(Ok(())).is_err()) {
                        break;
                    }
                }
                Some(Happened::Message(message)) => {
                    let broken = message.is_err();
                    if deliver.send(message).is_err() || broken {
                        break;
                    }
                }
                Some(Happened::Closed(code)) => {
                    if let Some(opened) = opened.take() {
                        let _ = opened.send(Err(failed(format!(
                            "the browser could not open the WebSocket (code {code})"
                        ))));
                    }
                    break;
                }
                None => break,
            },
            request = requests.recv() => match request {
                Some(bytes) => if socket.send_with_u8_array(&bytes).is_err() { break },
                None => break,
            },
        }
    }
    socket.set_onopen(None);
    socket.set_onmessage(None);
    socket.set_onclose(None);
    let _ = socket.close();
}
