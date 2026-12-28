//! Thin wrapper around `librqbit::Session` exposing only what the Swift UI
//! needs.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use librqbit::api::{Api, TorrentIdOrHash};
use librqbit::dht::PersistentDhtConfig;
use librqbit::http_api::{HttpApi, HttpApiOptions};
use librqbit::tracing_subscriber_config_utils::InitLoggingOptions;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Magnet, ManagedTorrent, Session,
    SessionOptions, SessionPersistenceConfig, TorrentStatsState,
};
use thiserror::Error;
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;

use crate::media::{self, CastCommand, CastStatus, CastTarget, MediaServer, Playback};

const MAX_TORRENT_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
// librqbit's rate limiter refills in 16 KiB chunks; anything below that
// starves every peer connection.
const MIN_RATE_LIMIT: NonZeroU32 = NonZeroU32::new(64 * 1024).unwrap();
const LISTEN_PORTS: std::ops::Range<u16> = 4240..4260;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session: {0}")]
    Session(String),
    #[error("torrent: {0}")]
    Torrent(String),
    #[error("torrent {0} not found")]
    NotFound(u64),
    #[error("{0}")]
    Media(String),
}

impl From<anyhow::Error> for SessionError {
    fn from(e: anyhow::Error) -> Self {
        Self::Session(format!("{e:#}"))
    }
}

pub struct NeoTorrentSession {
    inner: Arc<Session>,
    api: Api,
    download_dir: PathBuf,
    state_dir: PathBuf,
    streaming_port: u16,
    http_task: JoinHandle<()>,
    next_id: AtomicUsize,
    /// Serves in-app playback; started on first use.
    media: OnceCell<MediaServer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddedTorrent {
    pub id: u64,
    pub already_managed: bool,
}

impl NeoTorrentSession {
    /// Build a session that:
    /// - Downloads into `download_dir` by default.
    /// - Persists session state (torrent list, fastresume, DHT) under
    ///   `state_dir`, so torrents resume automatically on next launch.
    /// - Accepts incoming peer connections (UPnP-forwarded when possible).
    pub async fn new(download_dir: PathBuf, state_dir: PathBuf) -> Result<Self, SessionError> {
        // GUI apps get a 256 open-file soft limit. Peer sockets exhaust it at
        // launch, and then librqbit's and AppKit's own file opens fail too.
        match librqbit::try_increase_nofile_limit() {
            Ok(limit) => tracing::info!("open file limit: {limit}"),
            Err(e) => tracing::warn!("couldn't raise open file limit: {e:#}"),
        }
        Self::start(download_dir, state_dir, true).await
    }

    async fn start(
        download_dir: PathBuf,
        state_dir: PathBuf,
        network: bool,
    ) -> Result<Self, SessionError> {
        std::fs::create_dir_all(&state_dir)
            .map_err(|e| SessionError::Session(format!("create {state_dir:?}: {e}")))?;
        quarantine_corrupt_session_file(&state_dir);

        let options = |persist_dht: bool| SessionOptions {
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(state_dir.clone()),
            }),
            disable_dht: !network,
            disable_dht_persistence: !persist_dht,
            dht_config: Some(PersistentDhtConfig {
                config_filename: Some(state_dir.join("dht.json")),
                ..Default::default()
            }),
            listen_port_range: network.then_some(LISTEN_PORTS),
            enable_upnp_port_forwarding: network,
            ..Default::default()
        };
        // The persisted DHT state pins a UDP port; if something else grabbed it
        // since the last run, start with a fresh DHT instead of failing.
        let inner = match Session::new_with_opts(download_dir.clone(), options(true)).await {
            Ok(s) => s,
            Err(_) if network => {
                Session::new_with_opts(download_dir.clone(), options(false)).await?
            }
            Err(e) => return Err(e.into()),
        };

        // librqbit's HTTP API serves byte-range streams of torrent files and
        // blocks on not-yet-downloaded pieces. Read-only: anything that can
        // reach the port must not be able to add or delete torrents.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| SessionError::Session(format!("bind streaming socket: {e}")))?;
        let streaming_port = listener
            .local_addr()
            .map_err(|e| SessionError::Session(format!("local_addr: {e}")))?
            .port();
        let api = Api::new(inner.clone(), None, None);
        let http_api = HttpApi::new(
            api.clone(),
            Some(HttpApiOptions {
                read_only: true,
                basic_auth: None,
            }),
        );
        let http_task = tokio::spawn(async move {
            if let Err(e) = http_api.make_http_api_and_run(listener, None).await {
                tracing::error!("streaming server stopped: {e:#}");
            }
        });

        // librqbit derives new ids from the persisted max id, which races when
        // several adds are in flight. Hand out ids ourselves instead.
        let next_id = inner.with_torrents(|it| it.map(|(id, _)| id + 1).max().unwrap_or(0));

        Ok(Self {
            inner,
            api,
            download_dir,
            state_dir,
            streaming_port,
            http_task,
            next_id: AtomicUsize::new(next_id),
            media: OnceCell::new(),
        })
    }

    pub fn streaming_port(&self) -> u16 {
        self.streaming_port
    }

    pub fn download_dir(&self) -> &PathBuf {
        &self.download_dir
    }

    /// Add a magnet link, http(s) .torrent URL, or local .torrent file
    /// (path or `file://` URL). `output_folder` overrides the session's
    /// default download folder; multi-file torrents still get their own
    /// subfolder inside it. `organize` instead files the torrent under
    /// `<year>/<initial>/<title>/` in that folder (see `shelf`).
    pub async fn add(
        &self,
        uri: &str,
        output_folder: Option<PathBuf>,
        organize: bool,
    ) -> Result<AddedTorrent, SessionError> {
        let add = if uri.starts_with("magnet:") {
            // librqbit only detects duplicates after resolving metadata, which
            // can take minutes. Check up front.
            let existing = Magnet::parse(uri)
                .ok()
                .and_then(|m| m.as_id20())
                .and_then(|h| self.inner.get(TorrentIdOrHash::Hash(h)));
            if let Some(h) = existing {
                return Ok(AddedTorrent {
                    id: h.id() as u64,
                    already_managed: true,
                });
            }
            AddTorrent::from_url(uri)
        } else if uri.starts_with("http://") || uri.starts_with("https://") {
            AddTorrent::from_url(uri)
        } else {
            AddTorrent::from_bytes(read_torrent_file(uri)?)
        };

        let mut opts = AddTorrentOptions {
            overwrite: true,
            ..Default::default()
        };
        let base = output_folder.unwrap_or_else(|| self.download_dir.clone());
        let add = if !organize && base == self.download_dir {
            add
        } else {
            // An explicit output_folder disables librqbit's per-torrent
            // subfolder, and the shelf depends on the torrent's name, so
            // resolve metadata first and build the folder ourselves.
            let resp = self
                .inner
                .add_torrent(
                    add,
                    Some(AddTorrentOptions {
                        list_only: true,
                        ..Default::default()
                    }),
                )
                .await?;
            let AddTorrentResponse::ListOnly(r) = resp else {
                return Err(SessionError::Torrent("expected list-only response".into()));
            };
            let sub = r
                .output_folder
                .strip_prefix(&self.download_dir)
                .unwrap_or(Path::new(""));
            let folder = if organize {
                // A single-file torrent has no subfolder and is named after
                // its file.
                let is_file = sub.as_os_str().is_empty();
                let name = match r.info.name.as_ref().map(|n| &n.0[..]) {
                    Some(n) if !n.is_empty() => String::from_utf8_lossy(n).into_owned(),
                    _ => sub.to_string_lossy().into_owned(),
                };
                base.join(shelf(&name, is_file))
            } else {
                base.join(sub)
            };
            opts.output_folder = Some(folder.to_string_lossy().into_owned());
            opts.only_files = r.only_files;
            opts.initial_peers = Some(r.seen_peers);
            AddTorrent::TorrentFileBytes(r.torrent_bytes)
        };
        opts.preferred_id = Some(self.next_id.fetch_add(1, Ordering::Relaxed));

        match self.inner.add_torrent(add, Some(opts)).await? {
            AddTorrentResponse::Added(id, _) => Ok(AddedTorrent {
                id: id as u64,
                already_managed: false,
            }),
            AddTorrentResponse::AlreadyManaged(id, _) => Ok(AddedTorrent {
                id: id as u64,
                already_managed: true,
            }),
            AddTorrentResponse::ListOnly(_) => {
                Err(SessionError::Torrent("list-only response".into()))
            }
        }
    }

    pub fn handle(&self, id: u64) -> Result<Arc<ManagedTorrent>, SessionError> {
        self.inner
            .get(TorrentIdOrHash::Id(id as usize))
            .ok_or(SessionError::NotFound(id))
    }

    pub fn handles(&self) -> Vec<Arc<ManagedTorrent>> {
        self.inner
            .with_torrents(|iter| iter.map(|(_, h)| h.clone()).collect())
    }

    pub async fn pause(&self, id: u64) -> Result<(), SessionError> {
        let h = self.handle(id)?;
        self.inner.pause(&h).await?;
        Ok(())
    }

    pub async fn resume(&self, id: u64) -> Result<(), SessionError> {
        let h = self.handle(id)?;
        self.inner.unpause(&h).await?;
        Ok(())
    }

    pub async fn remove(&self, id: u64, delete_files: bool) -> Result<(), SessionError> {
        self.inner
            .delete(TorrentIdOrHash::Id(id as usize), delete_files)
            .await?;
        Ok(())
    }

    /// Folder librqbit writes this torrent's files into. File paths from
    /// `files()` are relative to it.
    pub fn output_folder(&self, id: u64) -> Result<PathBuf, SessionError> {
        let details = self
            .api
            .api_torrent_details(TorrentIdOrHash::Id(id as usize))
            .map_err(|_| SessionError::NotFound(id))?;
        Ok(PathBuf::from(details.output_folder))
    }

    pub fn files(&self, id: u64) -> Result<Vec<FileEntry>, SessionError> {
        Ok(file_entries(&self.handle(id)?))
    }

    pub async fn set_only_files(&self, id: u64, indices: Vec<u32>) -> Result<(), SessionError> {
        let h = self.handle(id)?;
        let set: std::collections::HashSet<usize> =
            indices.into_iter().map(|i| i as usize).collect();
        self.inner.update_only_files(&h, &set).await?;
        Ok(())
    }

    /// Set session-wide rate limits in bytes per second. Pass 0 for "unlimited".
    pub fn set_rate_limits(&self, download_bps: u32, upload_bps: u32) {
        let limit = |bps: u32| NonZeroU32::new(bps).map(|b| b.max(MIN_RATE_LIMIT));
        self.inner.ratelimits.set_download_bps(limit(download_bps));
        self.inner.ratelimits.set_upload_bps(limit(upload_bps));
    }

    /// Make a file playable by AVPlayer and AirPlay receivers and return
    /// where to fetch it. `tool_dirs` are searched for ffmpeg first. Call
    /// `stop_playback` with the returned token when done.
    pub async fn start_playback(
        &self,
        id: u64,
        file_index: u32,
        tool_dirs: Vec<PathBuf>,
        level: media::Level,
    ) -> Result<Playback, SessionError> {
        let source = self.source(id, file_index)?;
        self.media_server()
            .await?
            .open(source, &tool_dirs, level)
            .await
            .map_err(SessionError::Media)
    }

    async fn media_server(&self) -> Result<&MediaServer, SessionError> {
        self.media
            .get_or_try_init(MediaServer::bind)
            .await
            .map_err(|e| SessionError::Media(format!("couldn't start the media server: {e}")))
    }

    fn source(&self, id: u64, file_index: u32) -> Result<media::Source, SessionError> {
        let entry = self
            .files(id)?
            .into_iter()
            .find(|f| f.index == file_index)
            .ok_or_else(|| SessionError::Media("no such file in this torrent".into()))?;
        let path = self.output_folder(id)?.join(&entry.path);
        let complete = is_complete(&entry, &path);
        Ok(media::Source {
            api: self.api.clone(),
            torrent: id as usize,
            file: file_index as usize,
            name: entry.path,
            local: complete.then_some(path),
            stream_url: stream_url(self.streaming_port, id, file_index),
        })
    }

    /// DLNA renderers (TVs, consoles, receivers) found on the local network
    /// within `wait`.
    pub async fn cast_targets(
        &self,
        wait: std::time::Duration,
    ) -> Result<Vec<CastTarget>, SessionError> {
        Ok(self.media_server().await?.cast_targets(wait).await)
    }

    /// Play a file on the DLNA renderer at `location` (from `cast_targets`).
    /// Returns a token for `cast_command`, `cast_status` and `stop_cast`.
    pub async fn cast(
        &self,
        id: u64,
        file_index: u32,
        tool_dirs: Vec<PathBuf>,
        location: &str,
    ) -> Result<String, SessionError> {
        let source = self.source(id, file_index)?;
        self.media_server()
            .await?
            .cast(source, &tool_dirs, location)
            .await
            .map_err(SessionError::Media)
    }

    pub async fn cast_command(
        &self,
        token: &str,
        command: CastCommand,
    ) -> Result<(), SessionError> {
        self.media_server()
            .await?
            .cast_command(token, command)
            .await
            .map_err(SessionError::Media)
    }

    pub async fn cast_status(&self, token: &str) -> Result<CastStatus, SessionError> {
        self.media_server()
            .await?
            .cast_status(token)
            .await
            .map_err(SessionError::Media)
    }

    pub async fn stop_cast(&self, token: &str) {
        if let Some(server) = self.media.get() {
            server.stop_cast(token).await;
        }
    }

    /// Announce a DLNA media server called `name` on the local network that
    /// lists every media file in the session, or (`None`) stop. Returns the
    /// port the server listens on.
    pub async fn set_sharing(
        &self,
        name: Option<String>,
        tool_dirs: Vec<PathBuf>,
    ) -> Result<u16, SessionError> {
        let server = self.media_server().await?;
        let sharing = name.map(|name| (name, self.library()));
        server
            .set_sharing(sharing, &self.state_dir, &tool_dirs)
            .await
            .map_err(SessionError::Media)?;
        Ok(server.port())
    }

    /// Lists the session's media files for the shared library, each time
    /// it's called.
    fn library(&self) -> media::LibraryItems {
        let session = self.inner.clone();
        let api = self.api.clone();
        let port = self.streaming_port;
        Arc::new(move || {
            let mut items = Vec::new();
            for handle in session.with_torrents(|it| it.map(|(_, h)| h.clone()).collect::<Vec<_>>())
            {
                let id = handle.id();
                let Ok(details) = api.api_torrent_details(TorrentIdOrHash::Id(id)) else {
                    continue;
                };
                let folder = PathBuf::from(details.output_folder);
                for entry in file_entries(&handle) {
                    let name = Path::new(&entry.path);
                    let extension = name
                        .extension()
                        .map(|e| e.to_string_lossy().to_lowercase())
                        .unwrap_or_default();
                    let Some(audio) = media::media_kind(&extension).filter(|_| entry.selected)
                    else {
                        continue;
                    };
                    let path = folder.join(&entry.path);
                    let url = stream_url(port, id as u64, entry.index);
                    let (source, input) = if is_complete(&entry, &path) {
                        let input = path.to_string_lossy().into_owned();
                        (media::FileSource::Disk(path), input)
                    } else {
                        let source = media::FileSource::Torrent {
                            api: api.clone(),
                            torrent: id,
                            file: entry.index as usize,
                        };
                        (source, url)
                    };
                    items.push(media::LibraryItem {
                        id: format!("{id}-{}", entry.index),
                        title: name
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        extension,
                        size: entry.length,
                        audio,
                        source,
                        input,
                    });
                }
            }
            items
        })
    }

    /// Stop serving a playback and whatever ffmpeg is producing for it.
    pub fn stop_playback(&self, token: &str) {
        if let Some(server) = self.media.get() {
            server.unpublish(token);
        }
    }

    /// Pause every torrent (without persisting the pause) and stop background
    /// tasks. Call before the process exits.
    pub async fn shutdown(&self) {
        if let Some(server) = self.media.get() {
            server.shutdown();
        }
        self.http_task.abort();
        self.inner.stop().await;
    }
}

/// Words that end the title in a release name that has no year.
const RELEASE_TAGS: [&str; 16] = [
    "bluray", "brrip", "bdrip", "webrip", "webdl", "hdtv", "dvdrip", "hdrip", "x264", "x265",
    "h264", "h265", "hevc", "remux", "uhd", "4k",
];

/// Where a torrent called `name` goes in an organized download folder:
/// `<year>/<initial>/<title>`, e.g. `2019/P/Parasite` for
/// "Parasite.2019.1080p.BluRay". The year is the last standalone 1900–2099
/// number in the name ("Unknown Year" without one). The title is what comes
/// before the year or the first release tag, with separators turned into
/// spaces; `is_file` drops a file extension first. The initial is the
/// title's first letter, or `#` for anything else.
fn shelf(name: &str, is_file: bool) -> PathBuf {
    let extension = Path::new(name).extension().and_then(|e| e.to_str());
    let name = match extension {
        Some(e) if is_file && e.len() <= 4 && !e.bytes().all(|b| b.is_ascii_digit()) => {
            &name[..name.len() - e.len() - 1]
        }
        _ => name,
    };
    // A leading "[group]" isn't part of the title.
    let name = match name.trim_start().strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or(name, |(_, after)| after),
        None => name,
    };

    let mut words: Vec<(usize, &str)> = Vec::new();
    let mut start = None;
    for (i, c) in name.char_indices().chain([(name.len(), ' ')]) {
        match (c.is_alphanumeric(), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                words.push((s, &name[s..i]));
                start = None;
            }
            _ => {}
        }
    }
    let is_year = |w: &str| {
        w.len() == 4 && w.bytes().all(|b| b.is_ascii_digit()) && ("1900"..="2099").contains(&w)
    };
    let is_tag = |w: &str| {
        let w = w.to_ascii_lowercase();
        let resolution = w
            .strip_suffix(['p', 'i'])
            .is_some_and(|n| (3..=4).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
        resolution || RELEASE_TAGS.contains(&w.as_str())
    };
    let year = words.iter().rposition(|(_, w)| is_year(w));
    // The first word is always title: "1917", "2012".
    let end = words
        .iter()
        .enumerate()
        .skip(1)
        .find(|(i, (_, w))| Some(*i) == year || is_tag(w))
        .map_or(name.len(), |(_, (at, _))| *at);

    let title: String = name[..end]
        .chars()
        .map(|c| {
            if matches!(c, '.' | '_' | '/' | ':') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = title
        .trim_start_matches(|c: char| !c.is_alphanumeric() && c != '(')
        .trim_end_matches(|c: char| !c.is_alphanumeric() && !matches!(c, ')' | '!' | '?'));
    let title = if title.is_empty() { "Unknown" } else { title };
    let initial = match title.chars().find(|c| c.is_alphanumeric()) {
        Some(c) if c.is_alphabetic() => c.to_uppercase().collect(),
        _ => "#".to_string(),
    };
    Path::new(year.map_or("Unknown Year", |i| words[i].1))
        .join(initial)
        .join(title)
}

/// A torrent's files. Empty until its metadata is resolved.
fn file_entries(h: &Arc<ManagedTorrent>) -> Vec<FileEntry> {
    let progress = h.stats().file_progress;
    // None ⇒ all files selected; Some(set) ⇒ only those.
    let only: Option<std::collections::HashSet<usize>> =
        h.only_files().map(|v| v.into_iter().collect());
    h.with_metadata(|m| {
        m.file_infos
            .iter()
            .enumerate()
            .map(|(i, fi)| FileEntry {
                index: i as u32,
                path: fi.relative_filename.to_string_lossy().into_owned(),
                length: fi.len,
                downloaded: progress.get(i).copied().unwrap_or(0),
                selected: only.as_ref().is_none_or(|s| s.contains(&i)),
            })
            .collect()
    })
    .unwrap_or_default()
}

/// The file is fully downloaded and on disk at `path`.
fn is_complete(entry: &FileEntry, path: &Path) -> bool {
    entry.downloaded >= entry.length
        && std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == entry.length)
}

/// librqbit's loopback URL for a file; reads block on missing pieces.
fn stream_url(port: u16, id: u64, file_index: u32) -> String {
    format!("http://127.0.0.1:{port}/torrents/{id}/stream/{file_index}")
}

/// Send librqbit's logs to `log_file`, rotating it once it passes 10 MiB.
/// Must run inside a tokio runtime; only the first call has an effect.
pub fn init_logging(log_file: &Path) {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        if let Some(dir) = log_file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::metadata(log_file).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
            let _ = std::fs::rename(log_file, log_file.with_extension("old.log"));
        }
        let Some(path) = log_file.to_str() else {
            return;
        };
        let opts = InitLoggingOptions {
            default_rust_log_value: Some("warn"),
            log_file: Some(path),
            log_file_rust_log: Some("info"),
        };
        if let Err(e) = librqbit::tracing_subscriber_config_utils::init_logging(opts) {
            eprintln!("neotorrent: logging disabled: {e:#}");
        }
    });
}

fn read_torrent_file(uri: &str) -> Result<Vec<u8>, SessionError> {
    let path = if uri.starts_with("file:") {
        url::Url::parse(uri)
            .ok()
            .and_then(|u| u.to_file_path().ok())
            .ok_or_else(|| SessionError::Torrent(format!("invalid file URL: {uri}")))?
    } else {
        PathBuf::from(uri)
    };
    let is_torrent = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
    if !is_torrent {
        return Err(SessionError::Torrent(format!(
            "not a .torrent file: {}",
            path.display()
        )));
    }
    let len = std::fs::metadata(&path)
        .map_err(|e| SessionError::Torrent(format!("error reading local file {path:?}: {e}")))?
        .len();
    if len > MAX_TORRENT_FILE_BYTES {
        return Err(SessionError::Torrent(format!(
            "invalid torrent: {} is too large",
            path.display()
        )));
    }
    std::fs::read(&path)
        .map_err(|e| SessionError::Torrent(format!("error reading local file {path:?}: {e}")))
}

/// librqbit refuses to start when `session.json` doesn't parse. Move a
/// corrupt file aside so the app can start (with an empty torrent list)
/// instead of failing on every launch.
fn quarantine_corrupt_session_file(state_dir: &Path) {
    let path = state_dir.join("session.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
        let aside = state_dir.join("session.json.corrupt");
        tracing::error!("session.json is corrupt, moving it to {aside:?}");
        let _ = std::fs::rename(&path, aside);
    }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub index: u32,
    pub path: String,
    pub length: u64,
    pub downloaded: u64,
    pub selected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TorrentState {
    Initializing,
    Live,
    Paused,
    Error,
}

impl From<TorrentStatsState> for TorrentState {
    fn from(s: TorrentStatsState) -> Self {
        match s {
            TorrentStatsState::Initializing => Self::Initializing,
            TorrentStatsState::Live => Self::Live,
            TorrentStatsState::Paused => Self::Paused,
            TorrentStatsState::Error => Self::Error,
        }
    }
}

/// Snapshot of a torrent's progress for the UI.
#[derive(Debug, Clone)]
pub struct TorrentSnapshot {
    pub id: u64,
    pub info_hash: String,
    pub name: Option<String>,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub progress: f64,
    pub download_bps: u64,
    pub upload_bps: u64,
    pub peers_live: u32,
    pub peers_seen: u32,
    pub is_finished: bool,
    pub state: TorrentState,
    pub error: Option<String>,
}

pub fn snapshot(handle: &Arc<ManagedTorrent>) -> TorrentSnapshot {
    let stats = handle.stats();
    let live = stats.live.as_ref();
    TorrentSnapshot {
        id: handle.id() as u64,
        info_hash: handle.info_hash().as_string(),
        name: handle.name(),
        total_bytes: stats.total_bytes,
        downloaded_bytes: stats.progress_bytes,
        uploaded_bytes: stats.uploaded_bytes,
        progress: if stats.total_bytes == 0 {
            0.0
        } else {
            stats.progress_bytes as f64 / stats.total_bytes as f64
        },
        // Speed.mbps is actually MiB/s (per Display impl). Convert to B/s.
        download_bps: live
            .map(|l| (l.download_speed.mbps * 1024.0 * 1024.0) as u64)
            .unwrap_or(0),
        upload_bps: live
            .map(|l| (l.upload_speed.mbps * 1024.0 * 1024.0) as u64)
            .unwrap_or(0),
        peers_live: live.map(|l| l.snapshot.peer_stats.live as u32).unwrap_or(0),
        peers_seen: live.map(|l| l.snapshot.peer_stats.seen as u32).unwrap_or(0),
        is_finished: stats.finished,
        state: stats.state.into(),
        error: stats.error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit::{create_torrent, CreateTorrentOptions};
    use std::time::Duration;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!("neotorrent-test-{name}-{nanos}"));
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::create_dir_all(root.join("downloads")).unwrap();
            Self { root }
        }

        fn downloads(&self) -> PathBuf {
            self.root.join("downloads")
        }

        fn state(&self) -> PathBuf {
            self.root.join("state")
        }

        /// Write `files` under src/<name>/ (or src/<name> for a single file)
        /// and return the path of a .torrent describing it.
        async fn torrent(&self, name: &str, files: &[(&str, usize)]) -> PathBuf {
            let content = if files.len() == 1 && files[0].0 == name {
                let p = self.root.join("src").join(name);
                std::fs::write(&p, vec![7u8; files[0].1]).unwrap();
                p
            } else {
                let dir = self.root.join("src").join(name);
                std::fs::create_dir_all(&dir).unwrap();
                for (f, len) in files {
                    std::fs::write(dir.join(f), vec![7u8; *len]).unwrap();
                }
                dir
            };
            let t = create_torrent(&content, CreateTorrentOptions::default())
                .await
                .unwrap();
            let out = self.root.join(format!("{name}.torrent"));
            std::fs::write(&out, t.as_bytes().unwrap()).unwrap();
            out
        }

        async fn session(&self) -> NeoTorrentSession {
            NeoTorrentSession::start(self.downloads(), self.state(), false)
                .await
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    async fn wait_for_state(s: &NeoTorrentSession, id: u64, state: TorrentState) {
        for _ in 0..100 {
            if snapshot(&s.handle(id).unwrap()).state == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("torrent {id} never reached {state:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn adding_same_torrent_twice_reports_already_managed() {
        let fx = Fixture::new("dup");
        let t = fx.torrent("a.bin", &[("a.bin", 1000)]).await;
        let s = fx.session().await;
        let first = s.add(t.to_str().unwrap(), None, false).await.unwrap();
        let second = s.add(t.to_str().unwrap(), None, false).await.unwrap();
        assert!(!first.already_managed);
        assert_eq!(
            second,
            AddedTorrent {
                id: first.id,
                already_managed: true
            }
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_adds_get_unique_ids() {
        let fx = Fixture::new("concurrent");
        let mut paths = Vec::new();
        for i in 0..5 {
            let name = format!("f{i}.bin");
            paths.push(fx.torrent(&name, &[(&name, 1000 + i)]).await);
        }
        let s = Arc::new(fx.session().await);
        let tasks: Vec<_> = paths
            .into_iter()
            .map(|p| {
                let s = s.clone();
                tokio::spawn(async move { s.add(p.to_str().unwrap(), None, false).await.unwrap() })
            })
            .collect();
        let mut ids = Vec::new();
        for t in tasks {
            let added = t.await.unwrap();
            assert!(!added.already_managed);
            ids.push(added.id);
        }
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 5);
        assert_eq!(s.handles().len(), 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_folder_matches_librqbit_layout() {
        let fx = Fixture::new("layout");
        let single = fx.torrent("one.bin", &[("one.bin", 1000)]).await;
        let multi = fx.torrent("pack", &[("x.bin", 10), ("y.bin", 20)]).await;
        let s = fx.session().await;

        let a = s.add(single.to_str().unwrap(), None, false).await.unwrap();
        assert_eq!(s.output_folder(a.id).unwrap(), fx.downloads());

        let b = s.add(multi.to_str().unwrap(), None, false).await.unwrap();
        assert_eq!(s.output_folder(b.id).unwrap(), fx.downloads().join("pack"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn custom_output_folder_keeps_subfolder() {
        let fx = Fixture::new("custom");
        let multi = fx.torrent("pack", &[("x.bin", 10), ("y.bin", 20)]).await;
        let other = fx.root.join("elsewhere");
        let s = fx.session().await;
        let added = s
            .add(multi.to_str().unwrap(), Some(other.clone()), false)
            .await
            .unwrap();
        assert_eq!(s.output_folder(added.id).unwrap(), other.join("pack"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn organized_adds_are_filed_by_year_and_initial() {
        let fx = Fixture::new("organize");
        let multi = fx
            .torrent("parasite.2019.1080p", &[("x.bin", 10), ("y.bin", 20)])
            .await;
        let single = fx.torrent("one.bin", &[("one.bin", 1000)]).await;
        let other = fx.root.join("elsewhere");
        let s = fx.session().await;

        let a = s.add(multi.to_str().unwrap(), None, true).await.unwrap();
        assert_eq!(
            s.output_folder(a.id).unwrap(),
            fx.downloads().join("2019/P/parasite")
        );
        let b = s
            .add(single.to_str().unwrap(), Some(other.clone()), true)
            .await
            .unwrap();
        assert_eq!(
            s.output_folder(b.id).unwrap(),
            other.join("Unknown Year/O/one")
        );
    }

    #[test]
    fn shelf_picks_year_initial_and_title() {
        let shelf = |n, file| shelf(n, file).to_string_lossy().into_owned();
        assert_eq!(
            shelf("Parasite.2019.1080p.BluRay.x264", false),
            "2019/P/Parasite"
        );
        assert_eq!(
            shelf("Blade Runner 2049 (2017) 2160p", false),
            "2017/B/Blade Runner 2049"
        );
        assert_eq!(
            shelf("2001.A.Space.Odyssey.1968.mkv", true),
            "1968/#/2001 A Space Odyssey"
        );
        assert_eq!(shelf("1917.1080p.WEBRip", false), "1917/#/1917");
        assert_eq!(
            shelf("[grp] élan_vital 1080p", false),
            "Unknown Year/É/élan vital"
        );
        assert_eq!(
            shelf("(500) Days of Summer (2009)", false),
            "2009/#/(500) Days of Summer"
        );
        assert_eq!(shelf("Mr.Nobody", false), "Unknown Year/M/Mr Nobody");
        assert_eq!(shelf("clip.mkv", true), "Unknown Year/C/clip");
        assert_eq!(shelf("a/b:c", false), "Unknown Year/A/a b c");
        assert_eq!(shelf("", false), "Unknown Year/U/Unknown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_urls_and_non_torrent_paths() {
        let fx = Fixture::new("paths");
        let t = fx.torrent("a.bin", &[("a.bin", 1000)]).await;
        let s = fx.session().await;
        let url = url::Url::from_file_path(&t).unwrap();
        assert!(s.add(url.as_str(), None, false).await.is_ok());

        let not_torrent = fx.root.join("notes.txt");
        std::fs::write(&not_torrent, "hello").unwrap();
        assert!(s
            .add(not_torrent.to_str().unwrap(), None, false)
            .await
            .is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_restores_paused_state_and_file_selection() {
        let fx = Fixture::new("restore");
        let multi = fx.torrent("pack", &[("x.bin", 10), ("y.bin", 20)]).await;
        let id = {
            let s = fx.session().await;
            let id = s
                .add(multi.to_str().unwrap(), None, false)
                .await
                .unwrap()
                .id;
            wait_for_state(&s, id, TorrentState::Live).await;
            s.set_only_files(id, vec![1]).await.unwrap();
            s.pause(id).await.unwrap();
            s.shutdown().await;
            id
        };
        let s = fx.session().await;
        wait_for_state(&s, id, TorrentState::Paused).await;
        let selected: Vec<_> = s.files(id).unwrap().iter().map(|f| f.selected).collect();
        assert_eq!(selected, vec![false, true]);

        let next = fx.torrent("later.bin", &[("later.bin", 5)]).await;
        let added = s.add(next.to_str().unwrap(), None, false).await.unwrap();
        assert!(added.id > id);
    }

    async fn http(port: u16, method: &str, path: &str, body: &str) -> (String, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response).into_owned();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        (head.to_string(), body.to_string())
    }

    /// A session holding one fully "downloaded" media file.
    async fn session_with_media(fx: &Fixture, name: &str) -> (NeoTorrentSession, u64) {
        let t = fx.torrent(name, &[(name, 5000)]).await;
        std::fs::copy(fx.root.join("src").join(name), fx.downloads().join(name)).unwrap();
        let s = fx.session().await;
        let id = s.add(t.to_str().unwrap(), None, false).await.unwrap().id;
        for _ in 0..100 {
            if snapshot(&s.handle(id).unwrap()).is_finished {
                return (s, id);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("torrent never finished checking");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shared_library_is_browsable_over_dlna() {
        let fx = Fixture::new("dlna-share");
        let (s, id) = session_with_media(&fx, "clip.mkv").await;
        let port = s
            .set_sharing(Some("Test Mac".into()), Vec::new())
            .await
            .unwrap();

        let (head, body) = http(port, "GET", "/dlna/device.xml", "").await;
        assert!(head.starts_with("HTTP/1.1 200"));
        assert!(body.contains("<friendlyName>Test Mac</friendlyName>"));
        assert!(body.contains("urn:schemas-upnp-org:device:MediaServer:1"));
        // The identity survives being switched off and on.
        let uuid = std::fs::read_to_string(fx.state().join("dlna-uuid")).unwrap();
        assert!(body.contains(&format!("<UDN>uuid:{uuid}</UDN>")));

        let browse = "<s:Envelope><s:Body><u:Browse><ObjectID>0</ObjectID>\
            <BrowseFlag>BrowseDirectChildren</BrowseFlag><StartingIndex>0</StartingIndex>\
            <RequestedCount>0</RequestedCount></u:Browse></s:Body></s:Envelope>";
        let (head, body) = http(port, "POST", "/dlna/control/cds", browse).await;
        assert!(head.starts_with("HTTP/1.1 200"));
        assert!(body.contains("<TotalMatches>1</TotalMatches>"));
        assert!(body.contains("clip.mkv"));
        let url = format!("http://127.0.0.1:{port}/library/{id}-0/file/media.mkv");
        assert!(body.contains(&url));
        assert!(body.contains("http-get:*:video/x-matroska:"));

        let (head, body) = http(port, "GET", &format!("/library/{id}-0/file/media.mkv"), "").await;
        assert!(head.starts_with("HTTP/1.1 200"));
        assert_eq!(body.len(), 5000);
        let (head, body) = http(port, "GET", "/", "").await;
        assert!(head.starts_with("HTTP/1.1 200") && body.contains("clip.mkv"));
        let (head, _) = http(port, "SUBSCRIBE", "/dlna/event/cds", "").await;
        assert!(head.starts_with("HTTP/1.1 200") && head.to_lowercase().contains("sid: uuid:"));

        s.set_sharing(None, Vec::new()).await.unwrap();
        for path in [
            "/dlna/device.xml",
            "/",
            &format!("/library/{id}-0/file/media.mkv"),
        ] {
            let (head, _) = http(port, "GET", path, "").await;
            assert!(head.starts_with("HTTP/1.1 404"), "{path} still served");
        }
        s.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn casting_drives_a_dlna_renderer() {
        use axum::routing::{get, post};
        use std::sync::Mutex;

        // A renderer that records what it's told and reports a fixed position.
        let actions: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = actions.clone();
        let app = axum::Router::new()
            .route(
                "/desc.xml",
                get(|| async {
                    "<root><device><friendlyName>Fake TV</friendlyName><serviceList><service>\
                     <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>\
                     <controlURL>/control</controlURL></service></serviceList></device></root>"
                }),
            )
            .route(
                "/control",
                post(move |body: String| async move {
                    let action = body.split("<u:").nth(1).unwrap_or_default();
                    let name = action.split(' ').next().unwrap_or_default().to_string();
                    let uri = body.split("<CurrentURI>").nth(1);
                    let uri = uri.and_then(|u| u.split('<').next()).unwrap_or_default();
                    let target = body.split("<Target>").nth(1);
                    let target = target.and_then(|t| t.split('<').next()).unwrap_or_default();
                    log.lock()
                        .unwrap()
                        .push(format!("{name} {uri}{target}").trim().to_string());
                    "<s:Envelope><s:Body><u:R><CurrentTransportState>PAUSED_PLAYBACK\
                     </CurrentTransportState><RelTime>0:01:05</RelTime>\
                     <TrackDuration>1:00:00</TrackDuration></u:R></s:Body></s:Envelope>"
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let renderer = format!("http://{}/desc.xml", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let fx = Fixture::new("dlna-cast");
        let (s, id) = session_with_media(&fx, "clip.mkv").await;
        let token = s.cast(id, 0, Vec::new(), &renderer).await.unwrap();

        // The renderer was handed a URL it can actually fetch.
        let sent = actions.lock().unwrap().clone();
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert_eq!((sent[0].as_str(), sent[2].as_str()), ("Stop", "Play"));
        let uri = sent[1].strip_prefix("SetAVTransportURI ").unwrap();
        assert!(uri.ends_with(&format!("/{token}/file/media.mkv")), "{uri}");
        let port: u16 = uri
            .rsplit(':')
            .next()
            .unwrap()
            .split('/')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let path = format!("/{token}/file/media.mkv");
        let (head, body) = http(port, "GET", &path, "").await;
        assert!(head.starts_with("HTTP/1.1 200") && body.len() == 5000);
        assert!(
            head.contains("contentfeatures.dlna.org") || head.contains("contentFeatures.dlna.org")
        );

        let status = s.cast_status(&token).await.unwrap();
        assert_eq!(status.state, media::TransportState::Paused);
        assert_eq!((status.position, status.duration), (65.0, 3600.0));
        s.cast_command(&token, CastCommand::Seek(754.0))
            .await
            .unwrap();
        s.cast_command(&token, CastCommand::Pause).await.unwrap();
        s.stop_cast(&token).await;
        let sent = actions.lock().unwrap().clone();
        let tail: Vec<&str> = sent
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(String::as_str)
            .collect();
        assert_eq!(tail, ["Seek 0:12:34", "Pause", "Stop"]);

        let (head, _) = http(port, "GET", &path, "").await;
        assert!(head.starts_with("HTTP/1.1 404"));
        assert!(s.cast_status(&token).await.is_err());
        assert!(s
            .cast(id, 0, Vec::new(), "http://127.0.0.1:1/none.xml")
            .await
            .is_err());
        s.shutdown().await;
    }

    #[test]
    fn corrupt_session_file_is_moved_aside() {
        let fx = Fixture::new("corrupt");
        std::fs::create_dir_all(fx.state()).unwrap();
        std::fs::write(fx.state().join("session.json"), "{not json").unwrap();
        quarantine_corrupt_session_file(&fx.state());
        assert!(!fx.state().join("session.json").exists());
        assert!(fx.state().join("session.json.corrupt").exists());
    }
}
