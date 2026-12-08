//! An on-demand HLS stream produced by ffmpeg.
//!
//! The playlist is fixed up front and covers the whole file, so the player
//! (and an AirPlay receiver) gets a full timeline and can seek anywhere.
//! ffmpeg writes fragmented MP4 to a pipe; fragments are grouped into the
//! playlist's segments and held in memory. Production pauses a few segments
//! ahead of the player and restarts from another point when it seeks.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use super::fmp4;

pub const SEGMENT_SECONDS: f64 = 6.0;
/// A copied stream whose keyframes are further apart than this is re-encoded
/// instead: its segments would be too big to buffer and too coarse to seek.
const MAX_SEGMENT_SECONDS: f64 = 30.0;
/// A fragment starting this close before a boundary belongs to the segment
/// after it; decode times run slightly ahead of presentation times.
const BOUNDARY_SLACK: f64 = 0.5;

/// Finished segments kept ahead of the last one requested.
const AHEAD_SEGMENTS: usize = 3;
const AHEAD_BYTES: usize = 96 * 1024 * 1024;
const KEEP_BEHIND: usize = 1;
/// A request this far past the segment being produced waits for it rather
/// than restarting ffmpeg there.
const WAIT_AHEAD: usize = 2;
const MAX_RESTARTS_PER_REQUEST: usize = 3;
/// Players give up on a request after about a minute.
const SEGMENT_TIMEOUT: Duration = Duration::from_secs(50);
const STDERR_TAIL_BYTES: usize = 2048;

/// Segment boundaries every `SEGMENT_SECONDS`, for output whose keyframes we
/// control. `boundaries[i]..boundaries[i + 1]` is segment `i`.
pub fn grid_boundaries(duration: f64) -> Vec<f64> {
    let mut out = vec![0.0];
    let mut t = SEGMENT_SECONDS;
    // Fold a sliver at the end into the previous segment.
    while t < duration - 1.0 {
        out.push(t);
        t += SEGMENT_SECONDS;
    }
    out.push(duration.max(0.1));
    out
}

/// Segment boundaries on source keyframes, for stream-copied video. `None`
/// if the keyframes are too sparse to segment sensibly.
pub fn keyframe_boundaries(keyframes: &[f64], duration: f64) -> Option<Vec<f64>> {
    let mut out = vec![0.0];
    for &k in keyframes {
        let last = *out.last().unwrap();
        if k >= last + SEGMENT_SECONDS && k < duration - 1.0 {
            out.push(k);
        }
    }
    out.push(duration.max(0.1));
    out.windows(2)
        .all(|w| w[1] - w[0] <= MAX_SEGMENT_SECONDS)
        .then_some(out)
}

fn segment_for(boundaries: &[f64], time: f64) -> usize {
    let starts = &boundaries[..boundaries.len() - 1];
    starts
        .partition_point(|b| *b <= time + BOUNDARY_SLACK)
        .saturating_sub(1)
}

fn playlist(boundaries: &[f64]) -> String {
    let durations = boundaries.windows(2).map(|w| w[1] - w[0]);
    let target = durations.clone().fold(1.0, f64::max).ceil() as u64;
    let mut out = format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:7\n\
         #EXT-X-TARGETDURATION:{target}\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-MAP:URI=\"init.mp4\"\n"
    );
    for (i, duration) in durations.enumerate() {
        out.push_str(&format!("#EXTINF:{duration:.6},\n{i}.m4s\n"));
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsError {
    /// No such segment, or the stream was closed.
    NotFound,
    Timeout,
    Failed(String),
}

struct Run {
    /// The segment being assembled; everything below it is finished.
    head: usize,
    finished: bool,
    error: Option<String>,
    task: AbortHandle,
}

#[derive(Default)]
struct State {
    init: Option<Bytes>,
    segments: BTreeMap<usize, Bytes>,
    run: Option<Run>,
    last_requested: usize,
    generation: u64,
    closed: bool,
}

pub struct HlsSession {
    ffmpeg: PathBuf,
    /// ffmpeg arguments for a run starting at the given time.
    args: Box<dyn Fn(f64) -> Vec<String> + Send + Sync>,
    boundaries: Vec<f64>,
    playlist: String,
    state: Mutex<State>,
    /// Something a request may be waiting for arrived (or never will).
    supply: Notify,
    /// A request moved the player's position; production may resume.
    demand: Notify,
}

impl HlsSession {
    pub fn new(
        ffmpeg: PathBuf,
        boundaries: Vec<f64>,
        args: impl Fn(f64) -> Vec<String> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            ffmpeg,
            args: Box::new(args),
            playlist: playlist(&boundaries),
            boundaries,
            state: Mutex::default(),
            supply: Notify::new(),
            demand: Notify::new(),
        })
    }

    pub fn playlist(&self) -> &str {
        &self.playlist
    }

    fn segment_count(&self) -> usize {
        self.boundaries.len() - 1
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop ffmpeg and drop everything buffered. Pending requests fail.
    pub fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        st.generation += 1;
        if let Some(run) = st.run.take() {
            run.task.abort();
        }
        st.segments.clear();
        drop(st);
        self.supply.notify_waiters();
        self.demand.notify_waiters();
    }

    fn start_run(self: &Arc<Self>, st: &mut State, start: usize) {
        if let Some(run) = st.run.take() {
            // Dropping the task kills its ffmpeg.
            run.task.abort();
        }
        st.segments.clear();
        st.generation += 1;
        let generation = st.generation;
        let this = self.clone();
        let task = tokio::spawn(async move {
            let result = this.produce(generation, start).await;
            let mut st = this.lock();
            if st.generation == generation {
                if let Some(run) = st.run.as_mut() {
                    run.finished = true;
                    run.error = result.err();
                }
            }
            drop(st);
            this.supply.notify_waiters();
        });
        st.run = Some(Run {
            head: start,
            finished: false,
            error: None,
            task: task.abort_handle(),
        });
    }

    pub async fn init(self: &Arc<Self>) -> Result<Bytes, HlsError> {
        self.fetch(None).await
    }

    pub async fn segment(self: &Arc<Self>, index: usize) -> Result<Bytes, HlsError> {
        if index >= self.segment_count() {
            return Err(HlsError::NotFound);
        }
        self.fetch(Some(index)).await
    }

    /// Wait for a segment (or the init segment, for `None`), starting or
    /// redirecting ffmpeg as needed.
    async fn fetch(self: &Arc<Self>, index: Option<usize>) -> Result<Bytes, HlsError> {
        let deadline = tokio::time::Instant::now() + SEGMENT_TIMEOUT;
        let mut restarts = 0;
        loop {
            let notified = self.supply.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.lock();
                if st.closed {
                    return Err(HlsError::NotFound);
                }
                let restart_at = match index {
                    None => {
                        if let Some(init) = &st.init {
                            return Ok(init.clone());
                        }
                        match &st.run {
                            Some(run) if run.error.is_none() && !run.finished => None,
                            _ => Some(st.last_requested),
                        }
                    }
                    Some(n) => {
                        st.last_requested = n;
                        st.segments.retain(|k, _| k + KEEP_BEHIND >= n);
                        if let Some(segment) = st.segments.get(&n) {
                            let segment = segment.clone();
                            drop(st);
                            // Production may have been waiting on this request.
                            self.demand.notify_waiters();
                            return Ok(segment);
                        }
                        match &st.run {
                            Some(run) if run.error.is_none() && n >= run.head => {
                                if run.finished {
                                    // The file ended before the playlist did.
                                    return Err(HlsError::NotFound);
                                }
                                (n > run.head + WAIT_AHEAD).then_some(n)
                            }
                            _ => Some(n),
                        }
                    }
                };
                if let Some(start) = restart_at {
                    if restarts == MAX_RESTARTS_PER_REQUEST {
                        let error = st.run.as_ref().and_then(|r| r.error.clone());
                        return Err(HlsError::Failed(
                            error.unwrap_or_else(|| "ffmpeg produced no output".into()),
                        ));
                    }
                    restarts += 1;
                    self.start_run(&mut st, start);
                }
            }
            self.demand.notify_waiters();
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(HlsError::Timeout);
            }
        }
    }

    /// Resolves once the player wants more than is buffered. False if this
    /// run was superseded.
    async fn wait_for_demand(&self, generation: u64) -> bool {
        loop {
            let notified = self.demand.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let st = self.lock();
                if st.generation != generation {
                    return false;
                }
                let ahead = st.segments.range(st.last_requested + 1..);
                let (count, bytes) = ahead.fold((0, 0), |(n, b), (_, s)| (n + 1, b + s.len()));
                if count < AHEAD_SEGMENTS && (bytes < AHEAD_BYTES || count == 0) {
                    return true;
                }
            }
            notified.await;
        }
    }

    fn store_segment(&self, generation: u64, index: usize, data: Bytes) {
        let mut st = self.lock();
        if st.generation != generation {
            return;
        }
        st.segments.insert(index, data);
        if let Some(run) = st.run.as_mut() {
            run.head = index + 1;
        }
        drop(st);
        self.supply.notify_waiters();
    }

    /// Run ffmpeg from segment `start` and file its output into segments.
    async fn produce(&self, generation: u64, start: usize) -> Result<(), String> {
        let mut child = Command::new(&self.ffmpeg)
            .args((self.args)(self.boundaries[start]))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("couldn't run ffmpeg: {e}"))?;
        let mut stdout = BufReader::with_capacity(256 * 1024, child.stdout.take().unwrap());
        let mut stderr = child.stderr.take().unwrap();
        let errors = tokio::spawn(async move {
            let mut tail = Vec::new();
            let mut buf = [0u8; 1024];
            while let Ok(n @ 1..) = stderr.read(&mut buf).await {
                tail.extend_from_slice(&buf[..n]);
                let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                tail.drain(..excess);
            }
            String::from_utf8_lossy(&tail).trim().to_string()
        });

        let mut header = BytesMut::new();
        let mut clock = None;
        let mut current = start;
        let mut segment = BytesMut::new();
        let mut produced = false;
        loop {
            if !self.wait_for_demand(generation).await {
                return Ok(());
            }
            let (kind, data) = match fmp4::read_box(&mut stdout).await {
                Ok(Some(next)) => next,
                Ok(None) => break,
                Err(e) => return Err(format!("unreadable ffmpeg output: {e}")),
            };
            match &kind {
                b"ftyp" => header.extend_from_slice(&data),
                b"moov" => {
                    clock = fmp4::clock(&data);
                    header.extend_from_slice(&data);
                    let mut st = self.lock();
                    if st.generation == generation && st.init.is_none() {
                        st.init = Some(header.split().freeze());
                    }
                    drop(st);
                    self.supply.notify_waiters();
                }
                b"moof" => {
                    let time = clock.and_then(|c| fmp4::fragment_time(&data, c));
                    // Never skip a segment: the player would wait for it forever.
                    let index = match time {
                        Some(t) if produced => {
                            segment_for(&self.boundaries, t).clamp(current, current + 1)
                        }
                        _ => current,
                    };
                    if index > current {
                        self.store_segment(generation, current, segment.split().freeze());
                        current = index;
                    }
                    produced = true;
                    segment.extend_from_slice(&data);
                }
                b"mdat" => segment.extend_from_slice(&data),
                _ => {}
            }
        }
        if !segment.is_empty() {
            self.store_segment(generation, current, segment.freeze());
        }
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if status.success() {
            return Ok(());
        }
        let detail = errors.await.unwrap_or_default();
        Err(match detail.lines().last() {
            Some(line) => format!("ffmpeg failed: {line}"),
            None => format!("ffmpeg failed ({status})"),
        })
    }
}

impl Drop for HlsSession {
    fn drop(&mut self) {
        if let Some(run) = self.lock().run.take() {
            run.task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fmp4::tests::{bx, moof, moov};
    use super::*;

    #[test]
    fn grid_covers_the_duration() {
        assert_eq!(grid_boundaries(20.0), vec![0.0, 6.0, 12.0, 18.0, 20.0]);
        // No sub-second final segment.
        assert_eq!(grid_boundaries(12.5), vec![0.0, 6.0, 12.5]);
        assert_eq!(grid_boundaries(3.0), vec![0.0, 3.0]);
    }

    #[test]
    fn keyframe_boundaries_respect_the_minimum_length() {
        let keyframes: Vec<f64> = (0..10).map(|i| i as f64 * 4.0).collect();
        assert_eq!(
            keyframe_boundaries(&keyframes, 40.0),
            Some(vec![0.0, 8.0, 16.0, 24.0, 32.0, 40.0])
        );
        let sparse = [0.0, 10.0, 20.0];
        assert_eq!(
            keyframe_boundaries(&sparse, 25.0),
            Some(vec![0.0, 10.0, 20.0, 25.0])
        );
        // A 50 s stretch without a keyframe.
        assert_eq!(keyframe_boundaries(&[0.0, 50.0], 60.0), None);
        // An index that stops early.
        assert_eq!(keyframe_boundaries(&[0.0, 10.0], 300.0), None);
    }

    #[test]
    fn fragments_map_to_segments() {
        let b = [0.0, 8.0, 16.0, 20.0];
        assert_eq!(segment_for(&b, 0.0), 0);
        assert_eq!(segment_for(&b, 7.4), 0);
        // Decode time just under the boundary.
        assert_eq!(segment_for(&b, 7.9), 1);
        assert_eq!(segment_for(&b, 16.0), 2);
        assert_eq!(segment_for(&b, 99.0), 2);
    }

    #[test]
    fn playlist_is_a_complete_vod() {
        let text = playlist(&[0.0, 6.0, 13.5]);
        assert!(text.starts_with("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:8\n"));
        assert!(text.contains("#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:6.000000,\n0.m4s\n"));
        assert!(text.ends_with("#EXTINF:7.500000,\n1.m4s\n#EXT-X-ENDLIST\n"));
    }

    /// A session whose "ffmpeg" is a shell script printing a canned stream:
    /// one 2-second fragment per line of `fragments`, starting at the
    /// requested time.
    fn fake_session(dir: &std::path::Path, duration: f64) -> Arc<HlsSession> {
        std::fs::create_dir_all(dir).unwrap();
        let mut script = String::from("#!/bin/sh\nstart=$1\ncat \"$0.init\"\n");
        script.push_str("t=$start\nwhile [ $t -lt $2 ]; do cat \"$0.$t\"; t=$((t + 2)); done\n");
        let path = dir.join("fake-ffmpeg");
        std::fs::write(&path, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let init = [bx(b"ftyp", b"isom"), moov()].concat();
        std::fs::write(dir.join("fake-ffmpeg.init"), init).unwrap();
        let mut t = 0;
        while (t as f64) < duration {
            let fragment = [moof(2, t * 16000), bx(b"mdat", &[t as u8; 32])].concat();
            std::fs::write(dir.join(format!("fake-ffmpeg.{t}")), fragment).unwrap();
            t += 2;
        }
        let end = duration as u64;
        HlsSession::new(path, grid_boundaries(duration), move |start| {
            vec![format!("{}", start as u64), end.to_string()]
        })
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("neotorrent-hls-{name}-{nanos}"))
    }

    /// The payload bytes of the `mdat` boxes in a segment.
    fn payload_marks(segment: &[u8]) -> Vec<u8> {
        let mut marks = Vec::new();
        let mut rest = segment;
        while rest.len() >= 8 {
            let size = u32::from_be_bytes(rest[0..4].try_into().unwrap()) as usize;
            if &rest[4..8] == b"mdat" {
                marks.push(rest[8]);
            }
            rest = &rest[size..];
        }
        marks
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn serves_segments_in_order_and_after_a_seek() {
        let dir = temp_dir("seek");
        let s = fake_session(&dir, 66.0);
        assert_eq!(s.segment_count(), 11);

        let init = s.init().await.unwrap();
        assert_eq!(&init[4..8], b"ftyp");
        // Three 2-second fragments per 6-second segment.
        assert_eq!(payload_marks(&s.segment(0).await.unwrap()), vec![0, 2, 4]);
        assert_eq!(payload_marks(&s.segment(1).await.unwrap()), vec![6, 8, 10]);

        // Far ahead: ffmpeg restarts there instead of producing everything between.
        assert_eq!(
            payload_marks(&s.segment(9).await.unwrap()),
            vec![54, 56, 58]
        );
        assert_eq!(s.lock().generation, 2);
        assert_eq!(
            payload_marks(&s.segment(10).await.unwrap()),
            vec![60, 62, 64]
        );

        // Back again, past what was kept.
        assert_eq!(
            payload_marks(&s.segment(2).await.unwrap()),
            vec![12, 14, 16]
        );
        assert_eq!(s.segment(11).await, Err(HlsError::NotFound));
        // The init segment survives restarts.
        assert_eq!(s.init().await.unwrap(), init);

        s.close();
        assert_eq!(s.segment(3).await, Err(HlsError::NotFound));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn production_pauses_ahead_of_the_player() {
        let dir = temp_dir("throttle");
        let s = fake_session(&dir, 120.0);
        s.segment(0).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let buffered: Vec<usize> = s.lock().segments.keys().copied().collect();
        assert_eq!(buffered, vec![0, 1, 2, 3]);

        s.segment(3).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let buffered: Vec<usize> = s.lock().segments.keys().copied().collect();
        assert_eq!(buffered, vec![2, 3, 4, 5, 6]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_short_file_ends_before_the_playlist() {
        let dir = temp_dir("short");
        // The playlist promises 30 s but the stream only has 12.
        let s = fake_session(&dir, 12.0);
        let s = HlsSession::new(s.ffmpeg.clone(), grid_boundaries(30.0), |start| {
            vec![format!("{}", start as u64), "12".into()]
        });
        assert_eq!(payload_marks(&s.segment(1).await.unwrap()), vec![6, 8, 10]);
        assert_eq!(s.segment(2).await, Err(HlsError::NotFound));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_ffmpeg_reports_its_error() {
        let dir = temp_dir("fail");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fake-ffmpeg");
        std::fs::write(&path, "#!/bin/sh\necho 'boom: bad input' >&2\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = HlsSession::new(path, grid_boundaries(30.0), |_| Vec::new());
        assert_eq!(
            s.segment(0).await,
            Err(HlsError::Failed("ffmpeg failed: boom: bad input".into()))
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
