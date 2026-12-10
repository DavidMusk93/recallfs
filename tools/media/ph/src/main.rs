//! Download one public PH video as a progressive MP4.
//!
//! The page `flashvars` carries a `/video/get_media` token URL. That endpoint
//! answers `[]` anonymously: it needs the session cookies set by the page fetch
//! (`sessid`, `ss`, `ua`, ...) plus the age-gate and `platform=pc` cookies. The
//! returned ladder holds signed `ev.phncdn.com` MP4 URLs (single file, AAC
//! muxed) bound to the exit IP and a short validity window. The HLS master
//! m3u8s from the same flashvars stay 410 even with the full cookie jar, so the
//! progressive path is the only one used here.
//!
//! Accepts a `view_video.php?viewkey=…` URL, any pasted text containing one, or
//! a bare viewkey token. Downloads land in `~/Downloads/avs` like the douyin
//! applet; the height suffix is the rendition that actually got picked.

use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/155.0.0.0 Safari/537.36";
// These go on top of whatever the page sets; without them the get_media call
// answers `[]` and the page may hide the player behind the age gate.
const AGE_COOKIE: &str = "age_verified=1; accessAgeDisclaimerPH=1; accessAgeDisclaimerUK=1; accessPH=1; platform=pc";

fn main() {
    if let Err(err) = run() {
        eprintln!("ph-dl: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--self-test") {
        self_test()?;
        println!("self-test ok");
        return Ok(());
    }

    let mut input = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut max_height: u32 = 1080;
    let mut proxy = env::var("PH_PROXY").ok().filter(|p| !p.is_empty());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                i += 1;
                out_dir = Some(PathBuf::from(args.get(i).ok_or("`-o` 缺少路径")?));
            }
            "--max-height" => {
                i += 1;
                max_height = args
                    .get(i)
                    .ok_or("`--max-height` 缺少数字")?
                    .parse()
                    .map_err(|_| "`--max-height` 不是整数")?;
            }
            "--proxy" => {
                i += 1;
                proxy = Some(args.get(i).ok_or("`--proxy` 缺少地址")?.to_string());
            }
            "--help" | "-h" => {
                println!("用法: ph-dl <URL|含 URL 文本|viewkey> [-o 目录] [--max-height 1080] [--proxy 地址]");
                return Ok(());
            }
            other if other.starts_with('-') => return Err(format!("未知参数 {other}")),
            other => input = Some(other.to_string()),
        }
        i += 1;
    }
    let input = input.ok_or(
        "用法: ph-dl <URL|含 URL 文本|viewkey> [-o 目录] [--max-height 1080] [--proxy 地址]",
    )?;

    let tmp = TempDir::new()?;
    let proxy = proxy.as_deref();

    // 1. Page + session cookies.
    let page_url = view_url(&input);
    let jar = tmp.path.join("cookies.txt");
    let page_path = tmp.path.join("page.html");
    fetch_page(&page_url, &page_path, &jar, proxy)?;

    // 2. flashvars: title / duration / get_media token.
    let page = fs::read_to_string(&page_path).map_err(|e| e.to_string())?;
    if !page.contains("flashvars_") {
        return Err("页面里没有 flashvars，可能被反爬拦截（RNKEY）或视频不存在；稍后重试".into());
    }
    let title = video_title(&page);
    let duration = flashvars_num(&page, "video_duration").unwrap_or(0);
    let get_media = get_media_url(&page)
        .ok_or("页面里没有 get_media token URL，视频可能是付费/私有内容")?;

    // 3. Signed progressive ladder; needs the page session cookie jar.
    let ladder_path = tmp.path.join("ladder.json");
    let mut args = vec![
        "-sS".into(),
        "--fail".into(),
        "-A".into(),
        UA.into(),
        "-e".into(),
        page_url.clone(),
        "-b".into(),
        jar.display().to_string(),
        "-b".into(),
        AGE_COOKIE.into(),
        "-H".into(),
        "Accept: application/json".into(),
        "--max-time".into(),
        "60".into(),
    ];
    if let Some(p) = proxy {
        args.extend(["-x".into(), p.to_string()]);
    }
    args.push(get_media.clone());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, stdout, stderr) = run_cmd("curl", &refs)?;
    if code != 0 {
        return Err(format!("get_media curl {code}: {}", stderr.trim()));
    }
    fs::write(&ladder_path, stdout).map_err(|e| e.to_string())?;
    let ladder = fs::read_to_string(&ladder_path).map_err(|e| e.to_string())?;
    let mut items = parse_ladder(&ladder);
    if items.is_empty() {
        return Err(
            "get_media 返回空清晰度列表：会话 cookie 没有生效，重新取页一次再试".into(),
        );
    }
    items.retain(|it| !it.url.ends_with(".m3u8"));
    items.sort_by(|a, b| b.height.cmp(&a.height));
    println!(
        "清晰度档位: {}",
        items
            .iter()
            .map(|it| format!("{}p", it.height))
            .collect::<Vec<_>>()
            .join("/")
    );

    // 4. Probe the top rendition that fits the cap; the tkhd measurement is
    //    the truth, the ladder label is just a hint.
    let referer = page_url.clone();
    let mut chosen: Option<(LadderItem, u32, u64)> = None;
    for it in &items {
        if it.height > max_height {
            continue;
        }
        let (total, h) = probe_height(&it.url, &tmp.path, &referer, proxy)?;
        let h = if h > 0 { h } else { it.height };
        if h > max_height {
            eprintln!("ph-dl: {}p 实测 {}p，超过上限，看下一档", it.height, h);
            continue;
        }
        chosen = Some((LadderItem { url: it.url.clone(), height: it.height }, h, total));
        break;
    }
    let (item, height, total) =
        chosen.ok_or(format!("没有 ≤{max_height}p 的清晰度档位"))?;

    // 5. Resumable download into ~/Downloads/avs.
    let dir = out_dir.unwrap_or_else(default_out_dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dest = dir.join(format!(
        "{}-{}-{}p.mp4",
        file_title(&title),
        view_key_of(&input).unwrap_or_else(|| "video".into()),
        height
    ));
    let part = dest.with_extension("mp4.part");
    println!(
        "下载 {}p {}（{}，{}）",
        height,
        fmt_duration(duration),
        title,
        fmt_bytes_opt(total)
    );
    download(&item.url, &part, &referer, proxy, total)?;
    let bytes = fs::metadata(&part).map_err(|e| e.to_string())?.len();
    if bytes < 64 * 1024 {
        let _ = fs::remove_file(&part);
        return Err(format!("下载体积 {bytes} bytes 太小，疑似错误页，已删除"));
    }
    fs::rename(&part, &dest).map_err(|e| e.to_string())?;
    let (w, h) = read_mp4_size(&dest)?.unwrap_or((0, 0));
    println!("{}x{}  {bytes} bytes", w, h);
    println!("{}", dest.display());
    Ok(())
}

// ---------------------------------------------------------------- inputs ---

/// Build the canonical page URL from any accepted input shape.
fn view_url(input: &str) -> String {
    if let Some(key) = view_key_of(input) {
        return format!("https://www.pornhub.com/view_video.php?viewkey={key}");
    }
    if input.contains("http") {
        return url_in_text(input).unwrap_or_else(|| input.to_string());
    }
    format!("https://www.pornhub.com/view_video.php?viewkey={}", input.trim())
}

/// Pull the viewkey out of a URL, pasted text, or a bare token.
fn view_key_of(input: &str) -> Option<String> {
    let mut rest = input;
    while let Some(rel) = rest.find("viewkey=") {
        let start = rel + "viewkey=".len();
        rest = &rest[start..];
        let key: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        if !key.is_empty() {
            return Some(key);
        }
    }
    let trimmed = input.trim();
    if trimmed.len() >= 6
        && trimmed.chars().all(|c| c.is_ascii_alphanumeric())
        && !trimmed.contains("http")
    {
        return Some(trimmed.to_string());
    }
    None
}

/// First `http(s)://` token in a pasted message.
fn url_in_text(input: &str) -> Option<String> {
    for (i, _) in input.match_indices("http") {
        let rest = &input[i..];
        if !rest.starts_with("http://") && !rest.starts_with("https://") {
            continue;
        }
        let url: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
            .collect();
        if !url.is_empty() {
            return Some(url);
        }
    }
    None
}

// ---------------------------------------------------------------- page -----

fn fetch_page(url: &str, dest: &Path, jar: &Path, proxy: Option<&str>) -> Result<(), String> {
    let mut args = vec![
        "-sS".into(),
        "-L".into(),
        "--fail".into(),
        "-A".into(),
        UA.into(),
        "-c".into(),
        jar.display().to_string(),
        "-b".into(),
        AGE_COOKIE.into(),
        "-o".into(),
        dest.display().to_string(),
        "--max-time".into(),
        "90".into(),
    ];
    if let Some(p) = proxy {
        args.extend(["-x".into(), p.to_string()]);
    }
    args.push(url.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, _, stderr) = run_cmd("curl", &refs)?;
    if code != 0 {
        return Err(format!("页面 curl {code}: {}", stderr.trim()));
    }
    Ok(())
}

/// `video_title` from flashvars, og:title as fallback, entities decoded.
fn video_title(page: &str) -> String {
    if let Some(raw) = json_string_value_after(page, "\"video_title\":\"") {
        return decode_entities(&raw);
    }
    if let Some(rest) = page.find("property=\"og:title\"") {
        if let Some(content) = page[rest..].find("content=\"") {
            let tail = &page[rest + content + "content=\"".len()..];
            let raw: String = tail.chars().take_while(|c| *c != '"').collect();
            return decode_entities(&raw);
        }
    }
    "ph".into()
}

fn flashvars_num(page: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\":");
    let rel = page.find(&pat)?;
    let tail = page[rel + pat.len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>();
    tail.parse().ok()
}

/// The `format:"mp4"` remote entry in flashvars points at
/// `/video/get_media?s=<token>&v=<viewkey>&e=0&t=p`.
fn get_media_url(page: &str) -> Option<String> {
    let mut rest = page;
    while let Some(rel) = rest.find("\"format\":\"mp4\"") {
        let tail = &rest[rel..];
        if let Some(raw) = json_string_value_after(tail, "\"videoUrl\":\"") {
            let url = decode_entities(&raw);
            if url.contains("get_media") {
                return Some(url);
            }
        }
        rest = tail;
    }
    None
}

// --------------------------------------------------------------- ladder ---

struct LadderItem {
    url: String,
    height: u32,
}

/// Parse `{...,"videoUrl":"...","quality":"1080",...}` entries out of the
/// get_media JSON. Heights come from the `quality`/`height` field following the
/// URL; the filename (`1080P_4000K_…`) is the last-resort fallback.
fn parse_ladder(json: &str) -> Vec<LadderItem> {
    let mut out = Vec::new();
    let mut rest = json;
    while let Some(rel) = rest.find("\"videoUrl\":\"") {
        let tail = &rest[rel + "\"videoUrl\":\"".len()..];
        let Some((raw, used)) = parse_json_string(tail) else {
            break;
        };
        let url = decode_entities(&raw);
        let after = &tail[used..tail.len().min(used + 200)];
        let mut height = after
            .find("\"quality\":\"")
            .and_then(|q| {
                let t = &after[q + "\"quality\":\"".len()..];
                let digits: String =
                    t.chars().take_while(|c| c.is_ascii_digit()).collect();
                digits.parse::<u32>().ok()
            })
            .or_else(|| {
                after.find("\"height\":").and_then(|q| {
                    let t = &after[q + "\"height\":".len()..];
                    let digits: String =
                        t.chars().take_while(|c| c.is_ascii_digit()).collect();
                    digits.parse::<u32>().ok()
                })
            })
            .unwrap_or_else(|| height_from_filename(&url).unwrap_or(0));
        if height == 0 {
            height = 1;
        }
        out.push(LadderItem { url, height });
        rest = &tail[used..];
    }
    out
}

fn height_from_filename(url: &str) -> Option<u32> {
    let name = url.rsplit('/').next()?;
    let stem = name.split('?').next()?;
    let digits: String = stem
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let h = digits.parse::<u32>().ok()?;
    (stem[digits.len()..].starts_with('P')).then_some(h)
}

// --------------------------------------------------------------- network ---

/// Range-probe a signed URL: 2 MiB is enough for `ftyp` + `moov` head, and the
/// `content-range` total tells us the final size without downloading it.
fn probe_height(
    url: &str,
    dir: &Path,
    referer: &str,
    proxy: Option<&str>,
) -> Result<(u64, u32), String> {
    let head = dir.join("probe.bin");
    let headers = dir.join("probe.hdr");
    let mut args = vec![
        "-sS".into(),
        "--fail".into(),
        "--range".into(),
        "0-2097151".into(),
        "--dump-header".into(),
        headers.display().to_string(),
        "--output".into(),
        head.display().to_string(),
        "-A".into(),
        UA.into(),
        "-e".into(),
        referer.into(),
        "--max-time".into(),
        "60".into(),
    ];
    if let Some(p) = proxy {
        args.extend(["-x".into(), p.to_string()]);
    }
    args.push(url.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, _, stderr) = run_cmd("curl", &refs)?;
    if code != 0 {
        return Err(format!("探针 curl {code}: {}", stderr.trim()));
    }
    let total = fs::read_to_string(&headers)
        .map_err(|e| e.to_string())?
        .lines()
        .filter(|l| l.to_ascii_lowercase().starts_with("content-range:"))
        .rev()
        .next()
        .and_then(|l| l.rsplit('/').next().map(|s| s.trim().to_string()))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let buf = fs::read(&head).map_err(|e| e.to_string())?;
    let h = tkhd_size(&buf).map(|(_, h)| h).unwrap_or(0);
    let _ = fs::remove_file(&head);
    Ok((total, h))
}

/// Full download with curl resume; a completed `.part` is renamed by the caller.
/// curl runs detached and the `.part` size is polled every 10s so the user gets
/// a steady progress line instead of minutes of silence.
fn download(url: &str, dest: &Path, referer: &str, proxy: Option<&str>, total: u64) -> Result<(), String> {
    use std::process::Stdio;
    use std::thread;
    use std::time::Instant;

    let mut args = vec![
        "-sS".into(),
        "--fail".into(),
        "-C".into(),
        "-".into(),
        "--retry".into(),
        "5".into(),
        "--retry-delay".into(),
        "2".into(),
        "-A".into(),
        UA.into(),
        "-e".into(),
        referer.into(),
        "-o".into(),
        dest.display().to_string(),
    ];
    if let Some(p) = proxy {
        args.extend(["-x".into(), p.to_string()]);
    }
    args.push(url.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();

    let start = Instant::now();
    let mut child = Command::new("curl")
        .args(&refs)
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| format!("无法运行 curl: {e}"))?;
    let stderr = child.stderr.take();
    let mut last = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    let mut status;
    loop {
        thread::sleep(std::time::Duration::from_secs(10));
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => {
                let bytes = fs::metadata(dest).map(|m| m.len()).unwrap_or(last);
                print_progress(start, bytes, last, total);
                last = bytes;
            }
            Err(e) => {
                let _ = child.kill();
                return Err(format!("curl wait: {e}（.part 已保留可续传）"));
            }
        }
    }
    if let Some(mut pipe) = stderr {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let msg = String::from_utf8_lossy(&buf).trim().to_string();
        if !msg.is_empty() {
            eprintln!("curl: {msg}");
        }
    }
    let code = status.take().unwrap().code().unwrap_or(1);
    // Final line replaces the last in-flight progress tick.
    let bytes = fs::metadata(dest).map(|m| m.len()).unwrap_or(last);
    print_progress(start, bytes, last, total);
    println!();
    if code != 0 {
        return Err(format!("下载 curl {code}（.part 已保留可续传）"));
    }
    Ok(())
}

/// One progress tick: elapsed, downloaded, percent (when the total is known)
/// and the 10s-window speed. On a terminal each tick rewrites one line via
/// `\r`; when stderr is redirected (pipe/file) every tick is its own newline
/// line so logs stay readable.
fn print_progress(start: std::time::Instant, bytes: u64, last: u64, total: u64) {
    use std::io::IsTerminal;
    let e = start.elapsed().as_secs();
    let speed = (bytes.saturating_sub(last)) as f64 / 10.0 / (1024.0 * 1024.0);
    let speed_str = if e >= 10 { format!("{speed:5.1} MiB/s") } else { "      --".into() };
    let body = if total > 0 {
        let pct = (bytes.min(total) as f64 / total as f64 * 100.0) as u32;
        format!(
            "{}/{} ({}%)",
            fmt_bytes(bytes),
            fmt_bytes(total),
            pct
        )
    } else {
        fmt_bytes(bytes)
    };
    let line = format!(
        "[{:02}:{:02}:{:02}] {}  {}",
        e / 3600,
        e / 60 % 60,
        e % 60,
        body,
        speed_str
    );
    if std::io::stderr().is_terminal() {
        eprint!("\r{line}   ");
    } else {
        eprintln!("{line}");
    }
    let _ = std::io::stderr().flush();
}

fn fmt_bytes(n: u64) -> String {
    let m = n as f64 / (1024.0 * 1024.0);
    if m >= 1024.0 {
        format!("{:.2} GiB", m / 1024.0)
    } else {
        format!("{:.1} MiB", m)
    }
}

fn fmt_bytes_opt(total: u64) -> String {
    if total > 0 {
        format!("共 {}", fmt_bytes(total))
    } else {
        "大小未知".into()
    }
}

// ---------------------------------------------------------------- mp4 -----

fn read_mp4_size(path: &Path) -> Result<Option<(u32, u32)>, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    (&mut file)
        .take(2 * 1024 * 1024)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if let Some(wh) = tkhd_size(&buf) {
        return Ok(Some(wh));
    }
    let len = fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > 2 * 1024 * 1024 {
        let start = len - 2 * 1024 * 1024;
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
        let mut tail = Vec::new();
        (&mut file)
            .take(2 * 1024 * 1024)
            .read_to_end(&mut tail)
            .map_err(|e| e.to_string())?;
        if let Some(wh) = tkhd_size(&tail) {
            return Ok(Some(wh));
        }
    }
    Ok(None)
}

/// Largest `tkhd` width/height in an ISO-BMFF byte stream; handles version 0
/// and 1 headers. The tkhd box layout differs by version, hence the two arms.
fn tkhd_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut best = None;
    let mut start = 0;
    while let Some(rel) = data[start..].windows(4).position(|w| w == b"tkhd") {
        let i = start + rel;
        if data.len() >= i + 88 && data[i + 4] == 0 {
            let w = u32::from_be_bytes(data[i + 80..i + 84].try_into().ok()?) >> 16;
            let h = u32::from_be_bytes(data[i + 84..i + 88].try_into().ok()?) >> 16;
            if w > 0 && h > 0 && best.map(|(bw, bh)| w * h > bw * bh).unwrap_or(true) {
                best = Some((w, h));
            }
        } else if data.len() >= i + 100 && data[i + 4] == 1 {
            let w = u32::from_be_bytes(data[i + 92..i + 96].try_into().ok()?) >> 16;
            let h = u32::from_be_bytes(data[i + 96..i + 100].try_into().ok()?) >> 16;
            if w > 0 && h > 0 && best.map(|(bw, bh)| w * h > bw * bh).unwrap_or(true) {
                best = Some((w, h));
            }
        }
        start = i + 4;
    }
    best
}

// -------------------------------------------------------------- parsing ---

fn json_string_value_after<'a>(hay: &'a str, pat: &str) -> Option<String> {
    let mut rest = hay;
    while let Some(rel) = rest.find(pat) {
        rest = &rest[rel + pat.len()..];
        let Some((value, _)) = parse_json_string(rest) else {
            continue;
        };
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

/// Minimal JSON string scanner starting after an opening quote; returns the
/// decoded value and how many source bytes it consumed.
fn parse_json_string(input: &str) -> Option<(String, usize)> {
    let b = input.as_bytes();
    let mut i = 0;
    let mut out = String::new();
    while i < b.len() {
        match b[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= b.len() {
                    return None;
                }
                match b[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if i + 5 > b.len() {
                            return None;
                        }
                        let hex = std::str::from_utf8(&b[i + 1..i + 5]).ok()?;
                        let cp = u32::from_str_radix(hex, 16).ok()?;
                        out.push(char::from_u32(cp)?);
                        i += 4;
                    }
                    c => out.push(c as char),
                }
                i += 1;
            }
            _ => {
                let rest = std::str::from_utf8(&b[i..]).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

/// Decode the handful of HTML entities PH uses in titles.
fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let tail = &input[i..];
            let mut handled = false;
            for (ent, ch) in [
                ("&amp;", '&'),
                ("&lt;", '<'),
                ("&gt;", '>'),
                ("&quot;", '"'),
                ("&#039;", '\''),
                ("&#x27;", '\''),
                ("&apos;", '\''),
                ("&nbsp;", ' '),
            ] {
                if let Some(body) = tail.strip_prefix(ent) {
                    out.push(ch);
                    i = input.len() - body.len();
                    handled = true;
                    break;
                }
            }
            if handled {
                continue;
            }
            // Numeric forms: &#123; / &#x1F;
            if let Some(rest) = tail.strip_prefix("&#x") {
                let end = rest.find(';');
                if let Some(end) = end {
                    if let Ok(cp) = u32::from_str_radix(&rest[..end], 16) {
                        if let Some(c) = char::from_u32(cp) {
                            out.push(c);
                            i += 3 + end + 1;
                            continue;
                        }
                    }
                }
            }
            if let Some(rest) = tail.strip_prefix("&#") {
                let end = rest.find(';');
                if let Some(end) = end {
                    if let Ok(cp) = rest[..end].parse::<u32>() {
                        if let Some(c) = char::from_u32(cp) {
                            out.push(c);
                            i += 2 + end + 1;
                            continue;
                        }
                    }
                }
            }
        }
        let rest = std::str::from_utf8(&bytes[i..]).unwrap_or("?");
        let ch = rest.chars().next().unwrap_or('?');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// --------------------------------------------------------------- output ---

/// Downloads land in `~/Downloads/avs` so they are findable in Finder.
fn default_out_dir() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Downloads").join("avs")
}

/// Sanitize a title into a filename stem, PH-style titles keep their
/// punctuation with entity decoding already applied.
fn file_title(title: &str) -> String {
    let raw: String = title.trim().chars().take(60).collect();
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim().to_string();
    if cleaned.is_empty() {
        "ph".into()
    } else {
        cleaned
    }
}

fn fmt_duration(secs: u64) -> String {
    if secs == 0 {
        return "时长未知".into();
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
}

// ------------------------------------------------------------- plumbing ---

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self, String> {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let path = env::temp_dir().join(format!("ph-dl-{n}"));
        fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_cmd(bin: &str, args: &[&str]) -> Result<(i32, String, String), String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("无法运行 {bin}: {e}"))?;
    let code = out.status.code().unwrap_or(1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    Ok((code, stdout, stderr))
}

// ------------------------------------------------------------ self-test ---

fn self_test() -> Result<(), String> {
    let url = "https://www.pornhub.com/view_video.php?viewkey=662a3aa6cc7cb";
    if view_key_of(url).as_deref() != Some("662a3aa6cc7cb") {
        return Err("viewkey(url)".into());
    }
    let pasted = "Look at this https://www.pornhub.com/view_video.php?viewkey=ph5af5fef7c2aa7 enjoy";
    if view_key_of(pasted).as_deref() != Some("ph5af5fef7c2aa7") {
        return Err("viewkey(pasted)".into());
    }
    if view_key_of("662a3aa6cc7cb").as_deref() != Some("662a3aa6cc7cb") {
        return Err("viewkey(bare)".into());
    }
    if view_key_of("hello world").is_some() {
        return Err("viewkey(non token)".into());
    }
    if view_url(pasted) != "https://www.pornhub.com/view_video.php?viewkey=ph5af5fef7c2aa7" {
        return Err("view_url(pasted)".into());
    }

    let page = r#"
    var flashvars_451565681 = {
      "video_title":"Sample title with an &amp; entity and &#039; quote",
      "video_duration":1330,
      "mediaDefinitions":[
        {"group":1,"height":1080,"format":"hls","videoUrl":"https:\/\/hv-h.phncdn.com\/hls\/videos\/master.m3u8?h=x","quality":"1080"},
        {"group":1,"height":1080,"width":1920,"defaultQuality":false,"format":"mp4","videoUrl":"https:\/\/www.pornhub.com\/video\/get_media?s=tok&v=662a3aa6cc7cb&e=0&t=p","quality":[],"remote":true}
      ]
    };"#;
    if video_title(page) != "Sample title with an & entity and ' quote" {
        return Err(format!("title: {}", video_title(page)));
    }
    if flashvars_num(page, "video_duration") != Some(1330) {
        return Err("duration".into());
    }
    let gm = get_media_url(page).ok_or("get_media(url)")?;
    if !gm.ends_with("e=0&t=p") {
        return Err(format!("get_media: {gm}"));
    }

    let ladder = r#"[{"group":1,"height":240,"width":426,"format":"mp4","videoUrl":"https:\/\/ev.phncdn.com\/videos\/x\/240P_1000K_v.mp4?ip=1","quality":"240"},
{"group":1,"height":720,"width":1280,"format":"mp4","videoUrl":"https:\/\/ev.phncdn.com\/videos\/x\/720P_4000K_v.mp4?ip=2","quality":"720"},
{"group":1,"height":1080,"width":1920,"format":"mp4","videoUrl":"https:\/\/ev.phncdn.com\/videos\/x\/1080P_4000K_v.mp4?ip=3","quality":"1080"}]"#;
    let items = parse_ladder(ladder);
    if items.len() != 3 {
        return Err(format!("ladder len: {}", items.len()));
    }
    if items[2].height != 1080 || !items[2].url.contains("1080P") {
        return Err("ladder heights".into());
    }
    let top = items
        .iter()
        .filter(|it| it.height <= 720)
        .max_by_key(|it| it.height)
        .unwrap();
    if top.height != 720 {
        return Err("cap pick".into());
    }
    if height_from_filename("https://x/y/480P_2000K_451565681.mp4?a=1") != Some(480) {
        return Err("height_from_filename".into());
    }

    // Synthetic tkhd v1 box: version=1 layout puts the 16.16 fixed-point
    // width/height at payload offsets 88/92 (data indices i+92/i+96).
    let tk = vec![0u8; 32];
    let mut v1 = vec![0u8; 96];
    v1[0] = 1;
    v1[88..92].copy_from_slice(&(1920u32 << 16).to_be_bytes());
    v1[92..96].copy_from_slice(&(1080u32 << 16).to_be_bytes());
    let mut full = Vec::new();
    full.extend_from_slice(&136u32.to_be_bytes());
    full.extend_from_slice(b"tkhd");
    full.extend_from_slice(&v1[..96]);
    full.extend_from_slice(&tk);
    if tkhd_size(&full) != Some((1920, 1080)) {
        return Err("tkhd v1".into());
    }

    if decode_entities("a&#039;b &amp; c") != "a'b & c" {
        return Err("entities".into());
    }
    if fmt_duration(1330) != "0:22:10" {
        return Err("duration fmt".into());
    }
    Ok(())
}
