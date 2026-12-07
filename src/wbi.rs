//! WBI request signing, required by the search and play-url endpoints.
//!
//! The two keys are the file stems of `wbi_img.img_url` / `sub_url` from
//! `/x/web-interface/nav`; they rotate about daily.

use md5::{Digest, Md5};

const MIXIN: [u8; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29, 28, 14, 39, 12, 38,
    41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25, 54, 21, 56, 59, 6, 63, 57, 62, 11, 36,
    20, 34, 44, 52,
];

pub fn mixin_key(img_key: &str, sub_key: &str) -> String {
    let raw = format!("{img_key}{sub_key}").into_bytes();
    MIXIN.iter().filter_map(|&i| raw.get(i as usize).copied()).take(32).map(char::from).collect()
}

/// "https://i0.hdslb.com/bfs/wbi/7cd08494….png" → "7cd08494…".
pub fn key_from_url(url: &str) -> Option<&str> {
    let file = url.rsplit('/').next()?;
    let stem = file.split('.').next()?;
    (!stem.is_empty()).then_some(stem)
}

/// The signed query string (`…&wts=…&w_rid=…`) to send with these params.
pub fn sign(params: &[(&str, String)], mixin: &str, wts: u64) -> String {
    let mut p: Vec<(&str, String)> =
        params.iter().map(|(k, v)| (*k, v.chars().filter(|c| !"!'()*".contains(*c)).collect())).collect();
    p.push(("wts", wts.to_string()));
    p.sort_by(|a, b| a.0.cmp(b.0));
    let query = p
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let w_rid = format!("{:x}", Md5::digest(format!("{query}{mixin}")));
    format!("{query}&w_rid={w_rid}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The worked example from the community API docs (bilibili-API-collect).
    #[test]
    fn documented_example() {
        let mixin = mixin_key("7cd084941338484aae1ad9425b84077c", "4932caff0ff746eab6f01bf08b70ac45");
        assert_eq!(mixin, "ea1db124af3c7062474693fa704f4ff8");
        let q = sign(&[("foo", "114".into()), ("bar", "514".into()), ("zab", "1919810".into())], &mixin, 1702204169);
        assert_eq!(q, "bar=514&foo=114&wts=1702204169&zab=1919810&w_rid=8f6f2b5b3d485fe1886cec6a0be8c5d4");
    }

    #[test]
    fn encodes_like_encode_uri_component() {
        let q = sign(&[("keyword", "周杰伦 晴天(live)!".into())], "k", 1);
        assert!(q.starts_with("keyword=%E5%91%A8%E6%9D%B0%E4%BC%A6%20%E6%99%B4%E5%A4%A9live&wts=1&w_rid="), "{q}");
    }

    #[test]
    fn keys_from_urls() {
        assert_eq!(
            key_from_url("https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png"),
            Some("7cd084941338484aae1ad9425b84077c")
        );
        assert_eq!(key_from_url(""), None);
    }
}
