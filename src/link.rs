//! Finding a video in pasted text.

use regex::Regex;
use std::fmt;
use std::sync::LazyLock;

/// A video's id: the `BV1…` form or the older numeric `av` form.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VideoId {
    Bv(String),
    Av(u64),
}

impl fmt::Display for VideoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VideoId::Bv(b) => f.write_str(b),
            VideoId::Av(a) => write!(f, "av{a}"),
        }
    }
}

/// What [`find`] spotted in a piece of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    /// A video, with the part (`?p=`, 1-based) when the link named one.
    Video { id: VideoId, page: Option<u32> },
    /// A short link (b23.tv and friends); [`crate::Bili::resolve`] follows it.
    Short(String),
}

// BV ids are "BV1" + 9 base58 characters (no 0, O, I or l). The surrounding
// groups stand in for \b, which would also match inside longer ids.
static BV: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9A-Za-z])([Bb][Vv]1[1-9A-HJ-NP-Za-km-z]{9})(?:[^0-9A-Za-z]|$)").unwrap());
static AV_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)bilibili\.com/video/av(\d{1,12})").unwrap());
static AV_BARE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^av(\d{1,12})$").unwrap());
static SHORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:https?://)?((?:b23\.tv|bili2233\.cn|bili22\.cn|bili23\.cn|bili33\.cn)/[0-9A-Za-z]{4,16})")
        .unwrap()
});
static PAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[?&]p=(\d{1,4})").unwrap());

/// The first Bilibili video referenced in `text`, if any.
///
/// Understands full URLs (www / m. / any path with a BV id), bare `BV1…` and
/// `av123` ids, and short links, anywhere in a longer message:
///
/// ```
/// use bili_dl::{find, Link, VideoId};
/// let text = "【4K】晴天 https://www.bilibili.com/video/BV1GJ411x7h7/?p=2&share_source=copy";
/// assert_eq!(find(text), Some(Link::Video { id: VideoId::Bv("BV1GJ411x7h7".into()), page: Some(2) }));
/// ```
pub fn find(text: &str) -> Option<Link> {
    if let Some(c) = BV.captures(text) {
        let m = c.get(1)?;
        let id = format!("BV{}", &m.as_str()[2..]);
        return Some(Link::Video { id: VideoId::Bv(id), page: page_after(&text[m.end()..]) });
    }
    if let Some(c) = AV_URL.captures(text) {
        let m = c.get(1)?;
        let id = m.as_str().parse().ok()?;
        return Some(Link::Video { id: VideoId::Av(id), page: page_after(&text[m.end()..]) });
    }
    if let Some(c) = AV_BARE.captures(text.trim()) {
        return Some(Link::Video { id: VideoId::Av(c[1].parse().ok()?), page: None });
    }
    SHORT.captures(text).map(|c| Link::Short(format!("https://{}", &c[1])))
}

/// `?p=N` / `&p=N` in the rest of the URL that held the id.
fn page_after(rest: &str) -> Option<u32> {
    let url_rest = rest.split(char::is_whitespace).next().unwrap_or("");
    PAGE.captures(url_rest).and_then(|c| c[1].parse().ok()).filter(|&p| p > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bv(id: &str, page: Option<u32>) -> Option<Link> {
        Some(Link::Video { id: VideoId::Bv(id.into()), page })
    }

    #[test]
    fn share_text_and_urls() {
        assert_eq!(
            find("https://www.bilibili.com/video/BV1GJ411x7h7/?spm_id_from=333.337&p=3"),
            bv("BV1GJ411x7h7", Some(3))
        );
        assert_eq!(find("https://m.bilibili.com/video/BV1GJ411x7h7"), bv("BV1GJ411x7h7", None));
        assert_eq!(find("bv1GJ411x7h7"), bv("BV1GJ411x7h7", None));
        assert_eq!(find("看这个 BV1GJ411x7h7 好听"), bv("BV1GJ411x7h7", None));
        // A page number elsewhere in the message is not this video's.
        assert_eq!(find("BV1GJ411x7h7 https://x.com/?p=4"), bv("BV1GJ411x7h7", None));
        assert_eq!(
            find("【【4K修复】周杰伦 - 晴天-哔哩哔哩】 https://b23.tv/AbC12xY"),
            Some(Link::Short("https://b23.tv/AbC12xY".into()))
        );
        assert_eq!(find("bili2233.cn/q8sY1Zp"), Some(Link::Short("https://bili2233.cn/q8sY1Zp".into())));
        assert_eq!(
            find("https://www.bilibili.com/video/av170001?p=2"),
            Some(Link::Video { id: VideoId::Av(170001), page: Some(2) })
        );
        assert_eq!(find(" AV170001 "), Some(Link::Video { id: VideoId::Av(170001), page: None }));
    }

    #[test]
    fn plain_words_are_not_links() {
        assert_eq!(find("周杰伦 晴天"), None);
        assert_eq!(find("average av 123"), None);
        assert_eq!(find("has av170001 inside"), None);
        // Too long / bad alphabet: not BV ids.
        assert_eq!(find("BV1GJ411x7h7O"), None);
        assert_eq!(find("BV1GJ411x0h7"), None);
    }
}
