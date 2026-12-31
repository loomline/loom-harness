use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use loom_core::CancellationToken;
use loom_protocol::jsonrpc::{Incoming, RequestId, RpcError};
use loom_protocol::methods;
use loom_protocol::{FrameError, parse_frame_bytes, parse_incoming, read_frame, write_frame};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;

use crate::error::ClientError;
use crate::events::{ClientEvent, EventStream};

use super::{AppClient, ClientConfig, Inner, State};

/// Connects a client to a server over separate read and write halves.
///
/// The handshake is not sent automatically; call [`AppClient::initialize`]
/// after connecting.
pub async fn connect<R, W>(
    reader: R,
    writer: W,
    config: ClientConfig,
) -> Result<(AppClient, EventStream), ClientError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (writer_tx, writer_rx) = mpsc::unbounded_channel::<String>();
    let (events_tx, events_rx) = mpsc::unbounded_channel::<ClientEvent>();
    let max_frame_bytes = config.max_frame_bytes;
    let inner = Arc::new(Inner {
        config,
        state: Mutex::new(State {
            next_id: 1,
            pending: HashMap::new(),
            writer_tx: Some(writer_tx),
            disconnected: false,
            server_capabilities: None,
        }),
        shutdown: CancellationToken::new(),
        tasks: Mutex::new(Vec::new()),
    });
    let reader_handle = tokio::spawn(reader_task(
        reader,
        Arc::downgrade(&inner),
        max_frame_bytes,
        events_tx.clone(),
        inner.shutdown.clone(),
    ));
    let writer_handle = tokio::spawn(writer_task(
        writer,
        writer_rx,
        Arc::downgrade(&inner),
        events_tx.clone(),
        inner.shutdown.clone(),
    ));
    drop(events_tx);
    {
        let mut tasks = inner
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.push(reader_handle);
        tasks.push(writer_handle);
    }
    let client = AppClient {
        inner: inner.clone(),
    };
    let stream = EventStream::new(events_rx, inner);
    Ok((client, stream))
}

/// Connects a client over a single bidirectional stream.
pub async fn connect_stream<S>(
    stream: S,
    config: ClientConfig,
) -> Result<(AppClient, EventStream), ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    connect(reader, writer, config).await
}

async fn reader_task<R>(
    reader: R,
    inner: Weak<Inner>,
    max_frame_bytes: usize,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    shutdown: CancellationToken,
) where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    loop {
        let frame = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            frame = read_frame(&mut reader, max_frame_bytes) => frame,
        };
        match frame {
            Ok(None) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(&events_tx, None);
                }
                break;
            }
            Ok(Some(bytes)) => {
                let line = match parse_frame_bytes(&bytes) {
                    Ok(line) => line,
                    Err(error) => {
                        if let Some(inner) = inner.upgrade() {
                            inner.shutdown(&events_tx, Some(format!("invalid frame: {error}")));
                        }
                        break;
                    }
                };
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                match parse_incoming(line) {
                    Incoming::Response(response) => inner.resolve_response(response),
                    Incoming::Notification(notification) => {
                        let method = notification.method;
                        let params = notification.params;
                        let event = match method.as_str() {
                            methods::SESSION_EVENT => parse_notification(
                                methods::SESSION_EVENT,
                                params,
                                ClientEvent::Session,
                            ),
                            methods::EXTENSION_UI_SHOW => parse_notification(
                                methods::EXTENSION_UI_SHOW,
                                params,
                                ClientEvent::ExtensionUiShow,
                            ),
                            methods::EXTENSION_UI_UPDATE => parse_notification(
                                methods::EXTENSION_UI_UPDATE,
                                params,
                                ClientEvent::ExtensionUiUpdate,
                            ),
                            methods::EXTENSION_UI_CLOSE => parse_notification(
                                methods::EXTENSION_UI_CLOSE,
                                params,
                                ClientEvent::ExtensionUiClose,
                            ),
                            methods::EXTENSION_UI_RESOURCE_MESSAGE => parse_notification(
                                methods::EXTENSION_UI_RESOURCE_MESSAGE,
                                params,
                                ClientEvent::ExtensionUiResourceMessage,
                            ),
                            _ => ClientEvent::Notification { method, params },
                        };
                        let _ = events_tx.send(event);
                    }
                    Incoming::Invalid { id, error } => {
                        if let Some(RequestId::Number(id)) = id {
                            inner.finish_request(
                                id,
                                Err(ClientError::Protocol(format!(
                                    "malformed response for request {id}: {}",
                                    error.message
                                ))),
                            );
                        }
                        let _ = events_tx.send(ClientEvent::ProtocolError(error));
                    }
                    Incoming::Request(request) => {
                        let _ =
                            events_tx.send(ClientEvent::ProtocolError(RpcError::invalid_request(
                                format!("server sent unsupported request: {}", request.method),
                            )));
                    }
                }
            }
            Err(FrameError::Io(error)) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(&events_tx, Some(format!("transport read error: {error}")));
                }
                break;
            }
            Err(FrameError::TooLarge { limit }) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(
                        &events_tx,
                        Some(format!("frame exceeds maximum size of {limit} bytes")),
                    );
                }
                break;
            }
            Err(FrameError::InvalidUtf8) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(&events_tx, Some("frame is not valid UTF-8".to_string()));
                }
                break;
            }
        }
    }
}

fn parse_notification<T: DeserializeOwned>(
    method: &str,
    params: Option<Value>,
    wrap: impl FnOnce(T) -> ClientEvent,
) -> ClientEvent {
    match params {
        Some(params) => match serde_json::from_value::<T>(params) {
            Ok(parsed) => wrap(parsed),
            Err(error) => ClientEvent::ProtocolError(RpcError::invalid_params(format!(
                "invalid {method} params: {error}"
            ))),
        },
        None => ClientEvent::ProtocolError(RpcError::invalid_params(format!(
            "{method} notification is missing params"
        ))),
    }
}

async fn writer_task<W>(
    mut writer: W,
    mut rx: mpsc::UnboundedReceiver<String>,
    inner: Weak<Inner>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    shutdown: CancellationToken,
) where
    W: AsyncWrite + Unpin,
{
    loop {
        let line = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            line = rx.recv() => match line {
                Some(line) => line,
                None => break,
            },
        };
        if let Err(error) = write_frame(&mut writer, &line).await {
            if let Some(inner) = inner.upgrade() {
                inner.shutdown(&events_tx, Some(format!("transport write error: {error}")));
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
    use tokio::io::BufReader;
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn malformed_response_with_matching_id_fails_pending_request() {
        let cases = [
            // Both result and error present.
            r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true},"error":{"code":-32603,"message":"boom"}}"#,
            // Null error field.
            r#"{"jsonrpc":"2.0","id":1,"error":null}"#,
        ];

        for bad_line in cases {
            let (client_io, peer_io) = tokio::io::duplex(64 * 1024);
            let (client, mut events) =
                connect_stream(client_io, ClientConfig::new("test-client", "0.1.0"))
                    .await
                    .expect("connect");
            let (peer_reader, mut peer_writer) = tokio::io::split(peer_io);
            let mut peer_reader = BufReader::new(peer_reader);

            let request_task = tokio::spawn({
                let client = client.clone();
                async move { client.request_raw("ping", None).await }
            });

            let frame = timeout(
                Duration::from_secs(2),
                read_frame(&mut peer_reader, 1024 * 1024),
            )
            .await
            .expect("read request timeout")
            .expect("read request ok")
            .expect("request frame");
            let request: Value =
                serde_json::from_str(parse_frame_bytes(&frame).expect("utf8")).expect("json");
            assert_eq!(request["id"], 1);

            write_frame(&mut peer_writer, bad_line)
                .await
                .expect("write malformed response");

            let result = timeout(Duration::from_secs(2), request_task)
                .await
                .expect("request_raw must not hang on malformed response")
                .expect("join");
            assert!(
                matches!(result, Err(ClientError::Protocol(_))),
                "expected Protocol error for {bad_line}, got {result:?}"
            );

            let event = timeout(Duration::from_secs(2), events.recv())
                .await
                .expect("protocol error event timeout")
                .expect("event stream open");
            assert!(
                matches!(event, ClientEvent::ProtocolError(_)),
                "expected ProtocolError event for {bad_line}, got {event:?}"
            );
        }
    }
}
