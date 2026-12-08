//! Finds ffmpeg/ffprobe and asks ffprobe what a file contains.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

/// Reading the header of a file that's still downloading waits on its pieces.
const PROBE_TIMEOUT: Duration = Duration::from_secs(90);
const KEYFRAME_SCAN_TIMEOUT: Duration = Duration::from_secs(20);

const TOOL_DIRS: [&str; 3] = ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Encoders {
    pub h264_videotoolbox: bool,
    pub hevc_videotoolbox: bool,
    pub libx264: bool,
    pub aac_at: bool,
}

#[derive(Debug, Clone)]
pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub encoders: Encoders,
}

fn find(name: &str, extra_dirs: &[PathBuf]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    extra_dirs
        .iter()
        .cloned()
        .chain(TOOL_DIRS.iter().map(PathBuf::from))
        .chain(std::env::split_paths(&path))
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Look for ffmpeg and ffprobe in `extra_dirs`, the usual package-manager
/// locations, then `PATH`.
pub async fn locate_tools(extra_dirs: &[PathBuf]) -> Option<Tools> {
    let ffmpeg = find("ffmpeg", extra_dirs)?;
    let ffprobe = find("ffprobe", extra_dirs)?;
    let listing = Command::new(&ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let listing = String::from_utf8_lossy(&listing.stdout);
    let has = |name: &str| {
        listing
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(name))
    };
    Some(Tools {
        encoders: Encoders {
            h264_videotoolbox: has("h264_videotoolbox"),
            hevc_videotoolbox: has("hevc_videotoolbox"),
            libx264: has("libx264"),
            aac_at: has("aac_at"),
        },
        ffmpeg,
        ffprobe,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub index: u32,
    pub codec: String,
    pub profile: String,
    pub pix_fmt: String,
    /// Sample entry four-character code, e.g. `hvc1`.
    pub tag: String,
    pub width: u32,
    pub height: u32,
    /// Pixel aspect ratio.
    pub sar: (u32, u32),
    pub interlaced: bool,
    /// Display rotation in degrees.
    pub rotation: i32,
    pub transfer: String,
}

impl VideoInfo {
    pub fn is_hdr(&self) -> bool {
        matches!(self.transfer.as_str(), "smpte2084" | "arib-std-b67")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioInfo {
    pub index: u32,
    pub codec: String,
    pub profile: String,
    pub channels: u32,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MediaInfo {
    /// ffprobe's `format_name`, a comma-separated list of aliases.
    pub container: String,
    pub duration: Option<f64>,
    pub start_time: f64,
    pub video: Option<VideoInfo>,
    pub audio: Option<AudioInfo>,
}

impl MediaInfo {
    pub fn container_is(&self, name: &str) -> bool {
        self.container.split(',').any(|c| c == name)
    }
}

fn text(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.to_lowercase(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn number(v: &Value, key: &str) -> Option<f64> {
    match v.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
    .filter(|n: &f64| n.is_finite())
}

fn ratio(v: &Value, key: &str) -> Option<(u32, u32)> {
    let text = text(v, key);
    let (num, den) = text.split_once(':')?;
    let (num, den) = (num.parse().ok()?, den.parse().ok()?);
    (num > 0 && den > 0).then_some((num, den))
}

/// Interpret `ffprobe -print_format json -show_format -show_streams` output.
pub fn parse(json: &str) -> Option<MediaInfo> {
    let root: Value = serde_json::from_str(json).ok()?;
    let format = root.get("format")?;
    let streams = root.get("streams")?.as_array()?;
    let disposition =
        |s: &Value, key: &str| s.get("disposition").and_then(|d| number(d, key)) == Some(1.0);
    let of_type = |kind: &'static str| {
        streams
            .iter()
            .filter(move |s| text(s, "codec_type") == kind && !text(s, "codec_name").is_empty())
    };

    // Cover art is exposed as a video stream.
    let video = of_type("video")
        .find(|s| !disposition(s, "attached_pic") && !disposition(s, "timed_thumbnails"))
        .map(|s| {
            let rotation = s
                .get("side_data_list")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find_map(|d| number(d, "rotation"))
                .unwrap_or(0.0);
            VideoInfo {
                index: number(s, "index").unwrap_or(0.0) as u32,
                codec: text(s, "codec_name"),
                profile: text(s, "profile"),
                pix_fmt: text(s, "pix_fmt"),
                tag: text(s, "codec_tag_string"),
                width: number(s, "width").unwrap_or(0.0) as u32,
                height: number(s, "height").unwrap_or(0.0) as u32,
                sar: ratio(s, "sample_aspect_ratio").unwrap_or((1, 1)),
                interlaced: matches!(text(s, "field_order").as_str(), "tt" | "bb" | "tb" | "bt"),
                rotation: rotation as i32,
                transfer: text(s, "color_transfer"),
            }
        });
    let audio = of_type("audio")
        .find(|s| disposition(s, "default"))
        .or_else(|| of_type("audio").next())
        .map(|s| AudioInfo {
            index: number(s, "index").unwrap_or(0.0) as u32,
            codec: text(s, "codec_name"),
            profile: text(s, "profile"),
            channels: number(s, "channels").unwrap_or(2.0) as u32,
            sample_rate: number(s, "sample_rate").unwrap_or(48000.0) as u32,
        });
    if video.is_none() && audio.is_none() {
        return None;
    }
    Some(MediaInfo {
        container: text(format, "format_name"),
        duration: number(format, "duration").filter(|d| *d > 0.0),
        start_time: number(format, "start_time").unwrap_or(0.0),
        video,
        audio,
    })
}

/// Describe `input` (a path or URL).
pub async fn probe(ffprobe: &Path, input: &str) -> Result<MediaInfo, String> {
    let run = Command::new(ffprobe)
        .args(["-v", "error", "-print_format", "json"])
        .args(["-show_format", "-show_streams"])
        .arg(input)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(PROBE_TIMEOUT, run)
        .await
        .map_err(|_| "timed out reading the file".to_string())?
        .map_err(|e| format!("couldn't run ffprobe: {e}"))?;
    parse(&String::from_utf8_lossy(&output.stdout)).ok_or_else(|| {
        let detail = String::from_utf8_lossy(&output.stderr);
        match detail.lines().last() {
            Some(line) => format!("not a playable media file ({})", line.trim()),
            None => "not a playable media file".to_string(),
        }
    })
}

/// Keyframe timestamps (seconds, ascending) of stream `index`, by reading
/// every packet. Only sensible for local files; gives up after a while.
pub async fn scan_keyframes(ffprobe: &Path, path: &Path, index: u32) -> Option<Vec<f64>> {
    let run = Command::new(ffprobe)
        .args(["-v", "error", "-select_streams"])
        .arg(index.to_string())
        .args(["-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(KEYFRAME_SCAN_TIMEOUT, run)
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let times = parse_keyframes(&String::from_utf8_lossy(&output.stdout));
    (!times.is_empty()).then_some(times)
}

fn parse_keyframes(csv: &str) -> Vec<f64> {
    let mut times: Vec<f64> = csv
        .lines()
        .filter_map(|line| {
            let (time, flags) = line.split_once(',')?;
            flags.starts_with('K').then(|| time.parse().ok()).flatten()
        })
        .collect();
    times.sort_by(f64::total_cmp);
    times.dedup();
    times
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_streams_and_skips_cover_art() {
        let json = r#"{
            "streams": [
                {"index": 0, "codec_name": "mjpeg", "codec_type": "video",
                 "disposition": {"attached_pic": 1}},
                {"index": 1, "codec_name": "hevc", "codec_type": "video", "profile": "Main 10",
                 "codec_tag_string": "hev1", "pix_fmt": "yuv420p10le", "width": 3840,
                 "height": 2160, "sample_aspect_ratio": "1:1", "field_order": "progressive",
                 "color_transfer": "smpte2084",
                 "side_data_list": [{"side_data_type": "Display Matrix", "rotation": -90}]},
                {"index": 2, "codec_name": "aac", "codec_type": "audio", "channels": 2,
                 "sample_rate": "44100", "disposition": {"default": 0}},
                {"index": 3, "codec_name": "dts", "codec_type": "audio", "profile": "DTS-HD MA",
                 "channels": 6, "sample_rate": "48000", "disposition": {"default": 1}},
                {"index": 4, "codec_name": "subrip", "codec_type": "subtitle"}
            ],
            "format": {"format_name": "matroska,webm", "duration": "5400.5", "start_time": "0.007"}
        }"#;
        let info = parse(json).unwrap();
        assert!(info.container_is("matroska"));
        assert_eq!(info.duration, Some(5400.5));
        assert_eq!(info.start_time, 0.007);
        let video = info.video.unwrap();
        assert_eq!((video.index, video.codec.as_str()), (1, "hevc"));
        assert_eq!(
            (video.width, video.height, video.rotation),
            (3840, 2160, -90)
        );
        assert!(video.is_hdr() && !video.interlaced);
        let audio = info.audio.unwrap();
        assert_eq!(
            (audio.index, audio.codec.as_str(), audio.channels),
            (3, "dts", 6)
        );
    }

    #[test]
    fn rejects_files_without_media() {
        assert_eq!(parse(r#"{"streams": [], "format": {}}"#), None);
        assert_eq!(parse("{}"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn keyframes_are_sorted_and_filtered() {
        let csv = "4.000000,K__\n0.000000,K__\n1.000000,___\nN/A,K__\n4.000000,K__\n";
        assert_eq!(parse_keyframes(csv), vec![0.0, 4.0]);
    }
}
