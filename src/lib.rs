//! Lightweight Bilibili audio downloader.
//!
//! - [`find`] pulls a video reference (BV / av id, bilibili.com URL, b23.tv
//!   short link) out of free text such as an app's share message.
//! - [`Bili`] talks to the public web API as a logged-out guest: search,
//!   video info, the DASH audio tracks, and saving a track to disk.
//!
//! Only what a logged-out browser can play is reachable: nothing here touches
//! member-only, paid or region-locked content.
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! let bili = bili_dl::Bili::new()?;
//! let (id, page) = bili.resolve("【晴天】 https://b23.tv/xxxxxxx").await?.expect("a link");
//! let video = bili.video(&id).await?;
//! let part = video.page(page).expect("part");
//! let saved = bili
//!     .save(&video, part, "Music".as_ref(), &Default::default(), |done, total| {
//!         eprintln!("{done} / {total:?}");
//!     })
//!     .await?;
//! println!("{}", saved.path.display());
//! # Ok(()) }
//! ```

mod api;
mod download;
mod link;
#[cfg(feature = "tags")]
mod tags;
mod wbi;

pub use api::{best_audio, ApiError, AudioKind, AudioStream, Bili, Page, SearchItem, SearchPage, Video};
pub use download::{file_name, SaveOptions, Saved};
pub use link::{find, Link, VideoId};

pub type Result<T, E = anyhow::Error> = std::result::Result<T, E>;
