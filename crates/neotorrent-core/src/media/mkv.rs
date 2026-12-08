//! Reads a Matroska file's cue index: the timestamps of its video keyframes.
//! Stream-copied video can only be cut at keyframes, so the HLS playlist for
//! a remux needs them up front, without reading the whole file.

use std::io::SeekFrom;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt};

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const CLUSTER: u32 = 0x1F43_B675;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TIME: u32 = 0xB3;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_TRACK: u32 = 0xF7;

const MAX_ELEMENT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOP_LEVEL_ELEMENTS: usize = 256;

struct Element {
    id: u32,
    /// `None` for "unknown size" (live-muxed files).
    size: Option<u64>,
    header_len: u64,
}

fn parse_header(data: &[u8]) -> Option<Element> {
    let first = *data.first()?;
    let id_len = first.leading_zeros() as usize + 1;
    if id_len > 4 || data.len() < id_len + 1 {
        return None;
    }
    let id = data[..id_len]
        .iter()
        .fold(0u32, |acc, b| acc << 8 | *b as u32);
    let size_first = data[id_len];
    let size_len = size_first.leading_zeros() as usize + 1;
    if size_len > 8 || data.len() < id_len + size_len {
        return None;
    }
    let mut value = (size_first as u64) & (0xFF >> size_len);
    let mut all_ones = value == (0xFF >> size_len) as u64;
    for b in &data[id_len + 1..id_len + size_len] {
        value = value << 8 | *b as u64;
        all_ones &= *b == 0xFF;
    }
    Some(Element {
        id,
        size: (!all_ones).then_some(value),
        header_len: (id_len + size_len) as u64,
    })
}

/// Child elements of a master element's payload, as (id, payload).
fn children(mut data: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    std::iter::from_fn(move || {
        let el = parse_header(data)?;
        let start = el.header_len as usize;
        let end = start.checked_add(el.size? as usize)?;
        let payload = data.get(start..end)?;
        data = &data[end..];
        Some((el.id, payload))
    })
}

fn uint(data: &[u8]) -> u64 {
    data.iter()
        .take(8)
        .fold(0u64, |acc, b| acc << 8 | *b as u64)
}

async fn header_at<R: AsyncRead + AsyncSeek + Unpin>(r: &mut R, pos: u64) -> Option<Element> {
    r.seek(SeekFrom::Start(pos)).await.ok()?;
    let mut buf = [0u8; 12];
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]).await {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    parse_header(&buf[..filled])
}

async fn payload_at<R: AsyncRead + AsyncSeek + Unpin>(
    r: &mut R,
    pos: u64,
    el: &Element,
) -> Option<Vec<u8>> {
    let size = el.size.filter(|s| *s <= MAX_ELEMENT_BYTES)?;
    r.seek(SeekFrom::Start(pos + el.header_len)).await.ok()?;
    let mut data = vec![0u8; size as usize];
    r.read_exact(&mut data).await.ok()?;
    Some(data)
}

/// Timestamps (seconds, ascending) of the video keyframes listed in the
/// file's cues. `None` if the file has no usable index.
pub async fn keyframes<R: AsyncRead + AsyncSeek + Unpin>(r: &mut R) -> Option<Vec<f64>> {
    let ebml = header_at(r, 0).await?;
    if ebml.id != EBML {
        return None;
    }
    let segment_pos = ebml.header_len + ebml.size?;
    let segment = header_at(r, segment_pos).await?;
    if segment.id != SEGMENT {
        return None;
    }
    let base = segment_pos + segment.header_len;

    let mut info = None;
    let mut tracks = None;
    let mut cues = None;
    // Positions from the seek head, relative to `base`.
    let mut seek: Vec<(u32, u64)> = Vec::new();

    // Walk the elements before the first cluster; the index usually sits
    // after the last one, where only the seek head can point us.
    let mut pos = base;
    for _ in 0..MAX_TOP_LEVEL_ELEMENTS {
        let Some(el) = header_at(r, pos).await else {
            break;
        };
        match el.id {
            CLUSTER => break,
            SEEK_HEAD => {
                let data = payload_at(r, pos, &el).await?;
                for (id, entry) in children(&data) {
                    if id != SEEK {
                        continue;
                    }
                    let mut target = None;
                    let mut position = None;
                    for (id, value) in children(entry) {
                        match id {
                            SEEK_ID => target = Some(uint(value) as u32),
                            SEEK_POSITION => position = Some(uint(value)),
                            _ => {}
                        }
                    }
                    if let (Some(target), Some(position)) = (target, position) {
                        seek.push((target, position));
                    }
                }
            }
            INFO => info = payload_at(r, pos, &el).await,
            TRACKS => tracks = payload_at(r, pos, &el).await,
            CUES => cues = payload_at(r, pos, &el).await,
            _ => {}
        }
        let Some(size) = el.size else { break };
        pos += el.header_len + size;
    }

    for (slot, id) in [(&mut info, INFO), (&mut tracks, TRACKS), (&mut cues, CUES)] {
        if slot.is_some() {
            continue;
        }
        let Some((_, position)) = seek.iter().find(|(target, _)| *target == id) else {
            continue;
        };
        let at = base + position;
        if let Some(el) = header_at(r, at).await.filter(|el| el.id == id) {
            *slot = payload_at(r, at, &el).await;
        }
    }

    let scale = info
        .as_deref()
        .and_then(|data| children(data).find(|(id, _)| *id == TIMESTAMP_SCALE))
        .map(|(_, value)| uint(value))
        .filter(|scale| *scale > 0)
        .unwrap_or(1_000_000);
    let video_track = tracks.as_deref().and_then(|data| {
        children(data)
            .filter(|(id, _)| *id == TRACK_ENTRY)
            .find_map(|(_, entry)| {
                let mut number = None;
                let mut kind = None;
                for (id, value) in children(entry) {
                    match id {
                        TRACK_NUMBER => number = Some(uint(value)),
                        TRACK_TYPE => kind = Some(uint(value)),
                        _ => {}
                    }
                }
                (kind == Some(1)).then_some(number).flatten()
            })
    });

    let cues = cues?;
    let mut times = Vec::new();
    for (id, point) in children(&cues) {
        if id != CUE_POINT {
            continue;
        }
        let mut time = None;
        let mut on_video = video_track.is_none();
        for (id, value) in children(point) {
            match id {
                CUE_TIME => time = Some(uint(value)),
                CUE_TRACK_POSITIONS => {
                    let track = children(value)
                        .find(|(id, _)| *id == CUE_TRACK)
                        .map(|(_, v)| uint(v));
                    on_video |= track == video_track;
                }
                _ => {}
            }
        }
        if let (Some(time), true) = (time, on_video) {
            times.push(time as f64 * scale as f64 / 1e9);
        }
    }
    times.sort_by(f64::total_cmp);
    times.dedup();
    (!times.is_empty()).then_some(times)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn el(id: u32, payload: &[u8]) -> Vec<u8> {
        let id_bytes = id.to_be_bytes();
        let skip = id_bytes.iter().take_while(|b| **b == 0).count();
        let mut out = id_bytes[skip..].to_vec();
        // 8-byte size vint.
        out.push(0x01);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(payload);
        out
    }

    fn cue(time: u64, track: u8) -> Vec<u8> {
        el(
            CUE_POINT,
            &[
                el(CUE_TIME, &time.to_be_bytes()),
                el(CUE_TRACK_POSITIONS, &el(CUE_TRACK, &[track])),
            ]
            .concat(),
        )
    }

    /// A segment laid out as [seek head?][info][tracks][cluster][cues].
    fn file(with_seek_head: bool) -> Vec<u8> {
        let info = el(INFO, &el(TIMESTAMP_SCALE, &[0x0F, 0x42, 0x40]));
        let track = |number: u8, kind: u8| {
            el(
                TRACK_ENTRY,
                &[el(TRACK_NUMBER, &[number]), el(TRACK_TYPE, &[kind])].concat(),
            )
        };
        let tracks = el(TRACKS, &[track(1, 2), track(2, 1)].concat());
        let cluster = el(CLUSTER, &[0u8; 500]);
        let cues = el(
            CUES,
            &[cue(10_000, 2), cue(0, 2), cue(5_000, 1), cue(20_500, 2)].concat(),
        );
        let seek_entry = |position: u64| {
            el(
                SEEK,
                &[
                    el(SEEK_ID, &CUES.to_be_bytes()),
                    el(SEEK_POSITION, &position.to_be_bytes()),
                ]
                .concat(),
            )
        };
        let seek_head_len = el(SEEK_HEAD, &seek_entry(0)).len();
        let mut body = Vec::new();
        if with_seek_head {
            let cues_at = seek_head_len + info.len() + tracks.len() + cluster.len();
            body.extend(el(SEEK_HEAD, &seek_entry(cues_at as u64)));
        }
        body.extend(info);
        body.extend(tracks);
        body.extend(cluster);
        body.extend(cues);
        [el(EBML, &[0u8; 20]), el(SEGMENT, &body)].concat()
    }

    #[tokio::test]
    async fn reads_video_cues_through_the_seek_head() {
        let mut r = Cursor::new(file(true));
        assert_eq!(keyframes(&mut r).await, Some(vec![0.0, 10.0, 20.5]));
    }

    #[tokio::test]
    async fn no_index_without_a_seek_head() {
        let mut r = Cursor::new(file(false));
        assert_eq!(keyframes(&mut r).await, None);
    }

    #[tokio::test]
    async fn rejects_other_files() {
        let mut r = Cursor::new(vec![0u8; 4096]);
        assert_eq!(keyframes(&mut r).await, None);
    }
}
