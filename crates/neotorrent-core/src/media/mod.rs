//! In-app playback: serves a torrent's media file in a form AVPlayer and
//! AirPlay receivers accept, converting it with ffmpeg when they wouldn't
//! take it as is.

mod dms;
mod fmp4;
mod hls;
mod mkv;
pub mod plan;
pub mod probe;
mod renderer;
mod server;
mod ssdp;
mod upnp;

use std::path::{Path, PathBuf};
use std::time::Duration;

use librqbit::api::{Api, TorrentIdOrHash};

pub use plan::Level;
use probe::Tools;
pub use renderer::{Status as CastStatus, TransportState};
pub use server::{FileSource, LibraryItem, LibraryItems, MediaServer};
use server::{Stream, Transcode};

/// Reading the index of a file that's still downloading waits on its pieces.
const INDEX_TIMEOUT: Duration = Duration::from_secs(45);

/// A file of a torrent, to be played.
pub struct Source {
    pub api: Api,
    pub torrent: usize,
    pub file: usize,
    pub name: String,
    /// The file on disk, if it's completely downloaded.
    pub local: Option<PathBuf>,
    /// librqbit's loopback URL for the file; reads block on missing pieces.
    pub stream_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackKind {
    /// The file itself.
    Direct,
    /// Repackaged as HLS; nothing re-encoded.
    Remux,
    /// Video and/or audio re-encoded.
    Transcode,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Playback {
    /// Identifies the stream for `MediaServer::unpublish`.
    pub token: String,
    pub url: String,
    pub kind: PlaybackKind,
}

fn extension(name: &str) -> String {
    Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn mime_for(ext: &str) -> &'static str {
    match ext {
        "mov" | "qt" => "video/quicktime",
        "mkv" | "mk3d" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" | "divx" | "xvid" => "video/x-msvideo",
        "ts" | "m2ts" | "mts" | "tp" | "trp" => "video/mp2t",
        "mpg" | "mpeg" | "mpe" | "m2v" | "vob" => "video/mpeg",
        "wmv" | "asf" => "video/x-ms-wmv",
        "flv" | "f4v" => "video/x-flv",
        "3gp" | "3g2" => "video/3gpp",
        "ogv" | "ogm" => "video/ogg",
        "mp3" | "mp2" => "audio/mpeg",
        "m4a" | "m4b" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "aiff" | "aif" => "audio/aiff",
        "caf" => "audio/x-caf",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "mka" => "audio/x-matroska",
        "wma" => "audio/x-ms-wma",
        "ac3" | "eac3" => "audio/ac3",
        _ => "video/mp4",
    }
}

const AUDIO_EXTENSIONS: [&str; 22] = [
    "mp3", "m4a", "aac", "ogg", "flac", "wav", "opus", "oga", "mka", "wma", "aiff", "aif", "ac3",
    "eac3", "dts", "ape", "wv", "tta", "amr", "m4b", "mp2", "caf",
];

const VIDEO_EXTENSIONS: [&str; 36] = [
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg", "ts", "3gp", "m2ts",
    "mts", "m2v", "mpe", "vob", "ogv", "ogm", "rm", "rmvb", "asf", "divx", "xvid", "f4v", "mxf",
    "3g2", "wtv", "dv", "mk3d", "qt", "tp", "trp", "nut", "y4m", "amv",
];

/// Whether a file with this (lowercase) extension is media, and audio-only.
/// `None` for anything else.
pub fn media_kind(ext: &str) -> Option<bool> {
    if AUDIO_EXTENSIONS.contains(&ext) {
        Some(true)
    } else {
        VIDEO_EXTENSIONS.contains(&ext).then_some(false)
    }
}

/// A DLNA renderer on the local network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastTarget {
    pub name: String,
    /// Pass to `MediaServer::cast`.
    pub location: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CastCommand {
    Play,
    Pause,
    /// Seconds from the start.
    Seek(f64),
}

const NO_FFMPEG: &str = "This file needs converting to play, which requires ffmpeg. \
    Install it with “brew install ffmpeg”, or pick another player in Settings.";

impl MediaServer {
    /// Publish `source` in the lightest form that plays, at least `level`.
    pub async fn open(
        &self,
        source: Source,
        tool_dirs: &[PathBuf],
        level: Level,
    ) -> Result<Playback, String> {
        let ext = extension(&source.name);
        let file_source = match &source.local {
            Some(path) => FileSource::Disk(path.clone()),
            None => FileSource::Torrent {
                api: source.api.clone(),
                torrent: source.torrent,
                file: source.file,
            },
        };
        let direct = |file_source: FileSource| {
            let stream = Stream::File {
                source: file_source,
                mime: mime_for(&ext),
            };
            let published = self.publish(stream).map_err(|e| e.to_string())?;
            // A fixed name: players only look at the extension.
            let name = if ext.is_empty() { "mp4" } else { ext.as_str() };
            Ok(Playback {
                token: published.token,
                url: format!("{}/file/media.{name}", published.url),
                kind: PlaybackKind::Direct,
            })
        };

        let guess_direct = level == Level::Auto && plan::natively_playable_extension(&ext);
        let Some(tools) = probe::locate_tools(tool_dirs).await else {
            return if guess_direct {
                direct(file_source)
            } else {
                Err(NO_FFMPEG.into())
            };
        };
        let input = match &source.local {
            Some(path) => path.to_string_lossy().into_owned(),
            None => source.stream_url.clone(),
        };
        let info = match probe::probe(&tools.ffprobe, &input).await {
            Ok(info) => info,
            Err(_) if guess_direct => return direct(file_source),
            Err(e) => return Err(e),
        };
        if level == Level::Auto && plan::can_play_directly(&info) {
            return direct(file_source);
        }
        let duration = info
            .duration
            .ok_or("can't tell how long this file is, so it can't be streamed")?;

        let mut plan = plan::hls_plan(&info, &tools.encoders, level, true)?;
        let mut boundaries = None;
        if plan.copies_video() {
            boundaries = self
                .keyframes(&source, &info, &tools)
                .await
                .and_then(|keyframes| hls::keyframe_boundaries(&keyframes, duration));
            if boundaries.is_none() {
                // Without knowing where the keyframes are, copied video
                // can't be cut into segments ahead of time.
                plan = plan::hls_plan(&info, &tools.encoders, level, false)?;
            }
        }
        let boundaries = boundaries.unwrap_or_else(|| hls::grid_boundaries(duration));
        let kind = if plan.is_remux() {
            PlaybackKind::Remux
        } else {
            PlaybackKind::Transcode
        };
        tracing::info!(file = %source.name, ?plan, "starting hls playback");
        let session = hls::HlsSession::new(tools.ffmpeg.clone(), boundaries, move |start| {
            plan::ffmpeg_args(&plan, &input, start)
        });
        let published = self
            .publish(Stream::Hls(session))
            .map_err(|e| e.to_string())?;
        Ok(Playback {
            token: published.token,
            url: format!("{}/hls/index.m3u8", published.url),
            kind,
        })
    }

    /// DLNA renderers on the local network that answer within `wait`.
    pub async fn cast_targets(&self, wait: Duration) -> Vec<CastTarget> {
        renderer::discover(&self.client, server::lan_address(), wait)
            .await
            .into_iter()
            .map(|r| CastTarget {
                name: r.name,
                location: r.location,
            })
            .collect()
    }

    /// Play `source` on the renderer at `location`: as is if the renderer
    /// takes it, else converted to a transport stream. Returns the token to
    /// control the cast with.
    pub async fn cast(
        &self,
        source: Source,
        tool_dirs: &[PathBuf],
        location: &str,
    ) -> Result<String, String> {
        let renderer = renderer::describe(&self.client, location).await?;
        let ext = extension(&source.name);
        let title = Path::new(&source.name)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let audio = media_kind(&ext) == Some(true);
        let (file_source, input) = match &source.local {
            Some(path) => (
                FileSource::Disk(path.clone()),
                path.to_string_lossy().into_owned(),
            ),
            None => (
                FileSource::Torrent {
                    api: source.api.clone(),
                    torrent: source.torrent,
                    file: source.file,
                },
                source.stream_url.clone(),
            ),
        };

        // Work out a converted rendition if ffmpeg is around to make one.
        let mut transcode = None;
        let mut prefer_file = true;
        if let Some(tools) = probe::locate_tools(tool_dirs).await {
            if let Ok(info) = probe::probe(&tools.ffprobe, &input).await {
                prefer_file = plan::dlna_friendly(&info);
                if info.video.is_some() {
                    if let Ok(plan) = plan::ts_plan(&info, &tools.encoders) {
                        transcode = Some(Transcode {
                            ffmpeg: tools.ffmpeg,
                            plan,
                            input,
                            duration: info.duration,
                        });
                    }
                }
            }
        }
        let file = (
            Stream::File {
                source: file_source,
                mime: mime_for(&ext),
            },
            format!("file/media.{}", if ext.is_empty() { "bin" } else { &ext }),
            mime_for(&ext),
            dms::FILE_FEATURES,
        );
        let converted = transcode.map(|t| {
            (
                Stream::Ts(t),
                "ts/media.ts".to_string(),
                dms::TRANSCODE_MIME,
                dms::TRANSCODE_FEATURES,
            )
        });
        let mut attempts = vec![file];
        if let Some(converted) = converted {
            attempts.insert(usize::from(prefer_file), converted);
        }

        let mut failure = String::new();
        for (stream, path, mime, features) in attempts {
            let published = self.publish(stream).map_err(|e| e.to_string())?;
            let url = format!("{}/{path}", published.lan_url);
            let media = renderer::Media {
                url: &url,
                title: &title,
                mime,
                audio,
                features,
            };
            match renderer.play_media(&self.client, &media).await {
                Ok(()) => {
                    self.casts()
                        .insert(published.token.clone(), renderer.clone());
                    return Ok(published.token);
                }
                Err(e) => {
                    self.unpublish(&published.token);
                    if failure.is_empty() {
                        failure = e;
                    }
                }
            }
        }
        Err(failure)
    }

    fn casts(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, renderer::Renderer>> {
        self.casts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cast_renderer(&self, token: &str) -> Result<renderer::Renderer, String> {
        self.casts()
            .get(token)
            .cloned()
            .ok_or_else(|| "not playing on a device".to_string())
    }

    pub async fn cast_command(&self, token: &str, command: CastCommand) -> Result<(), String> {
        let renderer = self.cast_renderer(token)?;
        match command {
            CastCommand::Play => renderer.play(&self.client).await,
            CastCommand::Pause => renderer.pause(&self.client).await,
            CastCommand::Seek(seconds) => renderer.seek(&self.client, seconds).await,
        }
    }

    pub async fn cast_status(&self, token: &str) -> Result<CastStatus, String> {
        self.cast_renderer(token)?.status(&self.client).await
    }

    /// Stop the renderer and stop serving it.
    pub async fn stop_cast(&self, token: &str) {
        let renderer = self.casts().remove(token);
        if let Some(renderer) = renderer {
            let _ = renderer.stop(&self.client).await;
        }
        self.unpublish(token);
    }

    /// Offer `items` to the local network as a DLNA media server named
    /// `name`, or stop doing so. `state_dir` keeps the server's identity.
    pub async fn set_sharing(
        &self,
        sharing: Option<(String, LibraryItems)>,
        state_dir: &Path,
        tool_dirs: &[PathBuf],
    ) -> Result<(), String> {
        let Some((name, items)) = sharing else {
            if let Some(uuid) = self.unshare() {
                ssdp::withdraw(&uuid, server::lan_address()).await;
            }
            return Ok(());
        };
        let id_file = state_dir.join("dlna-uuid");
        let uuid = match std::fs::read_to_string(&id_file) {
            Ok(saved) if saved.trim().len() == 36 => saved.trim().to_string(),
            _ => {
                let fresh = server::random_uuid().map_err(|e| e.to_string())?;
                let _ = std::fs::write(&id_file, &fresh);
                fresh
            }
        };
        let tools = probe::locate_tools(tool_dirs).await;
        self.share(uuid, name, items, tools);
        Ok(())
    }

    /// Video keyframe times relative to the start of the file's timeline.
    async fn keyframes(
        &self,
        source: &Source,
        info: &probe::MediaInfo,
        tools: &Tools,
    ) -> Option<Vec<f64>> {
        let times = if info.container_is("matroska") {
            let read = async {
                match &source.local {
                    Some(path) => {
                        let file = tokio::fs::File::open(path).await.ok()?;
                        mkv::keyframes(&mut tokio::io::BufReader::new(file)).await
                    }
                    None => {
                        let id = TorrentIdOrHash::Id(source.torrent);
                        let mut stream = source.api.api_stream(id, source.file).ok()?;
                        mkv::keyframes(&mut stream).await
                    }
                }
            };
            tokio::time::timeout(INDEX_TIMEOUT, read).await.ok()??
        } else {
            // Other containers have no index we can read cheaply; scanning
            // only works for a file that's all there.
            let index = info.video.as_ref()?.index;
            probe::scan_keyframes(&tools.ffprobe, source.local.as_deref()?, index).await?
        };
        Some(
            times
                .into_iter()
                .map(|t| (t - info.start_time).max(0.0))
                .collect(),
        )
    }
}
