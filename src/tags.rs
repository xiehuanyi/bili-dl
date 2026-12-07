//! Writing title / artist / cover into a downloaded track.
//!
//! The tracks are fragmented MP4 (moov, then moof+mdat pairs). Adding tags
//! grows the moov box and shifts everything after it, which is harmless as
//! long as the fragments address their data relative to their own moof box.
//! A file that uses absolute offsets instead (tfhd base-data-offset, or an
//! mfra index) is left untagged rather than broken.

use crate::Result;
use anyhow::{anyhow, bail};
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::Tag;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub struct Info {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub comment: String,
    pub cover: Option<Vec<u8>>,
}

pub fn write(path: &Path, info: &Info) -> Result<()> {
    if !fragments_relative(path)? {
        bail!("这个文件的分片用的是绝对偏移，写标签会弄坏它，已跳过");
    }
    let mut file = lofty::read_from_path(path)?;
    let tt = file.primary_tag_type();
    if file.tag(tt).is_none() {
        file.insert_tag(Tag::new(tt));
    }
    let tag = file.tag_mut(tt).ok_or_else(|| anyhow!("无法写标签"))?;
    for (value, set) in [
        (&info.title, Tag::set_title as fn(&mut Tag, String)),
        (&info.artist, Tag::set_artist),
        (&info.album, Tag::set_album),
        (&info.comment, Tag::set_comment),
    ] {
        if !value.is_empty() {
            set(tag, value.clone());
        }
    }
    if let Some(data) = &info.cover {
        if let Some(mime) = image_mime(data) {
            tag.push_picture(
                Picture::unchecked(data.clone()).pic_type(PictureType::CoverFront).mime_type(mime).build(),
            );
        }
    }
    file.save_to_path(path, WriteOptions::default())?;
    Ok(())
}

fn image_mime(d: &[u8]) -> Option<MimeType> {
    if d.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(MimeType::Jpeg)
    } else if d.starts_with(b"\x89PNG") {
        Some(MimeType::Png)
    } else {
        None
    }
}

/// Reads one box header at `pos`: (type, header length, total size).
fn box_at(f: &mut File, pos: u64, file_len: u64) -> Result<Option<([u8; 4], u64, u64)>> {
    if pos + 8 > file_len {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(pos))?;
    let mut h = [0u8; 8];
    f.read_exact(&mut h)?;
    let typ = [h[4], h[5], h[6], h[7]];
    let (size, hdr) = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) {
        0 => (file_len - pos, 8),
        1 => {
            let mut l = [0u8; 8];
            f.read_exact(&mut l)?;
            (u64::from_be_bytes(l), 16)
        }
        n => (n as u64, 8),
    };
    if size < hdr {
        bail!("MP4 结构损坏");
    }
    Ok(Some((typ, hdr, size)))
}

/// True unless the first fragment uses absolute data offsets or the file has
/// an `mfra` index (both point at absolute positions that tagging would move).
pub(crate) fn fragments_relative(path: &Path) -> Result<bool> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut pos = 0;
    let mut checked_moof = false;
    while let Some((typ, hdr, size)) = box_at(&mut f, pos, len)? {
        match &typ {
            b"mfra" => return Ok(false),
            b"moof" if !checked_moof => {
                checked_moof = true;
                let body_len = (size - hdr).min(1 << 20) as usize;
                let mut body = vec![0u8; body_len];
                f.seek(SeekFrom::Start(pos + hdr))?;
                f.read_exact(&mut body)?;
                if moof_has_absolute_offset(&body) {
                    return Ok(false);
                }
            }
            _ => {}
        }
        pos += size;
    }
    Ok(true)
}

/// Child boxes of a container body: (type, body).
fn children(mut b: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || {
        if b.len() < 8 {
            return None;
        }
        let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
        if size < 8 || size > b.len() {
            return None;
        }
        let (this, rest) = b.split_at(size);
        b = rest;
        Some((&this[4..8], &this[8..]))
    })
}

fn moof_has_absolute_offset(moof: &[u8]) -> bool {
    children(moof).filter(|(t, _)| *t == b"traf").any(|(_, traf)| {
        children(traf).filter(|(t, _)| *t == b"tfhd").any(|(_, tfhd)| {
            // version (1 byte) + flags (3 bytes); 0x000001 = base-data-offset-present.
            tfhd.len() >= 4 && tfhd[3] & 0x01 != 0
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(typ);
        v.extend_from_slice(body);
        v
    }

    fn moof(tfhd_flags: u32) -> Vec<u8> {
        let mut tfhd = tfhd_flags.to_be_bytes().to_vec(); // version 0 + flags
        tfhd.extend_from_slice(&1u32.to_be_bytes()); // track id
        let traf = bx(b"traf", &bx(b"tfhd", &tfhd));
        bx(b"moof", &[bx(b"mfhd", &[0; 8]), traf].concat())
    }

    #[test]
    fn detects_absolute_offsets() {
        assert!(moof_has_absolute_offset(&moof(0x000001)[8..]));
        assert!(moof_has_absolute_offset(&moof(0x020001)[8..]));
        assert!(!moof_has_absolute_offset(&moof(0x020000)[8..]));
    }

    #[test]
    fn scans_top_level_boxes() {
        let dir = std::env::temp_dir().join(format!("bili-dl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, bytes: Vec<u8>| {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        };
        let ftyp = bx(b"ftyp", b"iso5\0\0\0\x01");
        let moov = bx(b"moov", &[0; 16]);
        let mdat = bx(b"mdat", &[0; 32]);
        let rel = file("rel.m4a", [ftyp.clone(), moov.clone(), moof(0x020000), mdat.clone()].concat());
        let abs = file("abs.m4a", [ftyp.clone(), moov.clone(), moof(0x000001), mdat.clone()].concat());
        let mfra =
            file("mfra.m4a", [ftyp.clone(), moov.clone(), moof(0x020000), mdat.clone(), bx(b"mfra", &[])].concat());
        let plain = file("plain.m4a", [ftyp, moov, mdat].concat());
        assert!(fragments_relative(&rel).unwrap());
        assert!(!fragments_relative(&abs).unwrap());
        assert!(!fragments_relative(&mfra).unwrap());
        assert!(fragments_relative(&plain).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tags a real fragmented file made by ffmpeg and checks it still decodes.
    /// Needs ffmpeg on PATH: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn tags_fragmented_mp4_made_by_ffmpeg() {
        let dir = std::env::temp_dir().join(format!("bili-dl-ff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, flags: &str| {
            let p = dir.join(name);
            let ok = std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=6",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "128k",
                ])
                .args(["-movflags", flags, "-frag_duration", "1000000"])
                .arg(&p)
                .status()
                .unwrap()
                .success();
            assert!(ok);
            p
        };
        let decodes = |p: &Path| {
            let out = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(p)
                .args(["-map", "0:a", "-f", "null", "-"])
                .output()
                .unwrap();
            assert!(out.status.success() && out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        // DASH-style: relative offsets, a sidx, no mfra.
        let rel = make("rel.m4a", "+frag_keyframe+empty_moov+default_base_moof+global_sidx+skip_trailer");
        // ffmpeg's plain fragmented output: absolute base offsets and an mfra.
        let abs = make("abs.m4a", "+frag_keyframe+empty_moov");
        assert!(fragments_relative(&rel).unwrap());
        assert!(!fragments_relative(&abs).unwrap());

        let cover = dir.join("cover.jpg");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=red:s=64x64", "-frames:v", "1"])
            .arg(&cover)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let jpeg = std::fs::read(&cover).unwrap();
        let info = Info {
            title: "晴天".into(),
            artist: "某UP主".into(),
            album: String::new(),
            comment: "https://www.bilibili.com/video/BV1GJ411x7h7".into(),
            cover: Some(jpeg),
        };
        write(&rel, &info).unwrap();
        decodes(&rel);
        let f = lofty::read_from_path(&rel).unwrap();
        let t = f.primary_tag().unwrap();
        assert_eq!(t.title().as_deref(), Some("晴天"));
        assert_eq!(t.artist().as_deref(), Some("某UP主"));
        assert_eq!(t.pictures().len(), 1);
        let secs = f.properties().duration().as_secs_f64();
        eprintln!("duration read back: {secs:.2}s");

        assert!(write(&abs, &info).is_err());
        decodes(&abs);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
