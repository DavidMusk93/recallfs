//! Minimal ISO-BMFF probe: video track dimensions + `moov/mvhd` duration.
//!
//! `ffprobe` is the preferred source of measured quality, but it is not
//! installed everywhere (and the HLS path needs `ffmpeg` anyway), so the
//! summary must not silently fall back to the API's nominal ladder label when
//! the binary is missing. Everything needed for an honest measurement --
//! track width/height and the movie timescale/duration -- lives in the `moov`
//! box, which is small and cheap to parse.
//!
//! ```text
//! ftyp | mdat (video bytes) | moov
//!                              |- mvhd : timescale, duration
//!                              |- trak - tkhd : 16.16 width/height
//!                              |        - mdia - hdlr : handler == 'vide'
//!                              `- trak (audio, width/height == 0)
//! ```

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Cap on the `moov` payload we are willing to buffer; real ones are KiBs.
const MAX_MOOV_BYTES: u64 = 128 << 20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    pub duration_s: f64,
}

/// Probe a file on disk. `None` when it is not a parseable MP4 or carries no
/// usable video track, so callers can distinguish "not measured" from a real
/// number instead of printing a label as if it were measured.
pub fn probe_file(path: &Path) -> Option<Probe> {
    let mut file = File::open(path).ok()?;
    let moov = read_top_level(&mut file, *b"moov")?;
    let probe = parse_moov(&moov)?;
    if probe.width == 0 || probe.height == 0 || probe.duration_s <= 0.0 {
        return None;
    }
    Some(probe)
}

/// Walk top-level boxes and return the payload of the first `want` box.
fn read_top_level(file: &mut File, want: [u8; 4]) -> Option<Vec<u8>> {
    let len = file.metadata().ok()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head).ok()?;
        let mut size = u32::from_be_bytes(head[0..4].try_into().ok()?) as u64;
        let kind: [u8; 4] = head[4..8].try_into().ok()?;
        let mut header = 8u64;
        if size == 1 {
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext).ok()?;
            size = u64::from_be_bytes(ext);
            header = 16;
        } else if size == 0 {
            // Box extends to end of file.
            size = len - pos;
        }
        if size < header || pos + size > len {
            return None;
        }
        if kind == want {
            let payload = size - header;
            if payload > MAX_MOOV_BYTES {
                return None;
            }
            let mut buf = vec![0u8; payload as usize];
            file.read_exact(&mut buf).ok()?;
            return Some(buf);
        }
        pos += size;
    }
    None
}

/// Split a box payload into `(kind, body)` pairs; stops at the first malformed
/// header instead of trusting a bogus length.
fn boxes(buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let size = u32::from_be_bytes([
            buf[pos],
            buf[pos + 1],
            buf[pos + 2],
            buf[pos + 3],
        ]) as usize;
        let mut kind = [0u8; 4];
        kind.copy_from_slice(&buf[pos + 4..pos + 8]);
        let header = 8usize;
        if size < header || pos + size > buf.len() {
            break;
        }
        out.push((kind, &buf[pos + header..pos + size]));
        pos += size;
    }
    out
}

fn parse_moov(moov: &[u8]) -> Option<Probe> {
    let mut timescale = 0u32;
    let mut duration = 0u64;
    let mut best: Option<(u32, u32)> = None;
    for (kind, body) in boxes(moov) {
        match &kind {
            b"mvhd" => {
                let (ts, dur) = parse_mvhd(body)?;
                if ts > 0 {
                    timescale = ts;
                    duration = dur;
                }
            }
            b"trak" => {
                if let Some((w, h)) = parse_trak(body) {
                    let better = match best {
                        Some((bw, bh)) => (w as u64) * (h as u64) > (bw as u64) * (bh as u64),
                        None => true,
                    };
                    if better {
                        best = Some((w, h));
                    }
                }
            }
            _ => {}
        }
    }
    let (width, height) = best?;
    if timescale == 0 {
        return None;
    }
    Some(Probe {
        width,
        height,
        duration_s: duration as f64 / timescale as f64,
    })
}

fn parse_mvhd(body: &[u8]) -> Option<(u32, u64)> {
    let version = *body.first()?;
    let (ts_at, dur_at) = if version == 1 { (20, 24) } else { (12, 16) };
    let timescale = read_u32(body, ts_at)?;
    let duration = if version == 1 {
        read_u64(body, dur_at)?
    } else {
        read_u32(body, dur_at)? as u64
    };
    Some((timescale, duration))
}

/// Only video tracks contribute dimensions; audio tracks report 0x0 and would
/// otherwise win the "largest track" comparison by accident.
fn parse_trak(trak: &[u8]) -> Option<(u32, u32)> {
    let mut is_video = false;
    let mut dims = None;
    for (kind, body) in boxes(trak) {
        match &kind {
            b"mdia" => {
                for (k, b) in boxes(body) {
                    if &k == b"hdlr" && b.len() >= 12 && &b[8..12] == b"vide" {
                        is_video = true;
                    }
                }
            }
            b"tkhd" => dims = parse_tkhd(body),
            _ => {}
        }
    }
    match (is_video, dims) {
        (true, Some((w, h))) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

/// `tkhd` stores width/height as 16.16 fixed point after a 52-byte tail
/// (reserved, layer, alternate group, volume, matrix).
fn parse_tkhd(body: &[u8]) -> Option<(u32, u32)> {
    let version = *body.first()?;
    // 4 bytes of version/flags, then creation..duration (20 bytes for v0,
    // 32 for v1), then the 52-byte tail, then width/height.
    let at = 4 + if version == 1 { 32 } else { 20 } + 52;
    let width = read_u32(body, at)? >> 16;
    let height = read_u32(body, at + 4)? >> 16;
    Some((width, height))
}

fn read_u32(buf: &[u8], at: usize) -> Option<u32> {
    let slice = buf.get(at..at + 4)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?))
}

fn read_u64(buf: &[u8], at: usize) -> Option<u64> {
    let slice = buf.get(at..at + 8)?;
    Some(u64::from_be_bytes(slice.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut body = vec![0u8; 4]; // version + flags
        body.extend_from_slice(&0u32.to_be_bytes()); // creation
        body.extend_from_slice(&0u32.to_be_bytes()); // modification
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
        body.resize(100, 0);
        boxed(b"mvhd", &body)
    }

    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut body = vec![1u8, 0, 0, 0];
        body.extend_from_slice(&0u64.to_be_bytes());
        body.extend_from_slice(&0u64.to_be_bytes());
        body.extend_from_slice(&timescale.to_be_bytes());
        body.extend_from_slice(&duration.to_be_bytes());
        body.resize(112, 0);
        boxed(b"mvhd", &body)
    }

    fn tkhd(version: u8, width: u32, height: u32) -> Vec<u8> {
        let mut body = vec![version, 0, 0, 0];
        if version == 1 {
            body.extend_from_slice(&[0u8; 32]);
        } else {
            body.extend_from_slice(&[0u8; 20]);
        }
        body.extend_from_slice(&[0u8; 52]);
        body.extend_from_slice(&(width << 16).to_be_bytes());
        body.extend_from_slice(&(height << 16).to_be_bytes());
        boxed(b"tkhd", &body)
    }

    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut body = vec![0u8; 8];
        body.extend_from_slice(handler);
        body.extend_from_slice(&[0u8; 12]);
        boxed(b"hdlr", &body)
    }

    fn trak(handler: &[u8; 4], version: u8, w: u32, h: u32) -> Vec<u8> {
        let mut payload = tkhd(version, w, h);
        payload.extend(boxed(b"mdia", &hdlr(handler)));
        boxed(b"trak", &payload)
    }

    fn moov(timescale: u32, duration: u32, tracks: &[(&[u8; 4], u8, u32, u32)]) -> Vec<u8> {
        let mut payload = mvhd_v0(timescale, duration);
        for (handler, version, w, h) in tracks {
            payload.extend(trak(handler, *version, *w, *h));
        }
        boxed(b"moov", &payload)
    }

    fn write_tmp(name: &str, parts: &[Vec<u8>]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "videodl-mp4-{name}-{}.mp4",
            std::process::id()
        ));
        let mut f = File::create(&path).unwrap();
        for p in parts {
            f.write_all(p).unwrap();
        }
        f.flush().unwrap();
        path
    }

    #[test]
    fn reads_video_track_and_movie_duration() {
        let ftyp = boxed(b"ftyp", b"isom\0\0\x02\0isomavc1");
        let mdat = boxed(b"mdat", &[0u8; 64]);
        let moov = moov(
            600,
            600 * 105,
            &[(b"vide", 0, 1280, 720), (b"soun", 0, 0, 0)],
        );
        let path = write_tmp("basic", &[ftyp, mdat, moov]);
        let probe = probe_file(&path).expect("probe");
        std::fs::remove_file(&path).ok();
        assert_eq!(probe.width, 1280);
        assert_eq!(probe.height, 720);
        assert!((probe.duration_s - 105.0).abs() < 1e-9);
    }

    #[test]
    fn picks_video_track_over_audio() {
        let moov = moov(1000, 45_000, &[(b"soun", 0, 0, 0), (b"vide", 0, 640, 360)]);
        let path = write_tmp("audio-first", &[moov]);
        let probe = probe_file(&path).expect("probe");
        std::fs::remove_file(&path).ok();
        assert_eq!((probe.width, probe.height), (640, 360));
    }

    #[test]
    fn handles_version1_headers() {
        let mut payload = mvhd_v1(90_000, 90_000 * 12);
        payload.extend(trak(b"vide", 1, 1920, 1080));
        let path = write_tmp("v1", &[boxed(b"moov", &payload)]);
        let probe = probe_file(&path).expect("probe");
        std::fs::remove_file(&path).ok();
        assert_eq!((probe.width, probe.height), (1920, 1080));
        assert!((probe.duration_s - 12.0).abs() < 1e-9);
    }

    #[test]
    fn skips_64bit_largesize_boxes() {
        // Top-level `moov` written with size==1 + a 64-bit largesize field.
        let inner = moov(600, 600, &[(b"vide", 0, 1280, 720)]);
        let payload = &inner[8..];
        let mut large = Vec::new();
        large.extend_from_slice(&1u32.to_be_bytes());
        large.extend_from_slice(b"moov");
        large.extend_from_slice(&((payload.len() as u64 + 16).to_be_bytes()));
        large.extend_from_slice(payload);
        let path = write_tmp("largesize", &[boxed(b"ftyp", b"isom"), large]);
        let probe = probe_file(&path).expect("probe");
        std::fs::remove_file(&path).ok();
        assert_eq!((probe.width, probe.height), (1280, 720));
        assert!((probe.duration_s - 1.0).abs() < 1e-9);
    }

    #[test]
    fn rejects_garbage_without_moov() {
        let path = write_tmp("garbage", &[boxed(b"ftyp", b"isom"), vec![0xde; 32]]);
        assert!(probe_file(&path).is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn ignores_audio_only_movies_for_dimensions() {
        let path = write_tmp("audio-only", &[moov(600, 600, &[(b"soun", 0, 0, 0)])]);
        assert!(probe_file(&path).is_none());
        std::fs::remove_file(&path).ok();
    }
}
