//! Decides how a file reaches the player: as is, repackaged, or re-encoded.
//!
//! The target is what AVPlayer and AirPlay receivers accept: H.264 or HEVC
//! video with AAC, AC-3 or E-AC-3 audio, in MP4 or fragmented-MP4 HLS.

use super::probe::{AudioInfo, Encoders, MediaInfo, VideoInfo};

/// Seconds between forced keyframes when encoding; segments are cut on them.
const KEYFRAME_INTERVAL: u32 = 2;
/// Seconds past a keyframe to seek to when stream-copying from it.
const COPY_SEEK_NUDGE: f64 = 0.2;

/// The least processing the caller will accept. The player escalates when a
/// lighter option turned out not to play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Whatever the file needs.
    Auto,
    /// Repackage as HLS even if the file looks playable as is.
    Remux,
    /// Re-encode both video and audio.
    Transcode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoder {
    H264VideoToolbox,
    HevcVideoToolbox,
    Libx264,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPlan {
    Copy {
        index: u32,
        hevc: bool,
    },
    Encode {
        index: u32,
        encoder: VideoEncoder,
        /// Output size in square pixels; `None` keeps the source size.
        size: Option<(u32, u32)>,
        bitrate_kbps: u32,
        deinterlace: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPlan {
    Copy {
        index: u32,
    },
    Encode {
        index: u32,
        encoder: &'static str,
        channels: u32,
        sample_rate: u32,
        bitrate_kbps: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsPlan {
    pub video: Option<VideoPlan>,
    pub audio: Option<AudioPlan>,
}

impl HlsPlan {
    pub fn copies_video(&self) -> bool {
        matches!(self.video, Some(VideoPlan::Copy { .. }))
    }

    /// Nothing is re-encoded.
    pub fn is_remux(&self) -> bool {
        !matches!(self.video, Some(VideoPlan::Encode { .. }))
            && !matches!(self.audio, Some(AudioPlan::Encode { .. }))
    }
}

/// Extensions AVPlayer usually opens without help. Only consulted when
/// ffprobe isn't available to look inside the file.
pub fn natively_playable_extension(ext: &str) -> bool {
    matches!(
        ext.to_lowercase().as_str(),
        "mp4" | "m4v" | "mov" | "mp3" | "m4a" | "wav" | "flac" | "aiff" | "aif" | "aac" | "caf"
    )
}

fn video_codec_ok(v: &VideoInfo) -> bool {
    match v.codec.as_str() {
        "h264" => matches!(v.pix_fmt.as_str(), "yuv420p" | "yuvj420p"),
        "hevc" => matches!(v.pix_fmt.as_str(), "yuv420p" | "yuv420p10le"),
        _ => false,
    }
}

fn audio_codec_ok(a: &AudioInfo) -> bool {
    matches!(a.codec.as_str(), "aac" | "ac3" | "eac3")
}

/// The file can be handed to the player untouched.
pub fn can_play_directly(info: &MediaInfo) -> bool {
    if info.container_is("mp4") || info.container_is("mov") {
        let video_ok = info.video.as_ref().is_none_or(|v| {
            // AVPlayer only decodes HEVC tagged `hvc1`.
            video_codec_ok(v) && (v.codec != "hevc" || v.tag == "hvc1")
        });
        let audio_ok = info
            .audio
            .as_ref()
            .is_none_or(|a| audio_codec_ok(a) || matches!(a.codec.as_str(), "alac" | "mp3"));
        return video_ok && audio_ok;
    }
    info.video.is_none()
        && ["mp3", "wav", "flac", "aiff", "caf"]
            .iter()
            .any(|c| info.container_is(c))
}

/// Containers ffmpeg can stream-copy video out of with usable timestamps.
fn copy_safe_container(info: &MediaInfo) -> bool {
    ["matroska", "mp4", "mov", "mpegts", "flv"]
        .iter()
        .any(|c| info.container_is(c))
}

fn even(n: f64) -> u32 {
    ((n / 2.0).round() as u32 * 2).max(2)
}

fn encode_video(v: &VideoInfo, encoders: &Encoders) -> Result<VideoPlan, String> {
    // HDR only survives in 10-bit HEVC; everything else becomes 8-bit H.264,
    // which every AirPlay receiver decodes.
    let (encoder, max) = if v.is_hdr() && encoders.hevc_videotoolbox {
        (VideoEncoder::HevcVideoToolbox, (3840.0, 2160.0))
    } else if encoders.h264_videotoolbox {
        (VideoEncoder::H264VideoToolbox, (1920.0, 1080.0))
    } else if encoders.libx264 {
        (VideoEncoder::Libx264, (1920.0, 1080.0))
    } else {
        return Err("this ffmpeg build has no H.264 encoder".into());
    };
    let size = (v.width > 0 && v.height > 0).then(|| {
        let mut w = v.width as f64 * v.sar.0 as f64 / v.sar.1 as f64;
        let mut h = v.height as f64;
        // ffmpeg applies the rotation before our filters run.
        if v.rotation.rem_euclid(180) == 90 {
            std::mem::swap(&mut w, &mut h);
        }
        let scale = (max.0 / w).min(max.1 / h).min(1.0);
        (even(w * scale), even(h * scale))
    });
    let pixels = size.map_or(1920 * 1080, |(w, h)| w * h);
    let bitrate_kbps = match encoder {
        VideoEncoder::HevcVideoToolbox if pixels > 1920 * 1080 => 20_000,
        VideoEncoder::HevcVideoToolbox => 8_000,
        _ if pixels > 1280 * 720 => 10_000,
        _ if pixels > 854 * 480 => 5_000,
        _ => 2_500,
    };
    Ok(VideoPlan::Encode {
        index: v.index,
        encoder,
        size,
        bitrate_kbps,
        deinterlace: v.interlaced,
    })
}

fn encode_audio(a: &AudioInfo, encoders: &Encoders) -> AudioPlan {
    let channels = match a.channels {
        0 | 2 => 2,
        1 => 1,
        n if n >= 6 => 6,
        _ => 2,
    };
    AudioPlan::Encode {
        index: a.index,
        encoder: if encoders.aac_at { "aac_at" } else { "aac" },
        channels,
        sample_rate: if a.sample_rate == 44100 { 44100 } else { 48000 },
        bitrate_kbps: match channels {
            1 => 96,
            2 => 192,
            _ => 384,
        },
    }
}

/// Plan an HLS stream for `info`. `copy_video` is false when the video must
/// be re-encoded even though its codec would do (no keyframe index).
pub fn hls_plan(
    info: &MediaInfo,
    encoders: &Encoders,
    level: Level,
    copy_video: bool,
) -> Result<HlsPlan, String> {
    let transcode = level == Level::Transcode;
    let video = match &info.video {
        None => None,
        Some(v)
            if copy_video
                && !transcode
                && video_codec_ok(v)
                && !v.interlaced
                && copy_safe_container(info) =>
        {
            Some(VideoPlan::Copy {
                index: v.index,
                hevc: v.codec == "hevc",
            })
        }
        Some(v) => Some(encode_video(v, encoders)?),
    };
    let audio = info.audio.as_ref().map(|a| {
        if audio_codec_ok(a) && !transcode {
            AudioPlan::Copy { index: a.index }
        } else {
            encode_audio(a, encoders)
        }
    });
    Ok(HlsPlan { video, audio })
}

/// What most DLNA renderers (TVs, consoles, receivers) play as is. A guess:
/// renderers differ, so the caller falls back to `ts_plan` if one refuses.
pub fn dlna_friendly(info: &MediaInfo) -> bool {
    let container = ["matroska", "mp4", "mov", "mpegts", "mpeg", "avi"]
        .iter()
        .any(|c| info.container_is(c));
    let video = info
        .video
        .as_ref()
        .is_none_or(|v| video_codec_ok(v) || matches!(v.codec.as_str(), "mpeg2video" | "mpeg4"));
    let audio = info
        .audio
        .as_ref()
        .is_none_or(|a| audio_codec_ok(a) || matches!(a.codec.as_str(), "mp3" | "mp2" | "dts"));
    container && video && audio
}

/// Plan a transport stream for DLNA: H.264 video with AAC, AC-3 or MP3
/// audio, the combination nearly every renderer decodes.
pub fn ts_plan(info: &MediaInfo, encoders: &Encoders) -> Result<HlsPlan, String> {
    let video = match &info.video {
        None => None,
        Some(v)
            if v.codec == "h264"
                && video_codec_ok(v)
                && !v.interlaced
                && copy_safe_container(info) =>
        {
            Some(VideoPlan::Copy {
                index: v.index,
                hevc: false,
            })
        }
        Some(v) => {
            // No HEVC: plenty of renderers can't decode it.
            let sdr = VideoInfo {
                transfer: String::new(),
                ..v.clone()
            };
            Some(encode_video(&sdr, encoders)?)
        }
    };
    let audio = info.audio.as_ref().map(|a| {
        if matches!(a.codec.as_str(), "aac" | "ac3" | "mp3" | "mp2") {
            AudioPlan::Copy { index: a.index }
        } else {
            let channels = if a.channels >= 6 { 6 } else { 2 };
            AudioPlan::Encode {
                index: a.index,
                encoder: "ac3",
                channels,
                sample_rate: 48000,
                bitrate_kbps: if channels == 6 { 640 } else { 192 },
            }
        }
    });
    Ok(HlsPlan { video, audio })
}

/// ffmpeg arguments that write the plan's output from `start` seconds on, as
/// fragmented MP4 on stdout with the source's timestamps.
pub fn ffmpeg_args(plan: &HlsPlan, input: &str, start: f64) -> Vec<String> {
    stream_args(plan, input, start, false)
}

/// ffmpeg arguments that write the plan's output from `start` seconds on, as
/// an MPEG transport stream on stdout: the progressive format DLNA renderers
/// take when they can't play a file as is.
pub fn ts_args(plan: &HlsPlan, input: &str, start: f64) -> Vec<String> {
    stream_args(plan, input, start, true)
}

fn stream_args(plan: &HlsPlan, input: &str, start: f64, transport_stream: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| args.extend(items.iter().map(|s| s.to_string()));

    push(&["-nostdin", "-hide_banner", "-loglevel", "error"]);
    if start > 0.0 {
        // For streams with B-frames ffmpeg seeks slightly early, which would
        // land a copied stream on the keyframe before the one asked for.
        let nudge = if plan.copies_video() {
            COPY_SEEK_NUDGE
        } else {
            0.0
        };
        push(&["-ss", &format!("{:.6}", start + nudge)]);
    }
    if !transport_stream {
        // Keep source timestamps (rebased to zero) so a run started mid-file
        // lines up with the playlist.
        push(&["-copyts", "-start_at_zero"]);
    }
    push(&["-i", input]);
    push(&["-sn", "-dn", "-map_metadata", "-1", "-map_chapters", "-1"]);

    match &plan.video {
        None => push(&["-vn"]),
        Some(VideoPlan::Copy { index, hevc }) => {
            push(&["-map", &format!("0:{index}"), "-c:v", "copy"]);
            if *hevc {
                push(&["-tag:v", "hvc1"]);
            }
        }
        Some(VideoPlan::Encode {
            index,
            encoder,
            size,
            bitrate_kbps,
            deinterlace,
        }) => {
            push(&["-map", &format!("0:{index}")]);
            let mut filters: Vec<String> = Vec::new();
            if *deinterlace {
                filters.push("yadif".into());
            }
            if let Some((w, h)) = size {
                filters.push(format!("scale={w}:{h}"));
                filters.push("setsar=1".into());
            }
            let bitrate = format!("{bitrate_kbps}k");
            match encoder {
                VideoEncoder::H264VideoToolbox => {
                    filters.push("format=yuv420p".into());
                    push(&["-c:v", "h264_videotoolbox", "-profile:v", "high"]);
                    push(&["-allow_sw", "1", "-b:v", &bitrate]);
                }
                VideoEncoder::HevcVideoToolbox => {
                    filters.push("format=p010le".into());
                    push(&["-c:v", "hevc_videotoolbox", "-profile:v", "main10"]);
                    push(&["-allow_sw", "1", "-b:v", &bitrate, "-tag:v", "hvc1"]);
                }
                VideoEncoder::Libx264 => {
                    filters.push("format=yuv420p".into());
                    push(&[
                        "-c:v",
                        "libx264",
                        "-preset",
                        "veryfast",
                        "-profile:v",
                        "high",
                    ]);
                    push(&["-crf", "21", "-maxrate", &bitrate]);
                    push(&["-bufsize", &format!("{}k", bitrate_kbps * 2)]);
                }
            }
            push(&["-vf", &filters.join(",")]);
            // A keyframe on the first frame, then on each multiple of the
            // interval, whichever point in the file the run started from.
            let n = KEYFRAME_INTERVAL;
            push(&["-g", "600", "-force_key_frames"]);
            push(&[&format!(
                "expr:if(isnan(prev_forced_t),1,gte(t,floor(prev_forced_t/{n})*{n}+{n}))"
            )]);
        }
    }

    match &plan.audio {
        None => push(&["-an"]),
        Some(AudioPlan::Copy { index }) => {
            push(&["-map", &format!("0:{index}"), "-c:a", "copy"]);
        }
        Some(AudioPlan::Encode {
            index,
            encoder,
            channels,
            sample_rate,
            bitrate_kbps,
        }) => {
            push(&["-map", &format!("0:{index}"), "-c:a", encoder]);
            push(&["-b:a", &format!("{bitrate_kbps}k")]);
            push(&[
                "-ac",
                &channels.to_string(),
                "-ar",
                &sample_rate.to_string(),
            ]);
        }
    }

    if transport_stream {
        push(&["-max_muxing_queue_size", "4096", "-f", "mpegts", "pipe:1"]);
        return args;
    }

    // One fragment per keyframe (per second without video). No edit lists
    // and absolute decode times, so every run shares one init segment.
    let fragmenting = if plan.video.is_some() {
        "+frag_keyframe"
    } else {
        push(&["-frag_duration", "1000000"]);
        ""
    };
    push(&["-max_muxing_queue_size", "4096"]);
    push(&["-avoid_negative_ts", "make_non_negative"]);
    push(&["-f", "mp4", "-use_editlist", "0", "-movflags"]);
    push(&[&format!(
        "{fragmenting}+delay_moov+default_base_moof+negative_cts_offsets+frag_discont"
    )]);
    push(&["pipe:1"]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(codec: &str, pix_fmt: &str) -> VideoInfo {
        VideoInfo {
            index: 0,
            codec: codec.into(),
            profile: String::new(),
            pix_fmt: pix_fmt.into(),
            tag: String::new(),
            width: 1920,
            height: 1080,
            sar: (1, 1),
            interlaced: false,
            rotation: 0,
            transfer: "bt709".into(),
        }
    }

    fn audio(codec: &str, channels: u32) -> AudioInfo {
        AudioInfo {
            index: 1,
            codec: codec.into(),
            profile: String::new(),
            channels,
            sample_rate: 48000,
        }
    }

    fn info(container: &str, v: Option<VideoInfo>, a: Option<AudioInfo>) -> MediaInfo {
        MediaInfo {
            container: container.into(),
            duration: Some(100.0),
            start_time: 0.0,
            video: v,
            audio: a,
        }
    }

    const MP4: &str = "mov,mp4,m4a,3gp,3g2,mj2";
    const MKV: &str = "matroska,webm";

    fn all_encoders() -> Encoders {
        Encoders {
            h264_videotoolbox: true,
            hevc_videotoolbox: true,
            libx264: true,
            aac_at: true,
        }
    }

    #[test]
    fn direct_play_needs_an_apple_friendly_mp4() {
        let h264 = || Some(video("h264", "yuv420p"));
        assert!(can_play_directly(&info(MP4, h264(), Some(audio("aac", 2)))));
        assert!(can_play_directly(&info(MP4, None, Some(audio("alac", 2)))));
        assert!(can_play_directly(&info("mp3", None, Some(audio("mp3", 2)))));
        assert!(!can_play_directly(&info(
            MKV,
            h264(),
            Some(audio("aac", 2))
        )));
        assert!(!can_play_directly(&info(
            MP4,
            h264(),
            Some(audio("dts", 6))
        )));
        assert!(!can_play_directly(&info(
            MP4,
            Some(video("h264", "yuv420p10le")),
            None
        )));
        assert!(!can_play_directly(&info(
            MP4,
            Some(video("av1", "yuv420p")),
            None
        )));

        let mut hevc = video("hevc", "yuv420p10le");
        hevc.tag = "hev1".into();
        assert!(!can_play_directly(&info(MP4, Some(hevc.clone()), None)));
        hevc.tag = "hvc1".into();
        assert!(can_play_directly(&info(MP4, Some(hevc), None)));
    }

    #[test]
    fn compatible_streams_are_copied() {
        let i = info(
            MKV,
            Some(video("hevc", "yuv420p10le")),
            Some(audio("eac3", 6)),
        );
        let plan = hls_plan(&i, &all_encoders(), Level::Auto, true).unwrap();
        assert_eq!(
            plan.video,
            Some(VideoPlan::Copy {
                index: 0,
                hevc: true
            })
        );
        assert_eq!(plan.audio, Some(AudioPlan::Copy { index: 1 }));
        assert!(plan.is_remux());

        let args = ffmpeg_args(&plan, "in.mkv", 12.5).join(" ");
        assert!(args.contains("-ss 12.700000 -copyts -start_at_zero -i in.mkv"));
        assert!(args.contains("-map 0:0 -c:v copy -tag:v hvc1"));
        assert!(args.contains("-map 0:1 -c:a copy"));
        assert!(args.ends_with(
            "-movflags +frag_keyframe+delay_moov+default_base_moof+negative_cts_offsets+frag_discont pipe:1"
        ));
    }

    #[test]
    fn only_the_incompatible_stream_is_encoded() {
        let i = info(MKV, Some(video("h264", "yuv420p")), Some(audio("dts", 8)));
        let plan = hls_plan(&i, &all_encoders(), Level::Auto, true).unwrap();
        assert!(plan.copies_video() && !plan.is_remux());
        assert_eq!(
            plan.audio,
            Some(AudioPlan::Encode {
                index: 1,
                encoder: "aac_at",
                channels: 6,
                sample_rate: 48000,
                bitrate_kbps: 384,
            })
        );
    }

    #[test]
    fn video_is_encoded_when_it_cannot_be_copied() {
        let enc = all_encoders();
        let encodes = |i: &MediaInfo, level, copy| {
            matches!(
                hls_plan(i, &enc, level, copy).unwrap().video,
                Some(VideoPlan::Encode { .. })
            )
        };
        let h264 = info(MKV, Some(video("h264", "yuv420p")), None);
        assert!(!encodes(&h264, Level::Remux, true));
        assert!(encodes(&h264, Level::Transcode, true));
        assert!(encodes(&h264, Level::Auto, false));
        assert!(encodes(
            &info(MKV, Some(video("vp9", "yuv420p")), None),
            Level::Auto,
            true
        ));
        assert!(encodes(
            &info(MKV, Some(video("h264", "yuv420p10le")), None),
            Level::Auto,
            true
        ));
        assert!(encodes(
            &info("avi", Some(video("h264", "yuv420p")), None),
            Level::Auto,
            true
        ));
        let mut interlaced = video("h264", "yuv420p");
        interlaced.interlaced = true;
        assert!(encodes(
            &info(MKV, Some(interlaced), None),
            Level::Auto,
            true
        ));
    }

    #[test]
    fn encodes_are_scaled_to_square_pixels_within_1080p() {
        let enc = all_encoders();
        let size_of = |v: VideoInfo| match encode_video(&v, &enc).unwrap() {
            VideoPlan::Encode { size, .. } => size.unwrap(),
            VideoPlan::Copy { .. } => unreachable!(),
        };
        let mut uhd = video("vp9", "yuv420p");
        (uhd.width, uhd.height) = (3840, 2160);
        assert_eq!(size_of(uhd.clone()), (1920, 1080));

        // Anamorphic PAL DVD: 720x576 at 16:11 displays as 1047x576.
        let mut dvd = video("mpeg2video", "yuv420p");
        (dvd.width, dvd.height, dvd.sar) = (720, 576, (16, 11));
        assert_eq!(size_of(dvd), (1048, 576));

        // A phone video stored sideways.
        uhd.rotation = -90;
        assert_eq!(size_of(uhd), (608, 1080));
    }

    #[test]
    fn hdr_is_kept_as_hevc_when_possible() {
        let mut v = video("av1", "yuv420p10le");
        v.transfer = "smpte2084".into();
        let hevc = |plan: VideoPlan| {
            matches!(
                plan,
                VideoPlan::Encode {
                    encoder: VideoEncoder::HevcVideoToolbox,
                    ..
                }
            )
        };
        assert!(hevc(encode_video(&v, &all_encoders()).unwrap()));
        let software = Encoders {
            libx264: true,
            ..Default::default()
        };
        assert!(!hevc(encode_video(&v, &software).unwrap()));
        assert!(encode_video(&v, &Encoders::default()).is_err());
    }

    #[test]
    fn dlna_gets_the_file_or_a_transport_stream() {
        let h264 = || Some(video("h264", "yuv420p"));
        assert!(dlna_friendly(&info(MKV, h264(), Some(audio("dts", 6)))));
        assert!(dlna_friendly(&info(
            "avi",
            Some(video("mpeg4", "yuv420p")),
            Some(audio("mp3", 2))
        )));
        assert!(!dlna_friendly(&info(
            MKV,
            Some(video("vp9", "yuv420p")),
            Some(audio("opus", 2))
        )));
        assert!(!dlna_friendly(&info(
            "asf",
            Some(video("wmv2", "yuv420p")),
            None
        )));

        let mut hdr = video("hevc", "yuv420p10le");
        hdr.transfer = "smpte2084".into();
        let plan = ts_plan(
            &info(MKV, Some(hdr), Some(audio("truehd", 8))),
            &all_encoders(),
        )
        .unwrap();
        assert!(matches!(
            plan.video,
            Some(VideoPlan::Encode {
                encoder: VideoEncoder::H264VideoToolbox,
                ..
            })
        ));
        let args = ts_args(&plan, "in.mkv", 30.0).join(" ");
        assert!(args.contains("-ss 30.000000 -i in.mkv"));
        assert!(args.contains("-c:a ac3 -b:a 640k -ac 6 -ar 48000"));
        assert!(args.ends_with("-f mpegts pipe:1"));

        let plan = ts_plan(&info(MKV, h264(), Some(audio("aac", 2))), &all_encoders()).unwrap();
        assert!(plan.is_remux());
    }

    #[test]
    fn audio_only_output_fragments_by_time() {
        let i = info("ogg", None, Some(audio("vorbis", 2)));
        let plan = hls_plan(&i, &Encoders::default(), Level::Auto, true).unwrap();
        let args = ffmpeg_args(&plan, "in.ogg", 0.0).join(" ");
        assert!(args.contains("-vn"));
        assert!(args.contains("-c:a aac -b:a 192k -ac 2 -ar 48000"));
        assert!(args.contains("-frag_duration 1000000"));
        assert!(args.contains("-movflags +delay_moov"));
        assert!(!args.contains("-ss"));
    }
}
