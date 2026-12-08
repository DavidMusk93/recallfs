//! Resumable byte-range download with retries and an MP4 sanity gate.

use crate::progress::{human, Handle};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::{Client, Response};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Outcome {
    pub bytes: u64,
    pub skipped: bool,
}

/// Download `url` into `dest`, resuming from a leftover `.part` file.
///
/// The partial file survives failures, so a retry only re-fetches the missing
/// suffix instead of the whole video.
pub fn fetch(
    client: &Client,
    url: &str,
    dest: &Path,
    force: bool,
    retries: u32,
) -> Result<Outcome> {
    if dest.exists() && !force {
        let size = fs::metadata(dest)?.len();
        if size > 0 && verify_mp4(dest).is_ok() {
            return Ok(Outcome {
                bytes: size,
                skipped: true,
            });
        }
        // Broken leftover: start clean rather than appending to garbage.
        fs::remove_file(dest).ok();
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let part = part_path(dest);
    let label = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".into());

    let mut last_error: Option<anyhow::Error> = None;
    for attempt in 0..=retries {
        match attempt_once(client, url, &part, &label) {
            Ok(bytes) => {
                fs::rename(&part, dest)
                    .with_context(|| format!("rename {} -> {}", part.display(), dest.display()))?;
                verify_mp4(dest)?;
                return Ok(Outcome {
                    bytes,
                    skipped: false,
                });
            }
            Err(e) => {
                let resume_at = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                last_error = Some(e);
                if attempt < retries {
                    eprintln!(
                        "  retry {}/{} after error (resume at {}): {}",
                        attempt + 1,
                        retries,
                        human(resume_at),
                        last_error.as_ref().unwrap()
                    );
                    std::thread::sleep(Duration::from_millis(750 * (1 << attempt)));
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("download failed without an error")))
}

fn attempt_once(client: &Client, url: &str, part: &Path, label: &str) -> Result<u64> {
    let existing = fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let mut req = client.get(url);
    if existing > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
    }
    let resp = req.send().with_context(|| format!("GET {url}"))?;
    let status = resp.status();

    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        // Nothing left to fetch: the part file is already the whole body.
        return Ok(existing);
    }
    if !status.is_success() {
        bail!("HTTP {status} for {url}");
    }

    let resumed = status == reqwest::StatusCode::PARTIAL_CONTENT && existing > 0;
    let total = total_size(&resp, if resumed { Some(existing) } else { None });
    let mut file = if resumed {
        OpenOptions::new().append(true).open(part)?
    } else {
        File::create(part)?
    };
    let start_offset = if resumed { existing } else { 0 };
    if !resumed {
        file.set_len(0).ok();
    }

    let meter = Handle::new(label, total, start_offset);
    let mut reader = resp;
    let mut buf = vec![0u8; 256 * 1024];
    let mut written = start_offset;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        written += n as u64;
        meter.add(n as u64);
    }
    file.flush()?;
    file.sync_all()?;
    meter.finish();

    if let Some(total) = total {
        if written != total {
            bail!("short read: wrote {written} of {total} bytes");
        }
    }
    Ok(written)
}

fn total_size(resp: &Response, offset: Option<u64>) -> Option<u64> {
    if let Some(cr) = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
    {
        if let Some((_, total)) = cr.rsplit_once('/') {
            if let Ok(total) = total.trim().parse::<u64>() {
                return Some(total);
            }
        }
    }
    let len = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())?;
    Some(len + offset.unwrap_or(0))
}

pub fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    dest.with_file_name(name)
}

/// A file is accepted only when it carries an ISO-BMFF `ftyp` box close to the
/// head and is large enough to be a video, so a truncated or HTML error page
/// never lands in the drive.
pub fn verify_mp4(path: &Path) -> Result<()> {
    let size = fs::metadata(path)?.len();
    if size < 64 * 1024 {
        bail!("{} is only {} - refusing", path.display(), human(size));
    }
    let mut head = [0u8; 16];
    File::open(path)?.read_exact(&mut head)?;
    let brand_ok = &head[4..8] == b"ftyp";
    if !brand_ok {
        bail!("{} has no MP4 ftyp box", path.display());
    }
    Ok(())
}

/// HLS download: X advertises audio as a separate `EXT-X-MEDIA` group, so a
/// bare variant playlist has no sound. Hand ffmpeg a one-rendition master
/// playlist that pins the chosen video rendition to its audio group.
pub fn fetch_hls(
    rendition: &crate::twitter::HlsRendition,
    audio: Option<&crate::twitter::HlsAudio>,
    dest: &Path,
    proxy: Option<&str>,
    force: bool,
) -> Result<Outcome> {
    if dest.exists() && !force && verify_mp4(dest).is_ok() {
        return Ok(Outcome {
            bytes: fs::metadata(dest)?.len(),
            skipped: true,
        });
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let playlist = dest.with_extension("playlist.m3u8");
    let mut text = String::from("#EXTM3U\n#EXT-X-VERSION:6\n");
    let group = "audio";
    if let Some(audio) = audio {
        text.push_str(&format!(
            "#EXT-X-MEDIA:NAME=\"Audio\",TYPE=AUDIO,GROUP-ID=\"{group}\",AUTOSELECT=YES,DEFAULT=YES,URI=\"{}\"\n",
            audio.url
        ));
    }
    text.push_str(&format!(
        "#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={}x{}{}\n{}\n",
        rendition.bandwidth.max(1),
        rendition.height.unwrap_or(0),
        rendition.height.unwrap_or(0),
        if audio.is_some() {
            format!(",AUDIO=\"{group}\"")
        } else {
            String::new()
        },
        rendition.url
    ));
    fs::write(&playlist, &text)?;

    let part = part_path(dest);
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "warning",
        "-y",
        "-protocol_whitelist",
        "file,http,https,tcp,tls,crypto",
    ])
    .arg("-i")
    .arg(&playlist)
    .args(["-c", "copy", "-movflags", "+faststart", "-f", "mp4"])
    .arg(&part);
    if let Some(proxy) = proxy {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            cmd.env(key, proxy);
        }
    }
    let out = cmd
        .output()
        .context("ffmpeg is required for HLS renditions but could not be started")?;
    let _ = fs::remove_file(&playlist);
    if !out.status.success() {
        let _ = fs::remove_file(&part);
        bail!(
            "ffmpeg failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    fs::rename(&part, dest)?;
    verify_mp4(dest)?;
    Ok(Outcome {
        bytes: fs::metadata(dest)?.len(),
        skipped: false,
    })
}

/// A measurement taken from the artifact itself (never the API's ladder label).
#[derive(Debug, Clone, PartialEq)]
pub struct Measured {
    pub width: u32,
    pub height: u32,
    pub bitrate_bps: u64,
    /// Which probe produced the numbers: `ffprobe` or the built-in `mp4` walk.
    pub source: &'static str,
}

impl std::fmt::Display for Measured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}x{} @ {:.2} Mbps",
            self.width,
            self.height,
            self.bitrate_bps as f64 / 1_000_000.0
        )
    }
}

/// Measured quality of the file on disk, e.g. `1280x720 @ 1.03 Mbps`.
///
/// `ffprobe` is used when it exists; otherwise the built-in ISO-BMFF walk in
/// [`crate::mp4`] reads the video track's dimensions and the movie duration, so
/// a host without ffmpeg still gets real numbers instead of a nominal label.
/// Only when both fail is `None` returned.
pub fn probe_media(path: &Path) -> Option<Measured> {
    probe_ffprobe(path).or_else(|| probe_builtin(path))
}

/// Convenience wrapper for call sites that only print the number.
pub fn probe_quality(path: &Path) -> Option<String> {
    probe_media(path).map(|m| m.to_string())
}

fn probe_builtin(path: &Path) -> Option<Measured> {
    let probe = crate::mp4::probe_file(path)?;
    let bytes = fs::metadata(path).ok()?.len();
    Some(Measured {
        width: probe.width,
        height: probe.height,
        bitrate_bps: (bytes as f64 * 8.0 / probe.duration_s) as u64,
        source: "mp4",
    })
}

fn probe_ffprobe(path: &Path) -> Option<Measured> {
    let dims = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let dims = String::from_utf8_lossy(&dims.stdout).trim().to_string();
    let (w, h) = dims.split_once(',')?;
    let w: u32 = w.trim().parse().ok()?;
    let h: u32 = h.trim().parse().ok()?;
    let rate = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=bit_rate",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    Some(Measured {
        width: w,
        height: h,
        bitrate_bps: rate,
        source: "ffprobe",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("videodl-test-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn part_path_appends_suffix() {
        assert_eq!(
            part_path(Path::new("/a/b.mp4")),
            PathBuf::from("/a/b.mp4.part")
        );
    }

    #[test]
    fn verify_rejects_tiny_and_html_files() {
        let dir = tmpdir("verify");
        let small = dir.join("small.mp4");
        fs::write(&small, b"ftyp").unwrap();
        assert!(verify_mp4(&small).is_err());

        let html = dir.join("page.mp4");
        let mut f = File::create(&html).unwrap();
        f.write_all(&vec![b'x'; 200 * 1024]).unwrap();
        assert!(verify_mp4(&html).is_err());

        let ok = dir.join("ok.mp4");
        let mut f = File::create(&ok).unwrap();
        f.write_all(&[0, 0, 0, 32]).unwrap();
        f.write_all(b"ftypisom").unwrap();
        f.write_all(&vec![0u8; 200 * 1024]).unwrap();
        assert!(verify_mp4(&ok).is_ok());
        fs::remove_dir_all(&dir).ok();
    }
}
