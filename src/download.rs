//! Saving a part's audio to disk.

use crate::api::{best_audio, AudioStream, Bili, Page, Video, WEB};
use crate::Result;
use anyhow::{anyhow, bail, Context};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, ORIGIN, RANGE, REFERER};
use reqwest::StatusCode;
use serde::Serialize;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, Clone)]
pub struct SaveOptions {
    /// Take the FLAC track when the video has one (most need a membership).
    pub lossless: bool,
    /// Write title / artist / cover into the file.
    pub tags: bool,
    /// Download again even if the file is already there.
    pub overwrite: bool,
}

impl Default for SaveOptions {
    fn default() -> Self {
        Self { lossless: false, tags: true, overwrite: false }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Saved {
    pub path: PathBuf,
    /// The file was already there and nothing was downloaded.
    pub existed: bool,
    /// The track's label ("192K", …) when something was downloaded.
    pub quality: Option<String>,
    /// Why tags were not written, when they weren't. The audio is fine.
    pub tag_error: Option<String>,
}

/// "UP主 - 标题.m4a", with "(P2 分P名)" for multi-part videos. Players that
/// read no tags split this on " - " into artist and title.
pub fn file_name(video: &Video, page: &Page) -> String {
    let mut title = video.title.clone();
    if video.pages.len() > 1 {
        let part = page.part.trim();
        title = if part.is_empty() || part == video.title {
            format!("{title} (P{})", page.page)
        } else {
            format!("{title} (P{} {part})", page.page)
        };
    }
    let base = if video.owner.is_empty() { title } else { format!("{} - {title}", video.owner) };
    format!("{}.m4a", sanitize(&base))
}

fn sanitize(s: &str) -> String {
    let cleaned: String =
        s.chars().map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { ' ' } else { c }).collect();
    let mut out = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    out = out.trim_matches(|c| c == '.' || c == ' ').to_string();
    // Names are capped at 255 bytes on most file systems; leave room for the
    // extension and ".part".
    if out.len() > 200 {
        let mut end = 200;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out = out.trim_end().to_string();
    }
    if out.is_empty() {
        "bilibili".into()
    } else {
        out
    }
}

#[cfg_attr(not(feature = "tags"), allow(dead_code))]
fn part_title(video: &Video, page: &Page) -> String {
    let part = page.part.trim();
    if part.is_empty() || part == video.title {
        format!("{} P{}", video.title, page.page)
    } else {
        part.to_string()
    }
}

impl Bili {
    /// Downloads the best audio track of `page` into `dir` (created if needed).
    /// `progress(done, total)` is called as bytes arrive.
    pub async fn save(
        &self,
        video: &Video,
        page: &Page,
        dir: &Path,
        opts: &SaveOptions,
        mut progress: impl FnMut(u64, Option<u64>),
    ) -> Result<Saved> {
        tokio::fs::create_dir_all(dir).await.with_context(|| format!("建不了文件夹 {}", dir.display()))?;
        let path = dir.join(file_name(video, page));
        if !opts.overwrite && tokio::fs::metadata(&path).await.is_ok_and(|m| m.len() > 0) {
            return Ok(Saved { path, existed: true, quality: None, tag_error: None });
        }
        let streams = self.audio(&video.bvid, page.cid).await?;
        let stream = best_audio(&streams, opts.lossless).ok_or_else(|| anyhow!("没有可下载的音轨"))?;
        self.download(stream, &path, &mut progress).await?;
        let tag_error =
            if opts.tags { self.tag(&path, video, page).await.err().map(|e| format!("{e:#}")) } else { None };
        Ok(Saved { path, existed: false, quality: Some(stream.label()), tag_error })
    }

    #[cfg(feature = "tags")]
    async fn tag(&self, path: &Path, video: &Video, page: &Page) -> Result<()> {
        let cover = if video.pic.is_empty() { None } else { self.image(&video.pic).await.ok() };
        let multi = video.pages.len() > 1;
        let info = crate::tags::Info {
            title: if multi { part_title(video, page) } else { video.title.clone() },
            artist: video.owner.clone(),
            album: if multi { video.title.clone() } else { String::new() },
            comment: video.url(Some(page.page)),
            cover,
        };
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || crate::tags::write(&path, &info)).await?
    }

    #[cfg(not(feature = "tags"))]
    async fn tag(&self, _: &Path, _: &Video, _: &Page) -> Result<()> {
        Ok(())
    }

    /// Downloads one track to `dest` through `dest.part`. Every request asks
    /// for a bounded byte range (Bilibili's backup CDN answers HTTP 567 to
    /// requests without one); a failed request resumes where it stopped, on the
    /// next URL.
    pub async fn download(
        &self,
        stream: &AudioStream,
        dest: &Path,
        progress: &mut impl FnMut(u64, Option<u64>),
    ) -> Result<()> {
        if stream.urls.is_empty() {
            bail!("音轨没有下载地址");
        }
        let mut part = dest.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        match self.fetch_to(&stream.urls, &part, progress).await {
            Ok(()) => tokio::fs::rename(&part, dest).await.with_context(|| format!("保存不了 {}", dest.display())),
            Err(e) => {
                let _ = tokio::fs::remove_file(&part).await;
                Err(e)
            }
        }
    }

    async fn fetch_to(&self, urls: &[String], part: &Path, progress: &mut impl FnMut(u64, Option<u64>)) -> Result<()> {
        let mut file = tokio::fs::File::create(part).await.with_context(|| format!("写不了文件 {}", part.display()))?;
        let mut st = Fetch { written: 0, total: None };
        let mut url = 0usize;
        let mut failures = 0usize;
        let mut errors: Vec<String> = Vec::new();
        loop {
            if st.total.is_some_and(|t| st.written >= t) {
                break;
            }
            if failures >= MAX_FAILURES {
                bail!("下载失败：{}", summarize(&errors));
            }
            if failures > 0 {
                tokio::time::sleep(Duration::from_millis(300 * failures as u64)).await;
            }
            let u = &urls[url % urls.len()];
            match self.fetch_chunk(u, &mut file, &mut st, progress).await {
                Ok(Step::More) => failures = 0,
                Ok(Step::Done) => break,
                Err(e) => {
                    errors.push(format!("{}：{e:#}", host_of(u)));
                    failures += 1;
                    url += 1;
                }
            }
        }
        if st.written == 0 {
            bail!("下载到的文件是空的");
        }
        file.flush().await?;
        Ok(())
    }

    /// One ranged request, appended to `file`.
    async fn fetch_chunk(
        &self,
        url: &str,
        file: &mut tokio::fs::File,
        st: &mut Fetch,
        progress: &mut impl FnMut(u64, Option<u64>),
    ) -> Result<Step> {
        let start = st.written;
        let end = match st.total {
            Some(t) => (start + CHUNK).min(t) - 1,
            None => start + CHUNK - 1,
        };
        let req = self
            .http
            .get(url)
            .header(REFERER, WEB)
            .header(ORIGIN, "https://www.bilibili.com")
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, format!("bytes={start}-{end}"));
        let mut resp = match tokio::time::timeout(Duration::from_secs(20), req.send()).await {
            Ok(r) => r.context("连不上")?,
            Err(_) => bail!("连接超时"),
        };
        let status = resp.status();
        let whole = match status {
            StatusCode::PARTIAL_CONTENT => {
                let range =
                    resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(parse_content_range);
                let Some((from, total)) = range else { bail!("服务器没说明返回的是哪一段") };
                if from != start {
                    bail!("服务器返回的分段位置不对（要 {start}，给了 {from}）");
                }
                st.total = total.or(st.total);
                false
            }
            StatusCode::OK => {
                // The Range was ignored and this is the whole file.
                if start > 0 {
                    file.set_len(0).await?;
                    file.seek(SeekFrom::Start(0)).await?;
                    st.written = 0;
                }
                st.total = resp.content_length().filter(|&n| n > 0);
                true
            }
            StatusCode::RANGE_NOT_SATISFIABLE if start > 0 && st.total.is_none() => return Ok(Step::Done),
            s if s.as_u16() == 567 => bail!("HTTP 567（CDN 拒绝访问）"),
            s => bail!("HTTP {s}"),
        };
        progress(st.written, st.total);
        let before = st.written;
        loop {
            match tokio::time::timeout(Duration::from_secs(30), resp.chunk()).await {
                Ok(Ok(Some(c))) => {
                    file.write_all(&c).await?;
                    st.written += c.len() as u64;
                    progress(st.written, st.total);
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => return Err(anyhow!(e).context("下载中断")),
                Err(_) => bail!("30 秒没有收到数据"),
            }
        }
        let got = st.written - before;
        if whole {
            return match st.total {
                Some(t) if st.written < t => bail!("连接提前断开（{} / {t} 字节）", st.written),
                _ => Ok(Step::Done),
            };
        }
        if got == 0 {
            bail!("服务器返回了空的分段");
        }
        // Without a known size, a short slice means the end of the file.
        if st.total.is_none() && got < end - start + 1 {
            return Ok(Step::Done);
        }
        Ok(Step::More)
    }
}

/// Bytes asked for per request.
const CHUNK: u64 = 4 << 20;
/// Failed requests in a row before giving up.
const MAX_FAILURES: usize = 8;

struct Fetch {
    written: u64,
    total: Option<u64>,
}

enum Step {
    More,
    Done,
}

/// "bytes 0-99/1000" → (0, Some(1000)); "bytes 0-99/*" → (0, None).
fn parse_content_range(v: &str) -> Option<(u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let from = range.split_once('-')?.0.trim().parse().ok()?;
    Some((from, total.trim().parse().ok()))
}

fn host_of(url: &str) -> String {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.into())
}

/// The distinct failures, at most three.
fn summarize(errors: &[String]) -> String {
    let mut seen: Vec<&String> = Vec::new();
    for e in errors.iter().rev() {
        if !seen.contains(&e) {
            seen.push(e);
        }
    }
    seen.truncate(3);
    seen.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("；")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(title: &str, owner: &str, parts: &[&str]) -> Video {
        Video {
            bvid: "BV1GJ411x7h7".into(),
            aid: 1,
            title: title.into(),
            owner: owner.into(),
            pic: String::new(),
            duration: 0,
            pages: parts
                .iter()
                .enumerate()
                .map(|(i, p)| Page { cid: i as u64, page: i as u32 + 1, part: p.to_string(), duration: 0 })
                .collect(),
        }
    }

    #[test]
    fn names() {
        let v = video("周杰伦 - 晴天 4K", "某UP主", &["晴天"]);
        assert_eq!(file_name(&v, &v.pages[0]), "某UP主 - 周杰伦 - 晴天 4K.m4a");
        let v = video("合集", "UP", &["第一首", "合集", ""]);
        assert_eq!(file_name(&v, &v.pages[0]), "UP - 合集 (P1 第一首).m4a");
        assert_eq!(file_name(&v, &v.pages[1]), "UP - 合集 (P2).m4a");
        assert_eq!(part_title(&v, &v.pages[0]), "第一首");
        assert_eq!(part_title(&v, &v.pages[2]), "合集 P3");
        let v = video("a/b:c*d?\"e\"<f>|g\n", "", &["x"]);
        assert_eq!(file_name(&v, &v.pages[0]), "a b c d e f g.m4a");
        let v = video("...", "", &["x"]);
        assert_eq!(file_name(&v, &v.pages[0]), "bilibili.m4a");
        let long = "长".repeat(100);
        let v = video(&long, "UP", &["x"]);
        let name = file_name(&v, &v.pages[0]);
        assert!(name.len() <= 204 && name.ends_with(".m4a"), "{}", name.len());
    }

    #[test]
    fn content_range() {
        assert_eq!(parse_content_range("bytes 0-99/1000"), Some((0, Some(1000))));
        assert_eq!(parse_content_range("bytes 4194304-8388607/9000000"), Some((4194304, Some(9000000))));
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, None)));
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }

    /// How the fake CDN behaves.
    #[derive(Clone, Copy)]
    enum Cdn {
        /// 567 without a Range header; 206 with at most `cap` bytes otherwise.
        NeedsRange { cap: usize },
        /// Ignores Range: always 200 with the whole file.
        Whole,
    }

    async fn serve(data: std::sync::Arc<Vec<u8>>, mode: Cdn) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let data = data.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = sock.read(&mut buf).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        req.extend_from_slice(&buf[..n]);
                    }
                    let head = String::from_utf8_lossy(&req).to_ascii_lowercase();
                    let range = head.lines().find_map(|l| l.strip_prefix("range: bytes=")).map(|r| {
                        let (a, b) = r.trim().split_once('-').unwrap();
                        (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap_or(usize::MAX))
                    });
                    let len = data.len();
                    let (head, body): (String, &[u8]) = match (mode, range) {
                        (Cdn::NeedsRange { .. }, None) => {
                            ("HTTP/1.1 567 Restricted Access\r\nContent-Length: 0".into(), &[])
                        }
                        (Cdn::NeedsRange { cap }, Some((a, b))) => {
                            let b = b.min(a.saturating_add(cap - 1)).min(len - 1);
                            (
                                format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{len}\r\nContent-Length: {}", b - a + 1),
                                &data[a..=b],
                            )
                        }
                        (Cdn::Whole, _) => (format!("HTTP/1.1 200 OK\r\nContent-Length: {len}"), &data[..]),
                    };
                    let _ = sock.write_all(format!("{head}\r\nConnection: close\r\n\r\n").as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        format!("http://{addr}/a.m4s")
    }

    async fn fetch(urls: Vec<String>, name: &str) -> (Result<()>, Vec<u8>, u64) {
        let dir = std::env::temp_dir().join(format!("bili-dl-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(name);
        let stream = AudioStream {
            id: 30280,
            kind: crate::AudioKind::Aac,
            bandwidth: 192_000,
            codecs: "mp4a.40.2".into(),
            urls,
        };
        let mut last = 0;
        let r = Bili::new().unwrap().download(&stream, &dest, &mut |done, _| last = done).await;
        let bytes = std::fs::read(&dest).unwrap_or_default();
        let _ = std::fs::remove_file(&dest);
        (r, bytes, last)
    }

    fn sample() -> std::sync::Arc<Vec<u8>> {
        std::sync::Arc::new((0..9_500_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect())
    }

    #[tokio::test]
    async fn ranged_cdn_with_a_dead_first_url() {
        let data = sample();
        let good = serve(data.clone(), Cdn::NeedsRange { cap: usize::MAX }).await;
        let (r, bytes, last) = fetch(vec!["http://127.0.0.1:1/dead.m4s".into(), good], "a.m4a").await;
        r.unwrap();
        assert_eq!(bytes.len(), data.len());
        assert!(bytes == *data);
        assert_eq!(last, data.len() as u64);
    }

    #[tokio::test]
    async fn cdn_that_returns_short_slices() {
        let data = sample();
        let url = serve(data.clone(), Cdn::NeedsRange { cap: 1_000_000 }).await;
        let (r, bytes, _) = fetch(vec![url], "b.m4a").await;
        r.unwrap();
        assert!(bytes == *data);
    }

    #[tokio::test]
    async fn cdn_that_ignores_range() {
        let data = sample();
        let url = serve(data.clone(), Cdn::Whole).await;
        let (r, bytes, _) = fetch(vec![url], "c.m4a").await;
        r.unwrap();
        assert!(bytes == *data);
    }

    #[tokio::test]
    async fn reports_every_host_that_failed() {
        let (r, bytes, _) = fetch(vec!["http://127.0.0.1:1/x.m4s".into()], "d.m4a").await;
        let e = format!("{:#}", r.unwrap_err());
        assert!(e.starts_with("下载失败：127.0.0.1："), "{e}");
        assert!(bytes.is_empty(), "the .part file is removed and nothing is left behind");
    }
}
