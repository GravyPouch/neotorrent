//! Just enough ISO BMFF to cut ffmpeg's fragmented MP4 output into HLS
//! segments: read top-level boxes off a pipe and find each fragment's time.

use bytes::BytesMut;
use tokio::io::{AsyncRead, AsyncReadExt};

/// A single fragment is one GOP; anything bigger than this is a broken stream.
const MAX_BOX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub type BoxKind = [u8; 4];

/// Read the next top-level box, header included. `None` at a clean EOF.
pub async fn read_box<R: AsyncRead + Unpin>(
    r: &mut R,
) -> std::io::Result<Option<(BoxKind, BytesMut)>> {
    let mut header = [0u8; 16];
    let mut filled = 0;
    while filled < 8 {
        let n = r.read(&mut header[filled..8]).await?;
        if n == 0 {
            return if filled == 0 {
                Ok(None)
            } else {
                Err(std::io::ErrorKind::UnexpectedEof.into())
            };
        }
        filled += n;
    }
    let mut size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
    let kind = [header[4], header[5], header[6], header[7]];
    let mut header_len = 8;
    if size == 1 {
        r.read_exact(&mut header[8..16]).await?;
        size = u64::from_be_bytes(header[8..16].try_into().unwrap());
        header_len = 16;
    }
    if size < header_len as u64 || size > MAX_BOX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("bad box size {size}"),
        ));
    }
    let mut data = BytesMut::with_capacity(size as usize);
    data.extend_from_slice(&header[..header_len]);
    data.resize(size as usize, 0);
    r.read_exact(&mut data[header_len..]).await?;
    Ok(Some((kind, data)))
}

/// Child boxes of a container's payload, as (kind, payload).
fn children(mut data: &[u8]) -> impl Iterator<Item = (BoxKind, &[u8])> {
    std::iter::from_fn(move || {
        if data.len() < 8 {
            return None;
        }
        let mut size = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
        let kind: BoxKind = data[4..8].try_into().unwrap();
        let mut header_len = 8;
        if size == 1 {
            if data.len() < 16 {
                return None;
            }
            size = u64::from_be_bytes(data[8..16].try_into().unwrap()) as usize;
            header_len = 16;
        } else if size == 0 {
            size = data.len();
        }
        if size < header_len || size > data.len() {
            return None;
        }
        let payload = &data[header_len..size];
        data = &data[size..];
        Some((kind, payload))
    })
}

fn child<'a>(data: &'a [u8], kind: &BoxKind) -> Option<&'a [u8]> {
    children(data).find(|(k, _)| k == kind).map(|(_, p)| p)
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn be_u64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// The track fragments are timed by: the video track, else the first one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub track_id: u32,
    pub timescale: u32,
}

/// Pick the clock track from a whole `moov` box (header included).
pub fn clock(moov: &[u8]) -> Option<Clock> {
    let (_, payload) = children(moov).next()?;
    let mut first = None;
    for (kind, trak) in children(payload) {
        if &kind != b"trak" {
            continue;
        }
        let tkhd = child(trak, b"tkhd")?;
        let track_id = be_u32(tkhd, if *tkhd.first()? == 1 { 20 } else { 12 })?;
        let mdia = child(trak, b"mdia")?;
        let mdhd = child(mdia, b"mdhd")?;
        let timescale = be_u32(mdhd, if *mdhd.first()? == 1 { 20 } else { 12 })?;
        if timescale == 0 {
            continue;
        }
        let clock = Clock {
            track_id,
            timescale,
        };
        let is_video = child(mdia, b"hdlr").and_then(|h| h.get(8..12)) == Some(b"vide");
        if is_video {
            return Some(clock);
        }
        first.get_or_insert(clock);
    }
    first
}

/// Start time in seconds of a whole `moof` box (header included) on `clock`.
pub fn fragment_time(moof: &[u8], clock: Clock) -> Option<f64> {
    let (_, payload) = children(moof).next()?;
    for (kind, traf) in children(payload) {
        if &kind != b"traf" {
            continue;
        }
        let Some(tfhd) = child(traf, b"tfhd") else {
            continue;
        };
        if be_u32(tfhd, 4) != Some(clock.track_id) {
            continue;
        }
        let tfdt = child(traf, b"tfdt")?;
        let ticks = if *tfdt.first()? == 1 {
            be_u64(tfdt, 4)? as i64
        } else {
            be_u32(tfdt, 4)? as i64
        };
        // Encoder priming can put the first decode time slightly below zero.
        return Some(ticks.max(0) as f64 / clock.timescale as f64);
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn trak(id: u32, timescale: u32, handler: &[u8; 4]) -> Vec<u8> {
        let mut tkhd = vec![0u8; 12];
        tkhd.extend_from_slice(&id.to_be_bytes());
        let mut mdhd = vec![0u8; 12];
        mdhd.extend_from_slice(&timescale.to_be_bytes());
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(handler);
        let mdia = [bx(b"mdhd", &mdhd), bx(b"hdlr", &hdlr)].concat();
        bx(b"trak", &[bx(b"tkhd", &tkhd), bx(b"mdia", &mdia)].concat())
    }

    pub fn moov() -> Vec<u8> {
        bx(
            b"moov",
            &[trak(1, 48000, b"soun"), trak(2, 16000, b"vide")].concat(),
        )
    }

    pub fn moof(track_id: u32, ticks: u64) -> Vec<u8> {
        let mut tfhd = vec![0u8; 4];
        tfhd.extend_from_slice(&track_id.to_be_bytes());
        let mut tfdt = vec![1u8, 0, 0, 0];
        tfdt.extend_from_slice(&ticks.to_be_bytes());
        bx(
            b"moof",
            &bx(b"traf", &[bx(b"tfhd", &tfhd), bx(b"tfdt", &tfdt)].concat()),
        )
    }

    #[test]
    fn clock_prefers_the_video_track() {
        assert_eq!(
            clock(&moov()),
            Some(Clock {
                track_id: 2,
                timescale: 16000
            })
        );
    }

    #[test]
    fn fragment_time_reads_the_clock_track() {
        let c = clock(&moov()).unwrap();
        assert_eq!(fragment_time(&moof(2, 320_000), c), Some(20.0));
        assert_eq!(fragment_time(&moof(1, 320_000), c), None);
        // -1024 as a wrapped u64.
        assert_eq!(fragment_time(&moof(2, u64::MAX - 1023), c), Some(0.0));
    }

    #[tokio::test]
    async fn read_box_splits_a_stream() {
        let stream = [bx(b"ftyp", b"isom"), bx(b"mdat", &[9; 100])].concat();
        let mut r = &stream[..];
        let (kind, data) = read_box(&mut r).await.unwrap().unwrap();
        assert_eq!(&kind, b"ftyp");
        assert_eq!(data.len(), 12);
        let (kind, data) = read_box(&mut r).await.unwrap().unwrap();
        assert_eq!(&kind, b"mdat");
        assert_eq!(data.len(), 108);
        assert!(read_box(&mut r).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn read_box_rejects_truncation() {
        let stream = bx(b"mdat", &[9; 100]);
        let mut r = &stream[..50];
        assert!(read_box(&mut r).await.is_err());
    }
}
