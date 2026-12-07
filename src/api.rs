//! The web API, as a logged-out guest.

use crate::link::{self, Link, VideoId};
use crate::{wbi, Result};
use anyhow::{anyhow, bail, Context};
use reqwest::cookie::Jar;
use reqwest::header::REFERER;
use serde::Serialize;
use serde_json::Value;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const UA: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub(crate) const WEB: &str = "https://www.bilibili.com/";
const WBI_TTL: Duration = Duration::from_secs(6 * 3600);

/// A non-zero `code` in an API response.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub code: i64,
    pub message: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hint = match self.code {
            -412 | -352 => "（被风控拦截了，过一会儿再试）",
            -404 | 62002 | 62004 | 62012 => "（视频不存在或不可见）",
            -10403 => "（地区限制）",
            87007 | 87008 => "（充电专属视频）",
            _ => "",
        };
        write!(f, "B站返回错误 {}：{}{hint}", self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

/// One search hit.
#[derive(Debug, Clone, Serialize)]
pub struct SearchItem {
    pub bvid: String,
    pub title: String,
    pub author: String,
    /// Cover image, https.
    pub pic: String,
    /// Seconds.
    pub duration: u32,
    pub play: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchPage {
    pub items: Vec<SearchItem>,
    pub page: u32,
    pub pages: u32,
    pub total: u64,
}

/// A video and its parts (分P).
#[derive(Debug, Clone, Serialize)]
pub struct Video {
    pub bvid: String,
    pub aid: u64,
    pub title: String,
    /// The uploader's name.
    pub owner: String,
    pub pic: String,
    pub duration: u32,
    pub pages: Vec<Page>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Page {
    pub cid: u64,
    /// 1-based.
    pub page: u32,
    pub part: String,
    pub duration: u32,
}

impl Video {
    /// Part `n` (1-based), or the first part for `None`.
    pub fn page(&self, n: Option<u32>) -> Option<&Page> {
        match n {
            Some(n) => self.pages.iter().find(|p| p.page == n),
            None => self.pages.first(),
        }
    }

    pub fn url(&self, page: Option<u32>) -> String {
        match page {
            Some(p) if self.pages.len() > 1 => format!("https://www.bilibili.com/video/{}?p={p}", self.bvid),
            _ => format!("https://www.bilibili.com/video/{}", self.bvid),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioKind {
    /// AAC; plays everywhere.
    Aac,
    /// Dolby Atmos (E-AC-3); many players, browsers included, can't decode it.
    Dolby,
    /// FLAC in MP4 ("Hi-Res 无损").
    Flac,
}

/// One DASH audio track. All of them are MP4 (`.m4a`) files.
#[derive(Debug, Clone, Serialize)]
pub struct AudioStream {
    pub id: u32,
    pub kind: AudioKind,
    /// Bits per second.
    pub bandwidth: u64,
    pub codecs: String,
    /// The main URL first, then the backups; P2P-CDN hosts last.
    pub urls: Vec<String>,
}

impl AudioStream {
    pub fn label(&self) -> String {
        match self.id {
            30216 => "64K".into(),
            30232 => "132K".into(),
            30280 => "192K".into(),
            30250 => "杜比全景声".into(),
            30251 => "Hi-Res 无损".into(),
            _ => format!("{}K", self.bandwidth / 1000),
        }
    }
}

/// The best track to keep: the highest-bitrate AAC, or FLAC when `lossless`
/// and the video has it. Dolby only if nothing else is there.
pub fn best_audio(streams: &[AudioStream], lossless: bool) -> Option<&AudioStream> {
    let top = |k: AudioKind| streams.iter().filter(|s| s.kind == k).max_by_key(|s| s.bandwidth);
    lossless.then(|| top(AudioKind::Flac)).flatten().or_else(|| top(AudioKind::Aac)).or_else(|| streams.first())
}

/// A guest session. Cheap to keep around; share it behind an `Arc`.
pub struct Bili {
    pub(crate) http: reqwest::Client,
    jar: Arc<Jar>,
    guest: tokio::sync::OnceCell<()>,
    wbi: tokio::sync::Mutex<Option<(String, Instant)>>,
}

impl Bili {
    pub fn new() -> Result<Self> {
        let jar = Arc::new(Jar::default());
        let http = reqwest::Client::builder()
            .user_agent(UA)
            .cookie_provider(jar.clone())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self { http, jar, guest: Default::default(), wbi: Default::default() })
    }

    /// The video `text` refers to, following short links. `None` when there is
    /// no link in it (treat it as search keywords).
    pub async fn resolve(&self, text: &str) -> Result<Option<(VideoId, Option<u32>)>> {
        match link::find(text) {
            None => Ok(None),
            Some(Link::Video { id, page }) => Ok(Some((id, page))),
            Some(Link::Short(url)) => {
                let resp = self
                    .http
                    .get(&url)
                    .header(REFERER, WEB)
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .with_context(|| format!("打不开短链接 {url}"))?;
                let to = resp.url().to_string();
                match link::find(&to) {
                    Some(Link::Video { id, page }) => Ok(Some((id, page))),
                    _ => bail!("这个短链接指向的不是视频：{to}"),
                }
            }
        }
    }

    /// Video search, `page` from 1.
    pub async fn search(&self, keyword: &str, page: u32) -> Result<SearchPage> {
        let params =
            [("search_type", "video".into()), ("keyword", keyword.to_string()), ("page", page.max(1).to_string())];
        let data = self.get_wbi("https://api.bilibili.com/x/web-interface/wbi/search/type", &params).await?;
        Ok(parse_search(&data))
    }

    pub async fn video(&self, id: &VideoId) -> Result<Video> {
        let q = match id {
            VideoId::Bv(b) => format!("bvid={b}"),
            VideoId::Av(a) => format!("aid={a}"),
        };
        let data = self.get(&format!("https://api.bilibili.com/x/web-interface/view?{q}")).await?;
        parse_video(&data)
    }

    /// The audio tracks of one part, best first within each kind.
    pub async fn audio(&self, bvid: &str, cid: u64) -> Result<Vec<AudioStream>> {
        let params = [
            ("bvid", bvid.to_string()),
            ("cid", cid.to_string()),
            ("fnval", "4048".into()),
            ("fnver", "0".into()),
            ("fourk", "1".into()),
        ];
        let data = self.get_wbi("https://api.bilibili.com/x/player/wbi/playurl", &params).await?;
        let streams = parse_audio(&data);
        if streams.is_empty() {
            bail!("这个视频没有可单独下载的音轨");
        }
        Ok(streams)
    }

    /// Image bytes (covers need the Referer too).
    pub async fn image(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self.http.get(url).header(REFERER, WEB).timeout(Duration::from_secs(15)).send().await?;
        if !resp.status().is_success() {
            bail!("封面下载失败：HTTP {}", resp.status());
        }
        Ok(resp.bytes().await?.to_vec())
    }

    /// buvid3/buvid4 identify a guest browser; without them most endpoints
    /// answer -412.
    async fn guest(&self) -> Result<()> {
        self.guest
            .get_or_try_init(|| async {
                let web: reqwest::Url = WEB.parse()?;
                let spi = async {
                    let v: Value = self
                        .http
                        .get("https://api.bilibili.com/x/frontend/finger/spi")
                        .header(REFERER, WEB)
                        .timeout(Duration::from_secs(10))
                        .send()
                        .await?
                        .json()
                        .await?;
                    let d = ok_data(v)?;
                    let b3 = d["b_3"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("没拿到 buvid3"))?;
                    self.jar.add_cookie_str(&format!("buvid3={b3}; Domain=.bilibili.com; Path=/"), &web);
                    if let Some(b4) = d["b_4"].as_str() {
                        self.jar.add_cookie_str(&format!("buvid4={b4}; Domain=.bilibili.com; Path=/"), &web);
                    }
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                if let Err(e) = spi {
                    // The home page sets the same cookies.
                    self.http
                        .get(WEB)
                        .timeout(Duration::from_secs(10))
                        .send()
                        .await
                        .map_err(|_| e.context("连不上 B站"))?;
                }
                self.jar.add_cookie_str(&format!("b_nut={}; Domain=.bilibili.com; Path=/", now_secs()), &web);
                Ok::<_, anyhow::Error>(())
            })
            .await
            .map(|_| ())
    }

    async fn get(&self, url: &str) -> Result<Value> {
        self.guest().await?;
        let resp = self.http.get(url).header(REFERER, WEB).timeout(Duration::from_secs(15)).send().await?;
        let status = resp.status();
        let v: Value = resp.json().await.map_err(|e| anyhow!("B站返回的不是 JSON（HTTP {status}）：{e}"))?;
        ok_data(v)
    }

    async fn mixin_key(&self) -> Result<String> {
        let mut cached = self.wbi.lock().await;
        if let Some((k, at)) = cached.as_ref() {
            if at.elapsed() < WBI_TTL {
                return Ok(k.clone());
            }
        }
        self.guest().await?;
        // Answers code -101 (not logged in) but still carries the keys.
        let v: Value = self
            .http
            .get("https://api.bilibili.com/x/web-interface/nav")
            .header(REFERER, WEB)
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;
        let img = v["data"]["wbi_img"]["img_url"].as_str().and_then(wbi::key_from_url);
        let sub = v["data"]["wbi_img"]["sub_url"].as_str().and_then(wbi::key_from_url);
        let (Some(img), Some(sub)) = (img, sub) else {
            bail!("拿不到 B站的签名密钥（nav 返回 {}）", v["code"]);
        };
        let k = wbi::mixin_key(img, sub);
        *cached = Some((k.clone(), Instant::now()));
        Ok(k)
    }

    async fn get_wbi(&self, base: &str, params: &[(&str, String)]) -> Result<Value> {
        let mut retried = false;
        loop {
            let key = self.mixin_key().await?;
            let r = self.get(&format!("{base}?{}", wbi::sign(params, &key, now_secs()))).await;
            match r {
                // A rejected signature usually means the keys rotated.
                Err(e) if !retried && e.downcast_ref::<ApiError>().is_some_and(|a| matches!(a.code, -352 | -403)) => {
                    *self.wbi.lock().await = None;
                    retried = true;
                }
                r => return r,
            }
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn ok_data(mut v: Value) -> Result<Value> {
    let code = v["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        let message = v["message"].as_str().unwrap_or("").to_string();
        return Err(ApiError { code, message }.into());
    }
    Ok(v["data"].take())
}

fn https(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        url.to_string()
    }
}

fn num(v: &Value) -> u64 {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0)
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").trim().to_string()
}

/// "4:38" / "1:02:05" → seconds.
fn clock(s: &str) -> u32 {
    s.split(':').try_fold(0u32, |acc, p| p.trim().parse::<u32>().ok().map(|n| acc * 60 + n)).unwrap_or(0)
}

/// Search titles come with `<em class="keyword">` highlights and HTML entities.
fn plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

pub(crate) fn parse_search(d: &Value) -> SearchPage {
    let items = d["result"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|r| r["type"].as_str().unwrap_or("video") == "video" && r["bvid"].is_string())
        .map(|r| SearchItem {
            bvid: text(&r["bvid"]),
            title: plain(r["title"].as_str().unwrap_or("")),
            author: text(&r["author"]),
            pic: https(r["pic"].as_str().unwrap_or("")),
            duration: r["duration"].as_str().map(clock).unwrap_or_else(|| num(&r["duration"]) as u32),
            play: num(&r["play"]),
        })
        .collect();
    SearchPage {
        items,
        page: num(&d["page"]).max(1) as u32,
        pages: num(&d["numPages"]) as u32,
        total: num(&d["numResults"]),
    }
}

pub(crate) fn parse_video(d: &Value) -> Result<Video> {
    let bvid = text(&d["bvid"]);
    if bvid.is_empty() {
        bail!("B站没有返回视频信息");
    }
    let pages: Vec<Page> = d["pages"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|p| {
            Some(Page {
                cid: p["cid"].as_u64()?,
                page: num(&p["page"]).max(1) as u32,
                part: text(&p["part"]),
                duration: num(&p["duration"]) as u32,
            })
        })
        .collect();
    let pages = if pages.is_empty() {
        let cid = d["cid"].as_u64().ok_or_else(|| anyhow!("B站没有返回分P信息"))?;
        vec![Page { cid, page: 1, part: text(&d["title"]), duration: num(&d["duration"]) as u32 }]
    } else {
        pages
    };
    Ok(Video {
        bvid,
        aid: num(&d["aid"]),
        title: text(&d["title"]),
        owner: text(&d["owner"]["name"]),
        pic: https(d["pic"].as_str().unwrap_or("")),
        duration: num(&d["duration"]) as u32,
        pages,
    })
}

fn is_p2p_cdn(url: &str) -> bool {
    url.contains(".mcdn.bilivideo") || url.contains("szbdyd.com")
}

fn stream(a: &Value, kind: AudioKind) -> Option<AudioStream> {
    let main = a["baseUrl"].as_str().or_else(|| a["base_url"].as_str())?;
    let backups = a["backupUrl"].as_array().or_else(|| a["backup_url"].as_array());
    let mut urls: Vec<String> = std::iter::once(main)
        .chain(backups.map(|b| b.as_slice()).unwrap_or_default().iter().filter_map(Value::as_str))
        .map(str::to_string)
        .collect();
    urls.dedup();
    urls.sort_by_key(|u| is_p2p_cdn(u));
    Some(AudioStream {
        id: num(&a["id"]) as u32,
        kind,
        bandwidth: num(&a["bandwidth"]),
        codecs: text(&a["codecs"]),
        urls,
    })
}

pub(crate) fn parse_audio(d: &Value) -> Vec<AudioStream> {
    let dash = &d["dash"];
    let list = |v: &Value| v.as_array().map(|a| a.as_slice()).unwrap_or_default().to_vec();
    let mut out: Vec<AudioStream> = list(&dash["audio"]).iter().filter_map(|a| stream(a, AudioKind::Aac)).collect();
    out.extend(list(&dash["dolby"]["audio"]).iter().filter_map(|a| stream(a, AudioKind::Dolby)));
    let flac = &dash["flac"]["audio"];
    if flac.is_object() {
        out.extend(stream(flac, AudioKind::Flac));
    }
    out.sort_by(|a, b| (a.kind as u8).cmp(&(b.kind as u8)).then(b.bandwidth.cmp(&a.bandwidth)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        ok_data(v).unwrap()
    }

    #[test]
    fn search_results() {
        let p = parse_search(&fixture("search.json"));
        assert_eq!(p.total, 1000);
        assert_eq!(p.pages, 50);
        assert_eq!(p.items.len(), 2, "non-video rows are skipped");
        let a = &p.items[0];
        assert_eq!(a.bvid, "BV1GJ411x7h7");
        assert_eq!(a.title, "【4K修复】周杰伦 - 晴天 MV & 现场");
        assert_eq!(a.author, "某UP主");
        assert_eq!(a.pic, "https://i0.hdslb.com/bfs/archive/abc.jpg");
        assert_eq!(a.duration, 4 * 60 + 38);
        assert_eq!(a.play, 1234567);
        assert_eq!(p.items[1].duration, 3600 + 2 * 60 + 5);
    }

    #[test]
    fn video_info() {
        let v = parse_video(&fixture("view.json")).unwrap();
        assert_eq!((v.bvid.as_str(), v.aid, v.owner.as_str()), ("BV1GJ411x7h7", 80433022, "某UP主"));
        assert_eq!(v.pic, "https://i1.hdslb.com/bfs/archive/def.jpg");
        assert_eq!(v.pages.len(), 2);
        assert_eq!((v.pages[1].cid, v.pages[1].page, v.pages[1].part.as_str()), (137649200, 2, "现场版"));
        assert_eq!(v.page(Some(2)).unwrap().cid, 137649200);
        assert_eq!(v.page(None).unwrap().page, 1);
        assert!(v.page(Some(9)).is_none());
        assert_eq!(v.url(Some(2)), "https://www.bilibili.com/video/BV1GJ411x7h7?p=2");
    }

    #[test]
    fn audio_tracks() {
        let s = parse_audio(&fixture("playurl.json"));
        let ids: Vec<u32> = s.iter().map(|a| a.id).collect();
        assert_eq!(ids, [30280, 30232, 30216, 30250, 30251]);
        assert_eq!(s[0].urls.len(), 3);
        assert!(s[0].urls[0].contains("upos-sz-mirrorcos"), "P2P CDN goes last: {:?}", s[0].urls);
        assert!(s[0].urls[2].contains("mcdn"));
        assert_eq!(best_audio(&s, false).unwrap().id, 30280);
        assert_eq!(best_audio(&s, true).unwrap().id, 30251);
        let aac_only: Vec<_> = s.iter().filter(|a| a.kind == AudioKind::Aac).cloned().collect();
        assert_eq!(best_audio(&aac_only, true).unwrap().id, 30280);
        assert_eq!(s[4].label(), "Hi-Res 无损");
    }

    #[test]
    fn api_errors_carry_code() {
        let e = ok_data(serde_json::json!({"code": -412, "message": "请求被拦截"})).unwrap_err();
        assert_eq!(e.downcast_ref::<ApiError>().unwrap().code, -412);
        assert!(e.to_string().contains("风控"));
    }

    #[test]
    fn helpers() {
        assert_eq!(clock("4:38"), 278);
        assert_eq!(clock("1:02:05"), 3725);
        assert_eq!(clock("x"), 0);
        assert_eq!(plain("a <em class=\"keyword\">晴天</em> &amp;amp; b"), "a 晴天 &amp; b");
        assert_eq!(https("//i0.hdslb.com/x.jpg"), "https://i0.hdslb.com/x.jpg");
        assert_eq!(https("http://i0.hdslb.com/x.jpg"), "https://i0.hdslb.com/x.jpg");
    }
}
