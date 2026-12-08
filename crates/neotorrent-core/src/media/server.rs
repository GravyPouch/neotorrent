//! HTTP server the player and network devices fetch media from.
//!
//! Unlike librqbit's own API it listens on every interface: an AirPlay or
//! DLNA device downloads the stream itself, straight from this Mac.
//! Everything is read-only. A playback lives under an unguessable token;
//! the shared library, while it's switched on, is open to the local network
//! the way every DLNA server is.

use std::collections::HashMap;
use std::io::SeekFrom;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HOST, RANGE,
};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, MethodRouter};
use axum::Router;
use bytes::Bytes;
use librqbit::api::{Api, TorrentIdOrHash};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf};
use tokio::process::{Child, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio_util::io::ReaderStream;

use super::hls::{HlsError, HlsSession};
use super::plan::{self, HlsPlan};
use super::probe::{self, Tools};
use super::renderer::Renderer;
use super::{dms, ssdp, upnp};

/// Where a file served as is comes from.
#[derive(Clone)]
pub enum FileSource {
    /// Fully downloaded: read it from disk, whatever state the torrent is in.
    Disk(PathBuf),
    /// Still downloading: librqbit fetches the pieces being read first.
    Torrent {
        api: Api,
        torrent: usize,
        file: usize,
    },
}

impl FileSource {
    /// Open for reading from `start(len)`, given the file's total length.
    /// Returns the reader and the length.
    pub async fn open(
        &self,
        start: impl FnOnce(u64) -> Option<u64>,
    ) -> std::io::Result<Option<(Pin<Box<dyn AsyncRead + Send>>, u64)>> {
        match self {
            Self::Disk(path) => {
                let mut file = tokio::fs::File::open(path).await?;
                let len = file.metadata().await?.len();
                let Some(offset) = start(len) else {
                    return Ok(None);
                };
                file.seek(SeekFrom::Start(offset)).await?;
                Ok(Some((Box::pin(file), len)))
            }
            Self::Torrent { api, torrent, file } => {
                let mut stream = api
                    .api_stream(TorrentIdOrHash::Id(*torrent), *file)
                    .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
                let len = stream.len();
                let Some(offset) = start(len) else {
                    return Ok(None);
                };
                stream.seek(SeekFrom::Start(offset)).await?;
                Ok(Some((Box::pin(stream), len)))
            }
        }
    }
}

/// A stream converted on the fly to an MPEG transport stream, for DLNA.
#[derive(Clone)]
pub struct Transcode {
    pub ffmpeg: PathBuf,
    pub plan: HlsPlan,
    /// Path or URL ffmpeg reads.
    pub input: String,
    pub duration: Option<f64>,
}

#[derive(Clone)]
pub enum Stream {
    File {
        source: FileSource,
        mime: &'static str,
    },
    Hls(Arc<HlsSession>),
    Ts(Transcode),
}

/// A file offered to the local network through the shared library.
pub struct LibraryItem {
    /// Stable for as long as the torrent is in the session.
    pub id: String,
    pub title: String,
    /// Lowercase, without the dot.
    pub extension: String,
    pub size: u64,
    pub audio: bool,
    pub source: FileSource,
    /// Path or URL ffmpeg can read the file from.
    pub input: String,
}

pub type LibraryItems = Arc<dyn Fn() -> Vec<LibraryItem> + Send + Sync>;

struct Library {
    uuid: String,
    name: String,
    items: LibraryItems,
    tools: Option<Tools>,
    announcer: JoinHandle<()>,
}

struct Shared {
    port: u16,
    streams: Mutex<HashMap<String, Stream>>,
    library: Mutex<Option<Arc<Library>>>,
}

impl Shared {
    fn stream(&self, token: &str) -> Option<Stream> {
        lock(&self.streams).get(token).cloned()
    }

    fn library(&self) -> Option<Arc<Library>> {
        lock(&self.library).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where a published stream can be fetched from (no trailing slash).
pub struct Published {
    pub token: String,
    /// By this Mac's `.local` name where that resolves: survives the address
    /// changing, and is what Apple devices are happiest with.
    pub url: String,
    /// By IP address, for devices that don't speak mDNS.
    pub lan_url: String,
}

pub struct MediaServer {
    shared: Arc<Shared>,
    /// This Mac's Bonjour host name, e.g. `toms-macbook.local`.
    local_name: Option<String>,
    task: JoinHandle<()>,
    pub(super) client: reqwest::Client,
    /// Renderers being played on, by the token of the stream they fetch.
    pub(super) casts: Mutex<HashMap<String, Renderer>>,
}

impl MediaServer {
    pub async fn bind() -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared {
            port,
            streams: Mutex::default(),
            library: Mutex::default(),
        });
        let app = Router::new()
            .route("/", get(index))
            .route("/{token}/file/{name}", get(serve_file))
            .route("/{token}/hls/{name}", get(serve_hls))
            .route("/{token}/ts/{name}", get(serve_ts))
            .route("/library/{id}/file/{name}", get(library_file))
            .route("/library/{id}/ts/{name}", get(library_ts))
            .route("/dlna/{document}", get(dlna_document))
            .route("/dlna/control/{service}", post(dlna_control))
            .route(
                "/dlna/event/{service}",
                MethodRouter::new().fallback(dlna_event),
            )
            .with_state(shared.clone());
        let task = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::error!("media server stopped: {e}");
            }
        });
        let local_name = tokio::task::spawn_blocking(move || local_name(port))
            .await
            .ok()
            .flatten();
        Ok(Self {
            shared,
            local_name,
            task,
            client: super::renderer::client(),
            casts: Mutex::default(),
        })
    }

    pub fn port(&self) -> u16 {
        self.shared.port
    }

    /// Publish `stream` under a fresh token.
    pub fn publish(&self, stream: Stream) -> std::io::Result<Published> {
        let token = random_token()?;
        lock(&self.shared.streams).insert(token.clone(), stream);
        let port = self.shared.port;
        let lan_url = format!("http://{}:{port}/{token}", lan_address());
        let url = match &self.local_name {
            Some(name) => format!("http://{name}:{port}/{token}"),
            None => lan_url.clone(),
        };
        Ok(Published {
            token,
            url,
            lan_url,
        })
    }

    pub fn unpublish(&self, token: &str) {
        if let Some(Stream::Hls(session)) = lock(&self.shared.streams).remove(token) {
            session.close();
        }
    }

    /// Offer `items` to the local network as a DLNA media server called
    /// `name`, announced over SSDP. `uuid` identifies the server to devices
    /// across launches.
    pub fn share(&self, uuid: String, name: String, items: LibraryItems, tools: Option<Tools>) {
        let port = self.shared.port;
        let announcer = ssdp::announce(uuid.clone(), lan_address, move |ip| {
            format!("http://{ip}:{port}/dlna/device.xml")
        });
        let library = Library {
            uuid,
            name,
            items,
            tools,
            announcer,
        };
        if let Some(old) = lock(&self.shared.library).replace(Arc::new(library)) {
            old.announcer.abort();
        }
    }

    /// Stop offering the library. Returns the UUID that was announced.
    pub fn unshare(&self) -> Option<String> {
        let library = lock(&self.shared.library).take()?;
        library.announcer.abort();
        Some(library.uuid.clone())
    }

    pub fn shutdown(&self) {
        self.task.abort();
        self.unshare();
        for (_, stream) in lock(&self.shared.streams).drain() {
            if let Stream::Hls(session) = stream {
                session.close();
            }
        }
    }
}

fn random_token() -> std::io::Result<String> {
    Ok(random_bytes()?.iter().map(|b| format!("{b:02x}")).collect())
}

fn random_bytes() -> std::io::Result<[u8; 16]> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A random (version 4) UUID.
pub fn random_uuid() -> std::io::Result<String> {
    let mut b = random_bytes()?;
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// This Mac's address on the local network, which is what other devices
/// have to connect back to. Loopback when there's no network.
pub fn lan_address() -> IpAddr {
    // Connecting a UDP socket sends nothing; it only picks the interface a
    // packet to that address would leave from. mDNS's multicast group routes
    // over the LAN even when a VPN owns the default route.
    ["224.0.0.251:5353", "192.0.2.1:9"]
        .iter()
        .find_map(|target| {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
            socket.connect(target).ok()?;
            let ip = socket.local_addr().ok()?.ip();
            (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
        })
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// This Mac's Bonjour (mDNS) host name, if it resolves to the address
/// other devices reach us on.
fn local_name(port: u16) -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "LocalHostName"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let label = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if label.is_empty() {
        return None;
    }
    let name = format!("{label}.local");
    let lan = lan_address();
    let resolves = (name.as_str(), port)
        .to_socket_addrs()
        .ok()?
        .any(|addr| addr.ip() == lan);
    resolves.then_some(name)
}

/// Resolve a `Range` header against a file of `len` bytes to an inclusive
/// byte range. `Err` means the range can't be satisfied.
fn byte_range(header: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(header) = header else {
        return Ok(None);
    };
    let spec = header.trim().strip_prefix("bytes=").ok_or(())?;
    // Multiple ranges aren't worth supporting; players don't send them.
    let (start, end) = spec.split_once('-').ok_or(())?;
    let last = len.checked_sub(1).ok_or(())?;
    let range = match (start.trim(), end.trim()) {
        ("", suffix) => {
            let n: u64 = suffix.parse().map_err(|_| ())?;
            (len.saturating_sub(n.max(1)), last)
        }
        (start, "") => (start.parse().map_err(|_| ())?, last),
        (start, end) => (
            start.parse().map_err(|_| ())?,
            end.parse::<u64>().map_err(|_| ())?.min(last),
        ),
    };
    (range.0 <= range.1).then_some(Some(range)).ok_or(())
}

async fn file_response(source: &FileSource, mime: &'static str, headers: &HeaderMap) -> Response {
    let header = headers.get(RANGE).and_then(|v| v.to_str().ok());
    // The length, and so the range, is only known once the source is open.
    let mut range = Err(());
    let opened = source
        .open(|len| {
            range = byte_range(header, len);
            range.ok().map(|r| r.map_or(0, |(start, _)| start))
        })
        .await;
    let (reader, len) = match opened {
        Ok(Some(opened)) => opened,
        Ok(None) => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(CONTENT_RANGE, "bytes */*")],
            )
                .into_response()
        }
        Err(e) => {
            tracing::warn!("media file unavailable: {e}");
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let (status, start, end) = match range {
        Ok(Some((start, end))) => (StatusCode::PARTIAL_CONTENT, start, end),
        _ => (StatusCode::OK, 0, len.saturating_sub(1)),
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, mime)
        .header(ACCEPT_RANGES, "bytes")
        .header(CONTENT_LENGTH, count)
        .header("transferMode.dlna.org", "Streaming")
        .header("contentFeatures.dlna.org", dms::FILE_FEATURES);
    if status == StatusCode::PARTIAL_CONTENT {
        response = response.header(CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
    }
    let body = ReaderStream::with_capacity(reader.take(count), 64 * 1024);
    response
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_file(
    State(shared): State<Arc<Shared>>,
    Path((token, _name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    match shared.stream(&token) {
        Some(Stream::File { source, mime }) => file_response(&source, mime, &headers).await,
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn media(mime: &'static str, data: Bytes) -> Response {
    ([(CONTENT_TYPE, mime), (CACHE_CONTROL, "no-store")], data).into_response()
}

async fn serve_hls(
    State(shared): State<Arc<Shared>>,
    Path((token, name)): Path<(String, String)>,
) -> Response {
    let Some(Stream::Hls(session)) = shared.stream(&token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let result = match name.as_str() {
        "index.m3u8" => {
            let playlist = Bytes::from(session.playlist().to_owned());
            return media("application/vnd.apple.mpegurl", playlist);
        }
        "init.mp4" => session.init().await,
        other => match other.strip_suffix(".m4s").and_then(|n| n.parse().ok()) {
            Some(index) => session.segment(index).await,
            None => Err(HlsError::NotFound),
        },
    };
    match result {
        Ok(data) => media("video/mp4", data),
        Err(HlsError::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Err(HlsError::Timeout) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(HlsError::Failed(e)) => {
            tracing::warn!("hls segment {name} failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e).into_response()
        }
    }
}

/// ffmpeg's output; the process dies with the response it feeds.
struct ChildOutput {
    stdout: ChildStdout,
    _child: Child,
}

impl AsyncRead for ChildOutput {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

/// Start time asked for by a DLNA `TimeSeekRange.dlna.org: npt=…` header,
/// in seconds or `H:MM:SS`.
fn time_seek(headers: &HeaderMap) -> Option<f64> {
    let value = headers.get("timeseekrange.dlna.org")?.to_str().ok()?;
    let start = value.trim().strip_prefix("npt=")?.split('-').next()?;
    upnp::parse_clock(start).filter(|s| *s > 0.0)
}

fn transcode_response(transcode: &Transcode, method: &Method, headers: &HeaderMap) -> Response {
    let start = time_seek(headers).unwrap_or(0.0);
    let mut response = Response::builder()
        .header(CONTENT_TYPE, dms::TRANSCODE_MIME)
        .header("transferMode.dlna.org", "Streaming")
        .header("contentFeatures.dlna.org", dms::TRANSCODE_FEATURES);
    if let (true, Some(duration)) = (start > 0.0, transcode.duration) {
        response = response.header(
            "TimeSeekRange.dlna.org",
            format!("npt={start:.3}-{duration:.3}/{duration:.3}"),
        );
    }
    let failed = |_| StatusCode::INTERNAL_SERVER_ERROR.into_response();
    // Devices probe with HEAD before fetching; don't start ffmpeg for that.
    if method == Method::HEAD {
        return response.body(Body::empty()).unwrap_or_else(failed);
    }
    let spawned = Command::new(&transcode.ffmpeg)
        .args(plan::ts_args(&transcode.plan, &transcode.input, start))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            tracing::warn!("couldn't run ffmpeg: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(stdout) = child.stdout.take() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let output = ChildOutput {
        stdout,
        _child: child,
    };
    response
        .body(Body::from_stream(ReaderStream::with_capacity(
            output,
            64 * 1024,
        )))
        .unwrap_or_else(failed)
}

async fn serve_ts(
    State(shared): State<Arc<Shared>>,
    Path((token, _name)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    match shared.stream(&token) {
        Some(Stream::Ts(transcode)) => transcode_response(&transcode, &method, &headers),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn library_item(shared: &Shared, id: &str) -> Option<(Arc<Library>, LibraryItem)> {
    let library = shared.library()?;
    let item = (library.items)().into_iter().find(|item| item.id == id)?;
    Some((library, item))
}

async fn library_file(
    State(shared): State<Arc<Shared>>,
    Path((id, _name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    match library_item(&shared, &id) {
        Some((_, item)) => {
            file_response(&item.source, super::mime_for(&item.extension), &headers).await
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn library_ts(
    State(shared): State<Arc<Shared>>,
    Path((id, _name)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some((library, item)) = library_item(&shared, &id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(tools) = &library.tools else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let planned = match probe::probe(&tools.ffprobe, &item.input).await {
        Ok(info) => plan::ts_plan(&info, &tools.encoders).map(|plan| (plan, info.duration)),
        Err(e) => Err(e),
    };
    match planned {
        Ok((plan, duration)) => {
            let transcode = Transcode {
                ffmpeg: tools.ffmpeg.clone(),
                plan,
                input: item.input,
                duration,
            };
            transcode_response(&transcode, &method, &headers)
        }
        Err(e) => {
            tracing::warn!("can't convert {}: {e}", item.title);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The address the client reached us on, so the URLs we hand back work
/// from where it sits.
fn base_url(shared: &Shared, headers: &HeaderMap) -> String {
    match headers.get(HOST).and_then(|v| v.to_str().ok()) {
        Some(host) if !host.is_empty() => format!("http://{host}"),
        _ => format!("http://{}:{}", lan_address(), shared.port),
    }
}

fn entries(library: &Library, base: &str) -> Vec<dms::Entry> {
    (library.items)()
        .into_iter()
        .map(|item| {
            let ext = if item.extension.is_empty() {
                "bin"
            } else {
                item.extension.as_str()
            };
            let convertible = library.tools.is_some() && !item.audio;
            dms::Entry {
                url: format!("{base}/library/{}/file/media.{ext}", item.id),
                transcode_url: convertible
                    .then(|| format!("{base}/library/{}/ts/media.ts", item.id)),
                mime: super::mime_for(&item.extension),
                audio: item.audio,
                size: item.size,
                title: item.title,
                id: item.id,
            }
        })
        .collect()
}

fn xml(body: String) -> Response {
    ([(CONTENT_TYPE, "text/xml; charset=\"utf-8\"")], body).into_response()
}

async fn dlna_document(
    State(shared): State<Arc<Shared>>,
    Path(document): Path<String>,
) -> Response {
    let Some(library) = shared.library() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match document.as_str() {
        "device.xml" => xml(dms::device(&library.uuid, &library.name)),
        "cds.xml" => xml(dms::content_directory_scpd()),
        "cm.xml" => xml(dms::connection_manager_scpd()),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn dlna_control(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    request: String,
) -> Response {
    let Some(library) = shared.library() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let entries = entries(&library, &base_url(&shared, &headers));
    match dms::control(&request, &library.name, &entries) {
        Ok(reply) => xml(reply),
        Err((code, description)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(CONTENT_TYPE, "text/xml; charset=\"utf-8\"")],
            upnp::fault(code, description),
        )
            .into_response(),
    }
}

/// Nothing here ever changes state worth an event, but some devices won't
/// talk to a server that refuses their subscription.
async fn dlna_event(State(shared): State<Arc<Shared>>, method: Method) -> Response {
    if shared.library().is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method.as_str() != "SUBSCRIBE" {
        return StatusCode::OK.into_response();
    }
    let sid = random_uuid().unwrap_or_default();
    (
        [
            ("SID", format!("uuid:{sid}")),
            ("TIMEOUT", "Second-1800".to_string()),
        ],
        "",
    )
        .into_response()
}

/// A plain page listing the shared files, for browsers that follow the
/// Bonjour announcement.
async fn index(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    let Some(library) = shared.library() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let links: String = entries(&library, &base_url(&shared, &headers))
        .iter()
        .map(|e| {
            format!(
                "<li><a href=\"{}\">{}</a></li>",
                upnp::escape(&e.url),
                upnp::escape(&e.title)
            )
        })
        .collect();
    let name = upnp::escape(&library.name);
    let page = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{name}</title></head>\
         <body><h1>{name}</h1><ul>{links}</ul></body></html>"
    );
    ([(CONTENT_TYPE, "text/html; charset=utf-8")], page).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ranges() {
        assert_eq!(byte_range(None, 100), Ok(None));
        assert_eq!(byte_range(Some("bytes=0-"), 100), Ok(Some((0, 99))));
        assert_eq!(byte_range(Some("bytes=10-19"), 100), Ok(Some((10, 19))));
        assert_eq!(byte_range(Some("bytes=90-500"), 100), Ok(Some((90, 99))));
        assert_eq!(byte_range(Some("bytes=-10"), 100), Ok(Some((90, 99))));
        assert_eq!(byte_range(Some("bytes=-500"), 100), Ok(Some((0, 99))));
        assert_eq!(byte_range(Some("bytes=100-"), 100), Err(()));
        assert_eq!(byte_range(Some("bytes=20-10"), 100), Err(()));
        assert_eq!(byte_range(Some("items=0-1"), 100), Err(()));
        assert_eq!(byte_range(Some("bytes=0-"), 0), Err(()));
        assert_eq!(byte_range(None, 0), Ok(None));
    }

    async fn get(port: u16, path: &str, range: Option<&str>) -> (String, Vec<u8>) {
        use tokio::io::AsyncWriteExt;
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let range = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{range}\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&response[..split]).to_lowercase();
        (head, response[split + 4..].to_vec())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn serves_file_ranges_only_under_the_token() {
        let path =
            std::env::temp_dir().join(format!("neotorrent-media-{}", random_token().unwrap()));
        let content: Vec<u8> = (0..=255).collect();
        std::fs::write(&path, &content).unwrap();
        let server = MediaServer::bind().await.unwrap();
        let published = server
            .publish(Stream::File {
                source: FileSource::Disk(path.clone()),
                mime: "video/mp4",
            })
            .unwrap();
        let token = published.token;
        assert!(published
            .url
            .ends_with(&format!(":{}/{token}", server.port())));
        assert!(published
            .lan_url
            .ends_with(&format!(":{}/{token}", server.port())));

        let (head, body) = get(server.port(), &format!("/{token}/file/a.mp4"), None).await;
        assert!(head.starts_with("http/1.1 200"));
        assert!(head.contains("content-type: video/mp4") && head.contains("accept-ranges: bytes"));
        assert_eq!(body, content);

        let file = format!("/{token}/file/a.mp4");
        let (head, body) = get(server.port(), &file, Some("bytes=16-31")).await;
        assert!(head.starts_with("http/1.1 206"));
        assert!(head.contains("content-range: bytes 16-31/256"));
        assert_eq!(body, &content[16..32]);

        let (head, body) = get(server.port(), &file, Some("bytes=-4")).await;
        assert!(head.contains("content-range: bytes 252-255/256"));
        assert_eq!(body, &content[252..]);

        let (head, _) = get(server.port(), &file, Some("bytes=999-")).await;
        assert!(head.starts_with("http/1.1 416"));

        let (head, _) = get(server.port(), "/wrong-token/file/a.mp4", None).await;
        assert!(head.starts_with("http/1.1 404"));
        let (head, _) = get(server.port(), &format!("/{token}/hls/index.m3u8"), None).await;
        assert!(head.starts_with("http/1.1 404"));

        server.unpublish(&token);
        let (head, _) = get(server.port(), &file, None).await;
        assert!(head.starts_with("http/1.1 404"));
        server.shutdown();
        let _ = std::fs::remove_file(path);
    }
}
