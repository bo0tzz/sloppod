//! Streams the runtime asks for (ADR 34): a port on the pod's localhost, or a file in the workspace. Each is opened
//! before the supervisor dials back, so what can't be opened is answered with `StreamFailed` on the link instead.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use futures::{Sink, SinkExt, Stream, StreamExt};
use rustix::fs::{Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use sloppod_contracts::{WORKSPACE, workspace_path};
use sloppod_protocol::link::{
    FileHeader, FileRequest, FileStamp, LISTING_MAX, LOCAL_PROXY, ListedFile, Listing,
    ListingRequest, StreamTarget,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{Bytes, Error as WsError, Message};

/// How long connecting to a port in the pod may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How much is read at once, from a port or a file, for a frame.
const CHUNK: usize = 64 << 10;

/// What a stream was opened to, ready to be carried once the supervisor has dialled back.
pub enum Opened {
    Port(TcpStream),
    File {
        file: std::fs::File,
        header: FileHeader,
    },
    Listing(Listing),
}

/// Opens what the runtime asked for, or says why it can't be.
pub async fn open(workdir: &Path, target: &StreamTarget) -> Result<Opened, String> {
    match target {
        StreamTarget::Port(port) => port_stream(*port).await.map(Opened::Port),
        StreamTarget::File(request) => {
            let (workdir, request) = (workdir.to_owned(), request.clone());
            tokio::task::spawn_blocking(move || open_file(&workdir, &request))
                .await
                .map_err(|e| e.to_string())?
                .map(|(file, header)| Opened::File { file, header })
        }
        StreamTarget::Listing(request) => {
            let (workdir, request) = (workdir.to_owned(), request.clone());
            tokio::task::spawn_blocking(move || list_dir(&workdir, &request))
                .await
                .map_err(|e| e.to_string())?
                .map(Opened::Listing)
        }
    }
}

/// The port the supervisor serves the runtime's endpoints on, with the pod's token attached: never a stream's.
fn local_proxy_port() -> Option<u16> {
    LOCAL_PROXY.rsplit(':').next()?.parse().ok()
}

async fn port_stream(port: u16) -> Result<TcpStream, String> {
    if port == 0 || Some(port) == local_proxy_port() {
        return Err(format!(
            "port {port} is sloppod's own in the session, not one it serves"
        ));
    }
    for host in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        if let Ok(Ok(tcp)) =
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await
        {
            return Ok(tcp);
        }
    }
    Err(format!(
        "nothing is listening on port {port} in the session"
    ))
}

/// Opens a file under `workdir`, the workspace volume, never resolving a path out of it: not by `..`, an absolute
/// symlink or one that climbs out, nor a magic link such as `/proc/self/root`.
fn open_file(workdir: &Path, request: &FileRequest) -> Result<(std::fs::File, FileHeader), String> {
    let path = workspace_path(&request.path, WORKSPACE).map_err(|e| e.to_string())?;
    let shown = &request.path;
    let root = rustix::fs::open(
        workdir,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("opening the workspace: {e}"))?;
    // Non-blocking, so a FIFO isn't waited on before it's refused below.
    let fd = rustix::fs::openat2(
        &root,
        path.as_str(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(|e| match e {
        Errno::NOENT | Errno::NOTDIR => format!("{shown} doesn't exist"),
        Errno::XDEV | Errno::LOOP => format!("{shown} leads outside the workspace"),
        Errno::ACCESS | Errno::PERM => format!("{shown} can't be read"),
        Errno::NOSYS => "the session's pod can't open files safely (no openat2)".to_owned(),
        e => format!("opening {shown}: {e}"),
    })?;
    let file = std::fs::File::from(fd);
    let meta = file
        .metadata()
        .map_err(|e| format!("reading {shown}: {e}"))?;
    if meta.is_dir() {
        return Err(format!("{shown} is a directory"));
    }
    if !meta.is_file() {
        return Err(format!("{shown} isn't a regular file"));
    }
    let stamp = FileStamp {
        size: meta.len(),
        mtime: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
    };
    let header = if request.unless == Some(stamp) {
        FileHeader::Unchanged
    } else {
        FileHeader::Changed(stamp)
    };
    Ok((file, header))
}

/// How deep a listing goes below the directory it lists.
const LISTING_DEPTH: usize = 16;

/// Lists a directory under `workdir`, opened as a file is, then walked without following a symlink: its regular files,
/// recursively, leaving out anything whose name starts with `.`. At most [`LISTING_MAX`] files, sorted by path.
fn list_dir(workdir: &Path, request: &ListingRequest) -> Result<Listing, String> {
    let path = workspace_path(&request.path, WORKSPACE).map_err(|e| e.to_string())?;
    let shown = &request.path;
    let root = rustix::fs::open(
        workdir,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("opening the workspace: {e}"))?;
    // No symlink anywhere on its path, so the directory listed is the one its path names: the runtime's checks of
    // which directories can't be a site's compare that path.
    let dir = rustix::fs::openat2(
        &root,
        path.as_str(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|e| match e {
        Errno::NOENT => format!("{shown} doesn't exist"),
        Errno::NOTDIR => format!("{shown} isn't a directory"),
        Errno::LOOP => {
            format!("{shown} goes through a symlink; name the site's directory by its real path")
        }
        Errno::XDEV => format!("{shown} leads outside the workspace"),
        Errno::ACCESS | Errno::PERM => format!("{shown} can't be read"),
        Errno::NOSYS => "the session's pod can't open files safely (no openat2)".to_owned(),
        e => format!("opening {shown}: {e}"),
    })?;
    let mut listing = Listing {
        files: Vec::new(),
        truncated: false,
    };
    walk(&dir, "", 0, &mut listing).map_err(|e| format!("listing {shown}: {e}"))?;
    listing.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(listing)
}

fn walk(
    dir: &rustix::fd::OwnedFd,
    prefix: &str,
    depth: usize,
    listing: &mut Listing,
) -> rustix::io::Result<()> {
    use rustix::fs::{AtFlags, FileType};
    let entries = rustix::fs::Dir::read_from(dir)?;
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let path = format!("{prefix}{name}");
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => {
                if listing.files.len() >= LISTING_MAX {
                    listing.truncated = true;
                    return Ok(());
                }
                listing.files.push(ListedFile {
                    path,
                    size: stat.st_size as u64,
                });
            }
            FileType::Directory if depth >= LISTING_DEPTH => {
                listing.truncated = true;
                return Ok(());
            }
            FileType::Directory => {
                let sub = rustix::fs::openat(
                    dir,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                walk(&sub, &format!("{path}/"), depth + 1, listing)?;
                if listing.truncated {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Carries an opened stream over the WebSocket the supervisor dialled back, until either end closes.
pub async fn carry<S>(socket: S, opened: Opened) -> anyhow::Result<()>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    match opened {
        Opened::Port(tcp) => carry_port(socket, tcp).await,
        Opened::File { file, header } => carry_file(socket, file, header).await,
        Opened::Listing(listing) => {
            let mut socket = socket;
            socket
                .send(Message::Text(serde_json::to_string(&listing)?.into()))
                .await?;
            socket.send(Message::Close(None)).await?;
            Ok(())
        }
    }
}

async fn carry_port<S>(socket: S, tcp: TcpStream) -> anyhow::Result<()>
where
    S: Stream<Item = Result<Message, WsError>> + Sink<Message, Error = WsError> + Unpin,
{
    let (mut sink, mut frames) = socket.split();
    let (mut reader, mut writer) = tcp.into_split();
    let up = async {
        let mut buf = vec![0; CHUNK];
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
    Ok(())
}

async fn carry_file<S>(mut socket: S, file: std::fs::File, header: FileHeader) -> anyhow::Result<()>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    socket
        .send(Message::Text(serde_json::to_string(&header)?.into()))
        .await?;
    if let FileHeader::Changed(stamp) = header {
        // As much as was there when it was opened, so the bytes match the size the header gave.
        let mut file = tokio::fs::File::from_std(file).take(stamp.size);
        let mut buf = vec![0; CHUNK];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            socket
                .send(Message::Binary(Bytes::copy_from_slice(&buf[..n])))
                .await?;
        }
    }
    socket.send(Message::Close(None)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// A fresh directory of its own for a test, removed when dropped.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("streams-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn workspace() -> Scratch {
        let dir = Scratch::new();
        std::fs::create_dir(dir.path().join("repo")).unwrap();
        std::fs::write(dir.path().join("repo/out.txt"), b"hello").unwrap();
        dir
    }

    fn request(path: &str) -> FileRequest {
        FileRequest {
            path: path.to_owned(),
            unless: None,
        }
    }

    #[test]
    fn a_file_in_the_workspace_opens_with_its_stamp_or_as_unchanged() {
        let dir = workspace();
        let (_, header) = open_file(dir.path(), &request("repo/out.txt")).unwrap();
        let FileHeader::Changed(stamp) = header else {
            panic!("{header:?}");
        };
        assert_eq!(stamp.size, 5);
        let unchanged = FileRequest {
            unless: Some(stamp),
            ..request("repo/out.txt")
        };
        assert_eq!(
            open_file(dir.path(), &unchanged).unwrap().1,
            FileHeader::Unchanged
        );
        let stale = FileRequest {
            unless: Some(FileStamp { size: 4, ..stamp }),
            ..request("repo/out.txt")
        };
        assert_eq!(
            open_file(dir.path(), &stale).unwrap().1,
            FileHeader::Changed(stamp)
        );
        // A symlink that stays in the workspace is followed.
        symlink("out.txt", dir.path().join("repo/link.txt")).unwrap();
        assert!(open_file(dir.path(), &request("repo/link.txt")).is_ok());
    }

    #[test]
    fn a_path_out_of_the_workspace_is_refused() {
        let dir = workspace();
        let outside = Scratch::new();
        std::fs::write(outside.path().join("secret"), b"token").unwrap();
        symlink(
            outside.path().join("secret"),
            dir.path().join("repo/absolute"),
        )
        .unwrap();
        symlink("../../secret", dir.path().join("repo/climbs")).unwrap();
        symlink("/proc/self/root/etc/passwd", dir.path().join("repo/magic")).unwrap();
        symlink(outside.path(), dir.path().join("repo/dir")).unwrap();
        for (path, why) in [
            ("../secret", "dot segment"),
            ("/etc/passwd", "isn't in the workspace"),
            ("repo/absolute", "outside the workspace"),
            ("repo/climbs", "outside the workspace"),
            ("repo/magic", "outside the workspace"),
            ("repo/dir/secret", "outside the workspace"),
        ] {
            let Err(e) = open_file(dir.path(), &request(path)) else {
                panic!("{path} opened");
            };
            assert!(e.contains(why), "{path}: {e}");
        }
    }

    #[test]
    fn a_magic_link_is_refused_even_inside_the_workspace() {
        // `/proc/self/root` reached from the workspace root itself, as if the volume held procfs.
        let Err(e) = open_file(Path::new("/proc/self"), &request("root/etc/passwd")) else {
            panic!("opened through a magic link");
        };
        assert!(e.contains("outside the workspace"), "{e}");
    }

    #[test]
    fn a_missing_file_a_directory_or_a_fifo_is_refused() {
        let dir = workspace();
        let refused = |path| open_file(dir.path(), &request(path)).err().unwrap();
        assert!(refused("repo/gone.txt").contains("doesn't exist"));
        assert!(refused("repo").contains("is a directory"));
        let fifo = dir.path().join("repo/fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(refused("repo/fifo").contains("isn't a regular file"));
    }

    #[tokio::test]
    async fn a_port_with_nothing_listening_or_the_local_proxy_is_refused() {
        // A freed port can be taken by a test running alongside before it's dialled, so a port that
        // answers is passed over for another freed one.
        let mut refused = None;
        for _ in 0..20 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            if let Err(e) = port_stream(port).await {
                refused = Some(e);
                break;
            }
        }
        let e = refused.expect("every freed port was taken");
        assert!(e.contains("nothing is listening"), "{e}");

        let proxy = local_proxy_port().unwrap();
        assert_eq!(proxy, 7811);
        // Refused before connecting, so whether anything listens there doesn't matter.
        let e = port_stream(proxy).await.err().unwrap();
        assert!(e.contains("sloppod's own"), "{e}");
    }

    #[tokio::test]
    async fn a_port_on_ipv6_localhost_is_reached() {
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            return; // no IPv6 here
        };
        let port = listener.local_addr().unwrap().port();
        assert!(port_stream(port).await.is_ok());
    }

    /// A dialled-back stream's frames, as the runtime gets them.
    async fn carried(opened: Opened, send: Vec<Message>) -> Vec<Message> {
        let (runtime, pod) = tokio::io::duplex(1 << 20);
        let pod = tokio_tungstenite::WebSocketStream::from_raw_socket(
            pod,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let mut runtime = tokio_tungstenite::WebSocketStream::from_raw_socket(
            runtime,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let carrying = tokio::spawn(carry(pod, opened));
        for message in send {
            runtime.send(message).await.unwrap();
        }
        let mut got = Vec::new();
        while let Some(Ok(message)) = runtime.next().await {
            let close = matches!(message, Message::Close(_));
            got.push(message);
            if close {
                break;
            }
        }
        drop(runtime);
        let _ = carrying.await;
        got
    }

    #[tokio::test]
    async fn a_file_stream_is_a_header_then_the_bytes() {
        let dir = workspace();
        let Opened::File { file, header } = open(
            dir.path(),
            &StreamTarget::File(request("/workspace/repo/out.txt")),
        )
        .await
        .unwrap() else {
            panic!("not a file");
        };
        let got = carried(Opened::File { file, header }, Vec::new()).await;
        let Message::Text(text) = &got[0] else {
            panic!("{got:?}");
        };
        assert_eq!(serde_json::from_str::<FileHeader>(text).unwrap(), header);
        assert_eq!(got[1], Message::Binary(Bytes::from_static(b"hello")));
        assert!(matches!(got[2], Message::Close(_)));

        let (file, _) = open_file(dir.path(), &request("repo/out.txt")).unwrap();
        let got = carried(
            Opened::File {
                file,
                header: FileHeader::Unchanged,
            },
            Vec::new(),
        )
        .await;
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(matches!(got[1], Message::Close(_)));
    }

    #[tokio::test]
    async fn a_port_stream_carries_bytes_both_ways() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4];
            tcp.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            tcp.write_all(b"pong").await.unwrap();
        });
        let opened = open(Path::new("/"), &StreamTarget::Port(port))
            .await
            .unwrap();
        let got = carried(opened, vec![Message::Binary(Bytes::from_static(b"ping"))]).await;
        server.await.unwrap();
        assert_eq!(got[0], Message::Binary(Bytes::from_static(b"pong")));
        assert!(matches!(got.last(), Some(Message::Close(_))));
    }

    #[test]
    fn a_listing_names_regular_files_and_follows_no_symlink() {
        let dir = workspace();
        let site = dir.path().join("repo/site");
        std::fs::create_dir_all(site.join("img/deep")).unwrap();
        std::fs::create_dir_all(site.join(".git")).unwrap();
        std::fs::write(site.join("index.html"), b"<p>").unwrap();
        std::fs::write(site.join("img/a.png"), b"png").unwrap();
        std::fs::write(site.join("img/deep/b.css"), b"p{}").unwrap();
        std::fs::write(site.join(".env"), b"SECRET").unwrap();
        std::fs::write(site.join(".git/config"), b"[core]").unwrap();
        let outside = Scratch::new();
        std::fs::write(outside.path().join("secret"), b"token").unwrap();
        symlink(outside.path().join("secret"), site.join("leak")).unwrap();
        symlink(outside.path(), site.join("elsewhere")).unwrap();
        symlink("index.html", site.join("again.html")).unwrap();
        let request = |path: &str| ListingRequest {
            path: path.to_owned(),
        };

        let listing = list_dir(dir.path(), &request("repo/site")).unwrap();
        let paths: Vec<(&str, u64)> = listing
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.size))
            .collect();
        assert_eq!(
            paths,
            [("img/a.png", 3), ("img/deep/b.css", 3), ("index.html", 3)]
        );
        assert!(!listing.truncated);

        symlink(outside.path(), dir.path().join("repo/out")).unwrap();
        symlink("site", dir.path().join("repo/alias")).unwrap();
        for (path, why) in [
            ("../x", "dot segment"),
            ("repo/out", "goes through a symlink"),
            ("repo/alias", "goes through a symlink"),
            ("repo/alias/img", "goes through a symlink"),
            ("repo/site/index.html", "isn't a directory"),
            ("repo/gone", "doesn't exist"),
        ] {
            let e = list_dir(dir.path(), &request(path)).unwrap_err();
            assert!(e.contains(why), "{path}: {e}");
        }

        // A tree deeper than a listing goes is incomplete, not listed short.
        let deep = (0..=LISTING_DEPTH).fold(site.clone(), |dir, n| dir.join(format!("d{n}")));
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("far.txt"), b"far").unwrap();
        assert!(
            list_dir(dir.path(), &request("repo/site"))
                .unwrap()
                .truncated
        );
    }
}
