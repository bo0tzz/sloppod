//! Streams to what a session's pod serves (ADR 34): a port on its localhost, or a file in its workspace. The runtime
//! asks over the link (`OpenStream`); the supervisor opens the port or file, then dials a WebSocket back here, one per
//! stream, which is handed to the request awaiting it.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{Sink, SinkExt, Stream, StreamExt};
use serde_json::Value;
use sloppod_contracts::{BadPath, WORKSPACE, workspace_path};
use sloppod_protocol::link::{
    FileHeader, FileRequest, FileStamp, Listing, ListingRequest, StreamTarget,
};
use sloppod_session::agent::StreamRefused;
use sloppod_session::handle::{Call, SessionHandle};
use sloppod_state::streams::DialbackError;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use uuid::Uuid;

use crate::{AppState, db};

/// How much a port stream buffers each way.
const BUFFER: usize = 64 << 10;

/// Why a stream couldn't be had.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StreamError {
    #[error(transparent)]
    Refused(#[from] StreamRefused),
    #[error(transparent)]
    Dialback(#[from] DialbackError),
    #[error(transparent)]
    Path(#[from] BadPath),
    /// A file stream that didn't follow its protocol, or ended before it closed.
    #[error("the file's stream broke off: {0}")]
    Broken(String),
}

/// A file the agent names, as a path relative to the workspace root: absolute under it, or relative to the session's
/// working directory.
pub fn named_file(session: &db::SessionRow, path: &str) -> Result<String, BadPath> {
    workspace_path(path, crate::link::work_dir(session))
}

/// A file as read from the pod.
pub enum FileRead {
    /// It matches the copy the runtime has.
    Unchanged,
    /// Its size and mtime, then its bytes.
    Changed {
        stamp: FileStamp,
        bytes: BoxStream<'static, Result<Bytes, StreamError>>,
    },
}

/// A stream to `port` on the session's pod's localhost, carrying bytes both ways until either end closes. Shutting
/// down its write half ends the stream.
pub async fn open_port(
    state: &AppState,
    session: Uuid,
    port: u16,
) -> Result<DuplexStream, StreamError> {
    let socket = open(state, session, StreamTarget::Port(port)).await?;
    Ok(bridge(socket, state.connections.pod_streams.open()))
}

/// Reads `path` (relative to the workspace root) from the session's pod, or only hears it's unchanged when it still
/// matches `unless`.
pub async fn read_file(
    state: &AppState,
    session: Uuid,
    path: &str,
    unless: Option<FileStamp>,
) -> Result<FileRead, StreamError> {
    let path = workspace_path(path, WORKSPACE)?;
    let socket = open(
        state,
        session,
        StreamTarget::File(FileRequest { path, unless }),
    )
    .await?;
    file(socket, state.connections.pod_streams.open()).await
}

/// Lists `path` (relative to the workspace root), a directory, from the session's pod (ADR 34, 2026-12-22).
pub async fn list_dir(state: &AppState, session: Uuid, path: &str) -> Result<Listing, StreamError> {
    let path = workspace_path(path, WORKSPACE)?;
    let mut socket = open(
        state,
        session,
        StreamTarget::Listing(ListingRequest { path }),
    )
    .await?;
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(&text)
                    .map_err(|e| StreamError::Broken(format!("its listing: {e}")));
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(_)) | None => return Err(StreamError::Broken("no listing".into())),
            Some(Err(e)) => return Err(StreamError::Broken(e.to_string())),
        }
    }
}

/// Asks session `session`'s pod for a stream, and awaits it here, where its request is. When another replica owns the
/// session (ADR 38), that one asks the pod over its link, naming this replica to dial back to, so the stream's bytes
/// come straight here and the owner only passes the ask on.
async fn open(
    state: &AppState,
    session: Uuid,
    target: StreamTarget,
) -> Result<WebSocket, StreamError> {
    let expected = state.dialbacks.expect(session);
    let handle = state
        .hub
        .handle(session)
        .await
        .map_err(|e| DialbackError::Failed(e.message))?;
    let SessionHandle::Remote(owner) = handle else {
        let agent = state
            .hub
            .agent(session)
            .await
            .ok_or(StreamRefused::Unlinked)?;
        agent.open_stream(expected.id, target, None)?;
        return Ok(expected.arrive().await?);
    };
    let to = state.config.own_url().ok_or_else(|| {
        DialbackError::Failed(
            "this runtime replica doesn't know its pod's address, which the session's pod would dial back to".into(),
        )
    })?;
    let asked = owner.call(Call::OpenStream {
        stream: expected.id,
        target,
        to,
    });
    let arrived = expected.arrive();
    tokio::pin!(asked, arrived);
    tokio::select! {
        socket = &mut arrived => Ok(socket?),
        answer = &mut asked => {
            let answer = answer.map_err(|e| DialbackError::Failed(e.message))?;
            match serde_json::from_value(answer) {
                Ok(Asked::Opening) => Ok(arrived.await?),
                Ok(Asked::Refused(refused)) => Err(StreamRefused::from(refused).into()),
                Ok(Asked::Failed(reason)) => Err(DialbackError::Failed(reason).into()),
                Err(e) => Err(DialbackError::Failed(format!("the session's owner answered something else: {e}")).into()),
            }
        }
    }
}

/// What the replica that owns a session answers another that asked it for a stream ([`open_for`]).
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Asked {
    /// The pod was asked, and didn't say it couldn't open the stream in the time the asker waits for it.
    Opening,
    Refused(Refusal),
    /// The pod said why it couldn't open the stream.
    Failed(String),
}

/// A [`StreamRefused`] as it crosses the peer link.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    TooOld,
    Starting,
    Unlinked,
}

impl From<StreamRefused> for Refusal {
    fn from(refused: StreamRefused) -> Self {
        match refused {
            StreamRefused::TooOld => Refusal::TooOld,
            StreamRefused::Starting => Refusal::Starting,
            StreamRefused::Unlinked => Refusal::Unlinked,
        }
    }
}

impl From<Refusal> for StreamRefused {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::TooOld => StreamRefused::TooOld,
            Refusal::Starting => StreamRefused::Starting,
            Refusal::Unlinked => StreamRefused::Unlinked,
        }
    }
}

/// Asks session `session`'s pod, linked here, for stream `stream` on behalf of the replica at `to`, which awaits it
/// (`Call::OpenStream`, ADR 38): the pod dials it back there. Answers once the pod says it couldn't open it, or once
/// that would have come.
pub async fn open_for(
    state: &AppState,
    session: Uuid,
    stream: Uuid,
    target: StreamTarget,
    to: String,
) -> Value {
    let asked = match state.hub.agent(session).await {
        None => Asked::Refused(Refusal::Unlinked),
        Some(agent) => {
            let relayed = state.dialbacks.relay(session, stream);
            match agent.open_stream(stream, target, Some(to)) {
                Err(refused) => Asked::Refused(refused.into()),
                Ok(()) => match relayed.failure().await {
                    Some(reason) => Asked::Failed(reason),
                    None => Asked::Opening,
                },
            }
        }
    };
    serde_json::to_value(asked).unwrap_or(Value::Null)
}

/// Where a pod dials back a stream it was asked for, authenticated with its token as the link is.
pub async fn dialback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    ws: WebSocketUpgrade,
) -> Response {
    let session = match crate::link::calling_session(&state, &headers).await {
        Ok(session) => session,
        Err(refused) => return refused.into_response(),
    };
    if !state.dialbacks.awaited(id, session) {
        return (StatusCode::NOT_FOUND, "no such stream is awaited").into_response();
    }
    ws.on_upgrade(move |socket| async move {
        if state.dialbacks.claim(id, session, socket).is_err() {
            tracing::info!(%session, %id, "a stream came back after its request gave up");
        }
    })
}

/// The frames a stream's WebSocket carries, whatever carries them.
trait Frames:
    Stream<Item = Result<Message, axum::Error>> + Sink<Message, Error = axum::Error> + Send + Unpin
{
}

impl<T> Frames for T where
    T: Stream<Item = Result<Message, axum::Error>>
        + Sink<Message, Error = axum::Error>
        + Send
        + Unpin
{
}

/// Copies a port stream's binary frames to and from a duplex pipe, until either end closes.
fn bridge(socket: impl Frames + 'static, open: impl Send + 'static) -> DuplexStream {
    let (ours, theirs) = tokio::io::duplex(BUFFER);
    tokio::spawn(async move {
        let _open = open;
        let (mut sink, mut frames) = socket.split();
        let (mut reader, mut writer) = tokio::io::split(ours);
        let up = async {
            let mut buf = vec![0; BUFFER];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let frame = Message::Binary(Bytes::copy_from_slice(&buf[..n]));
                        if sink.send(frame).await.is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = sink.send(Message::Close(None)).await;
        };
        let down = async {
            while let Some(Ok(frame)) = frames.next().await {
                match frame {
                    Message::Binary(bytes) => {
                        if writer.write_all(&bytes).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            let _ = writer.shutdown().await;
        };
        tokio::select! {
            () = up => {}
            () = down => {}
        }
    });
    theirs
}

/// Reads a file stream: its header, then its bytes until it closes.
/// `open` is held while the bytes are read.
async fn file(
    mut socket: impl Frames + 'static,
    open: impl Send + 'static,
) -> Result<FileRead, StreamError> {
    let header = loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                break serde_json::from_str::<FileHeader>(&text)
                    .map_err(|e| StreamError::Broken(format!("its header: {e}")))?;
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(_)) | None => return Err(StreamError::Broken("no header".into())),
            Some(Err(e)) => return Err(StreamError::Broken(e.to_string())),
        }
    };
    let stamp = match header {
        FileHeader::Unchanged => return Ok(FileRead::Unchanged),
        FileHeader::Changed(stamp) => stamp,
    };
    // Bytes left of the size the header gave: a stream that closes short of it, or goes past it, is broken, not a
    // file of another size.
    let bytes = futures::stream::unfold(Some((socket, open, stamp.size)), |held| async move {
        let (mut socket, open, left) = held?;
        let broken = |why: String| Some((Err(StreamError::Broken(why)), None));
        loop {
            return match socket.next().await {
                Some(Ok(Message::Binary(bytes))) => match left.checked_sub(bytes.len() as u64) {
                    Some(left) => Some((Ok(bytes), Some((socket, open, left)))),
                    None => broken("more bytes than its size".into()),
                },
                Some(Ok(Message::Close(_))) if left == 0 => None,
                Some(Ok(Message::Close(_))) => broken(format!("it closed {left} bytes short")),
                Some(Ok(_)) => continue,
                Some(Err(e)) => broken(e.to_string()),
                None => broken("it ended unclosed".into()),
            };
        }
    })
    .boxed();
    Ok(FileRead::Changed { stamp, bytes })
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures::channel::mpsc;

    use super::*;

    /// One end of a WebSocket, as channels of frames.
    struct End {
        rx: mpsc::UnboundedReceiver<Message>,
        tx: mpsc::UnboundedSender<Message>,
    }

    fn pair() -> (End, End) {
        let (a_tx, a_rx) = mpsc::unbounded();
        let (b_tx, b_rx) = mpsc::unbounded();
        (End { rx: a_rx, tx: b_tx }, End { rx: b_rx, tx: a_tx })
    }

    impl Stream for End {
        type Item = Result<Message, axum::Error>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.rx.poll_next_unpin(cx).map(|m| m.map(Ok))
        }
    }

    impl Sink<Message> for End {
        type Error = axum::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.tx.unbounded_send(item).map_err(axum::Error::new)
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.tx.close_channel();
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_port_stream_carries_bytes_both_ways_until_the_pod_closes_it() {
        let (runtime, mut pod) = pair();
        let mut stream = bridge(runtime, ());
        stream.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let Some(Message::Binary(sent)) = pod.next().await.map(Result::unwrap) else {
            panic!("no frame");
        };
        assert_eq!(&sent[..], b"GET / HTTP/1.1\r\n\r\n");
        pod.send(Message::Binary(Bytes::from_static(b"HTTP/1.1 200 OK\r\n")))
            .await
            .unwrap();
        pod.send(Message::Close(None)).await.unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await.unwrap();
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\n");
    }

    #[tokio::test]
    async fn dropping_a_port_stream_closes_it() {
        let (runtime, mut pod) = pair();
        drop(bridge(runtime, ()));
        assert!(matches!(
            pod.next().await.map(Result::unwrap),
            Some(Message::Close(_))
        ));
    }

    async fn header(pod: &mut End, header: FileHeader) {
        let text = serde_json::to_string(&header).unwrap();
        pod.send(Message::Text(text.into())).await.unwrap();
    }

    #[tokio::test]
    async fn a_file_stream_says_unchanged_or_gives_the_stamp_and_bytes() {
        let (runtime, mut pod) = pair();
        header(&mut pod, FileHeader::Unchanged).await;
        assert!(matches!(file(runtime, ()).await, Ok(FileRead::Unchanged)));

        let (runtime, mut pod) = pair();
        let stamp = FileStamp { size: 6, mtime: 42 };
        header(&mut pod, FileHeader::Changed(stamp)).await;
        for piece in ["abc", "def"] {
            pod.send(Message::Binary(Bytes::from_static(piece.as_bytes())))
                .await
                .unwrap();
        }
        pod.send(Message::Close(None)).await.unwrap();
        let Ok(FileRead::Changed { stamp: got, bytes }) = file(runtime, ()).await else {
            panic!("no file");
        };
        assert_eq!(got, stamp);
        let bytes: Vec<_> = bytes.map(Result::unwrap).collect().await;
        assert_eq!(bytes.concat(), b"abcdef");
    }

    #[tokio::test]
    async fn a_file_stream_cut_off_is_an_error_not_a_short_file() {
        let (runtime, mut pod) = pair();
        header(
            &mut pod,
            FileHeader::Changed(FileStamp { size: 6, mtime: 1 }),
        )
        .await;
        pod.send(Message::Binary(Bytes::from_static(b"abc")))
            .await
            .unwrap();
        drop(pod);
        let Ok(FileRead::Changed { bytes, .. }) = file(runtime, ()).await else {
            panic!("no file");
        };
        let read: Vec<_> = bytes.collect().await;
        assert!(matches!(read.last(), Some(Err(StreamError::Broken(_)))));
    }

    /// What a file stream of `size` yields when the pod sends `sent` and then closes normally.
    async fn read_closed(size: u64, sent: &'static [u8]) -> Vec<Result<Bytes, StreamError>> {
        let (runtime, mut pod) = pair();
        header(&mut pod, FileHeader::Changed(FileStamp { size, mtime: 1 })).await;
        pod.send(Message::Binary(Bytes::from_static(sent)))
            .await
            .unwrap();
        pod.send(Message::Close(None)).await.unwrap();
        let Ok(FileRead::Changed { bytes, .. }) = file(runtime, ()).await else {
            panic!("no file");
        };
        bytes.collect().await
    }

    #[tokio::test]
    async fn a_file_stream_closed_short_of_its_size_or_past_it_is_an_error() {
        // Truncated after the pod read its size: a normal close, but fewer bytes than the header said.
        let read = read_closed(6, b"abc").await;
        assert!(
            matches!(read.last(), Some(Err(StreamError::Broken(m))) if m.contains("3 bytes short")),
            "{read:?}"
        );
        let read = read_closed(2, b"abc").await;
        assert!(
            matches!(read.last(), Some(Err(StreamError::Broken(_)))),
            "{read:?}"
        );
        let read = read_closed(3, b"abc").await;
        assert!(read.iter().all(Result::is_ok), "{read:?}");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_named_file_is_read_from_the_session_s_working_directory(pool: sqlx::PgPool) {
        let id = sloppod_db::test_util::session(&pool, "dev").await;
        let mut session = db::get_session(&pool, id).await.unwrap().unwrap();
        assert_eq!(named_file(&session, "out.png").unwrap(), "work/out.png");
        assert_eq!(
            named_file(&session, "/workspace/repo/out.png").unwrap(),
            "repo/out.png"
        );
        session.repo = Some("o/r".into());
        assert_eq!(named_file(&session, "out.png").unwrap(), "repo/out.png");
        assert!(named_file(&session, "../work/x").is_err());
    }
}
