//! Saving a part's audio to disk.

use crate::api::{best_audio, AudioStream, Bili, Page, Video, WEB};
use crate::Result;
use anyhow::{anyhow, bail, Context};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE, REFERER};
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

    /// Downloads one track to `dest` through `dest.part`, resuming with Range
    /// requests and moving on to the backup URLs when a connection fails.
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
        let mut written = 0u64;
        let mut total: Option<u64> = None;
        let mut last_err = anyhow!("下载失败");
        for attempt in 0..6usize {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
            }
            let url = &urls[attempt % urls.len()];
            let mut req = self.http.get(url).header(REFERER, WEB).header(ACCEPT_ENCODING, "identity");
            if written > 0 {
                req = req.header(RANGE, format!("bytes={written}-"));
            }
            let mut resp = match tokio::time::timeout(Duration::from_secs(20), req.send()).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    last_err = anyhow!(e).context("连不上音频服务器");
                    continue;
                }
                Err(_) => {
                    last_err = anyhow!("连接音频服务器超时");
                    continue;
                }
            };
            let status = resp.status();
            if status == StatusCode::PARTIAL_CONTENT && written > 0 {
                let range_total = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.rsplit('/').next())
                    .and_then(|t| t.parse().ok());
                total = range_total.or(total);
            } else if status.is_success() {
                // A fresh start, or a server that ignored the Range.
                if written > 0 {
                    file.set_len(0).await?;
                    file.seek(SeekFrom::Start(0)).await?;
                    written = 0;
                }
                total = resp.content_length().filter(|&n| n > 0);
            } else {
                last_err = anyhow!("音频服务器返回 HTTP {status}");
                continue;
            }
            progress(written, total);
            let res = loop {
                match tokio::time::timeout(Duration::from_secs(30), resp.chunk()).await {
                    Ok(Ok(Some(c))) => {
                        file.write_all(&c).await?;
                        written += c.len() as u64;
                        progress(written, total);
                    }
                    Ok(Ok(None)) => break Ok(()),
                    Ok(Err(e)) => break Err(anyhow!(e).context("下载中断")),
                    Err(_) => break Err(anyhow!("下载卡住了（30 秒没有数据）")),
                }
            };
            match res {
                Ok(()) if written == 0 => last_err = anyhow!("下载到的文件是空的"),
                Ok(()) if total.map_or(true, |t| written >= t) => {
                    file.flush().await?;
                    return Ok(());
                }
                Ok(()) => last_err = anyhow!("连接提前断开（{written} / {} 字节）", total.unwrap_or(0)),
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }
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
}
