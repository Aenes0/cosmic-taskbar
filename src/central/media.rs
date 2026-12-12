// SPDX-License-Identifier: GPL-3.0-only

//! What's playing, from MPRIS: every player with something loaded, those
//! playing first.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
    time::{Duration, Instant},
};

use cosmic::iced::{Subscription, stream};
use futures::{SinkExt, StreamExt, channel::mpsc};
use zbus::{
    MatchRule, MessageStream, fdo,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue},
};

const PATH: &str = "/org/mpris/MediaPlayer2";
const PREFIX: &str = "org.mpris.MediaPlayer2.";

#[derive(Clone, Debug, PartialEq)]
pub struct Media {
    pub service: String,
    /// The player's name, like "Spotify".
    pub player: String,
    pub title: String,
    pub artist: String,
    /// The cover, saved locally.
    pub art: Option<PathBuf>,
    /// The cover's color, to tint the card with.
    pub color: Option<[u8; 3]>,
    pub playing: bool,
    pub track: Option<OwnedObjectPath>,
    /// Microseconds.
    pub length: i64,
    /// Microseconds, as of `at`.
    pub position: i64,
    pub at: Instant,
    pub can_next: bool,
    pub can_previous: bool,
}

impl Media {
    /// Where playback is now, counting from when it was read.
    pub fn position_now(&self) -> i64 {
        let elapsed = if self.playing {
            self.at.elapsed().as_micros() as i64
        } else {
            0
        };
        (self.position + elapsed).min(self.length.max(0))
    }
}

#[zbus::proxy(interface = "org.mpris.MediaPlayer2.Player", default_path = "/org/mpris/MediaPlayer2")]
trait Player {
    fn play_pause(&self) -> zbus::Result<()>;
    fn next(&self) -> zbus::Result<()>;
    fn previous(&self) -> zbus::Result<()>;
    fn set_position(&self, track: &ObjectPath<'_>, position: i64) -> zbus::Result<()>;
    #[zbus(property)]
    fn playback_status(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn metadata(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
    #[zbus(property)]
    fn position(&self) -> zbus::Result<i64>;
    #[zbus(property)]
    fn can_go_next(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn can_go_previous(&self) -> zbus::Result<bool>;
}

#[zbus::proxy(interface = "org.mpris.MediaPlayer2", default_path = "/org/mpris/MediaPlayer2")]
trait MediaPlayer {
    #[zbus(property)]
    fn identity(&self) -> zbus::Result<String>;
}

async fn player(conn: &zbus::Connection, service: &str) -> zbus::Result<PlayerProxy<'static>> {
    PlayerProxy::builder(conn)
        .destination(service.to_owned())?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

fn text(metadata: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let value = metadata.get(key)?;
    String::try_from(value.clone())
        .ok()
        .or_else(|| Vec::<String>::try_from(value.clone()).ok().map(|v| v.join(", ")))
}

/// A cover's side, as kept: twice the largest it is shown (56), so it
/// stays sharp. At full size, decoding it again each time its card is drawn
/// would cost far more than showing it.
const COVER_SIDE: u32 = 112;

/// The square in a picture's middle, made small.
fn square_cover(image: &image::DynamicImage) -> image::DynamicImage {
    let side = image.width().min(image.height());
    let square = image.crop_imm((image.width() - side) / 2, (image.height() - side) / 2, side, side);
    if side > COVER_SIDE { square.thumbnail(COVER_SIDE, COVER_SIDE) } else { square }
}

/// The folder of the covers under the cache folder `cache`: the one the janitor sweeps.
fn covers_dir(cache: PathBuf) -> PathBuf {
    cache
        .join(crate::central::APP_ID)
        .join(crate::shell::janitor::COVERS_DIR)
}

/// Marks a reused cover as new: the janitor discards by the oldest date, and a cover in use must
/// not be the first to go. A failure is only logged; the cover is reused all the same.
fn renew(cover: &std::path::Path) {
    let renewed = std::fs::File::options()
        .write(true)
        .open(cover)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
    if let Err(err) = renewed {
        tracing::debug!("cannot renew the cover {}: {err}", cover.display());
    }
}

/// Whether the cover is already made, in which case it is reused and its date renewed (off the
/// async thread: it is file I/O).
async fn reuse(cover: &std::path::Path) -> bool {
    if !cover.exists() {
        return false;
    }
    let path = cover.to_owned();
    _ = tokio::task::spawn_blocking(move || renew(&path)).await;
    true
}

/// A square local copy of the cover: players give a `file://` path or a web
/// address, and browsers a video's wide thumbnail, the art in its middle.
async fn cover(url: &str) -> Option<PathBuf> {
    let dir = covers_dir(
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?,
    );
    let local = url.strip_prefix("file://").map(PathBuf::from);
    if local.is_none() && !url.starts_with("http") {
        return None;
    }
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    // Browsers write each cover over the same file.
    if let Some(path) = &local {
        crate::central::host::modified(path).await?.hash(&mut hasher);
    }
    let name = format!("{:016x}", hasher.finish());
    // The side in the name: those kept at full size, before, are made again.
    let square = dir.join(format!("{name}-{COVER_SIDE}.png"));
    if reuse(&square).await {
        return Some(square);
    }
    tokio::fs::create_dir_all(&dir).await.ok()?;
    let bytes = match &local {
        Some(path) => crate::central::host::read(path).await?,
        None => {
            let output = crate::central::host::command("curl", &[])
                .args(["-sfL", "--max-time", "5", url])
                .output()
                .await
                .ok()?;
            if !output.status.success() {
                return None;
            }
            output.stdout
        }
    };
    let saved = square.clone();
    let cropped = tokio::task::spawn_blocking(move || {
        // Browsers save it without an extension: tell the format by its bytes.
        square_cover(&image::load_from_memory(&bytes)?).save(&saved)?;
        Ok::<(), image::ImageError>(())
    })
    .await;
    match cropped {
        Ok(Ok(())) => Some(square),
        Ok(Err(err)) => {
            tracing::debug!("cannot crop the cover: {err}");
            // Shown as it is, if the sandbox lets it be seen.
            local.filter(|_| !crate::central::host::in_flatpak())
        }
        Err(_) => None,
    }
}

/// A cover's color: its pixels averaged, the more colorful counting more,
/// as phones tint their players. Kept next to the cover, once worked out.
async fn cover_color(path: &std::path::Path) -> Option<[u8; 3]> {
    let kept = path.with_extension("rgb");
    if let Ok(bytes) = tokio::fs::read(&kept).await
        && let [r, g, b] = bytes[..]
    {
        return Some([r, g, b]);
    }
    let path = path.to_owned();
    let color = tokio::task::spawn_blocking(move || {
        let image = image::open(&path).ok()?.thumbnail(24, 24).to_rgb8();
        let (mut sum, mut weights) = ([0.0f32; 3], 0.0f32);
        for pixel in image.pixels() {
            let [r, g, b] = pixel.0.map(f32::from);
            let saturation = (r.max(g).max(b) - r.min(g).min(b)) / 255.0;
            let weight = 0.05 + saturation * saturation;
            sum = [sum[0] + r * weight, sum[1] + g * weight, sum[2] + b * weight];
            weights += weight;
        }
        (weights > 0.0).then(|| sum.map(|channel| (channel / weights).round() as u8))
    })
    .await
    .ok()??;
    // only for our own copies, in the cache
    if kept.starts_with(std::env::temp_dir()) || kept.to_string_lossy().contains(crate::central::APP_ID) {
        _ = tokio::fs::write(&kept, color).await;
    }
    Some(color)
}

async fn read(conn: &zbus::Connection, service: &str) -> zbus::Result<Media> {
    let proxy = player(conn, service).await?;
    let metadata = proxy.metadata().await.unwrap_or_default();
    let art = match text(&metadata, "mpris:artUrl") {
        Some(url) => cover(&url).await,
        None => None,
    };
    let color = match &art {
        Some(path) => cover_color(path).await,
        None => None,
    };
    let identity = MediaPlayerProxy::builder(conn)
        .destination(service.to_owned())?
        .build()
        .await?
        .identity()
        .await
        .unwrap_or_else(|_| service.trim_start_matches(PREFIX).to_owned());
    Ok(Media {
        service: service.to_owned(),
        player: identity,
        title: text(&metadata, "xesam:title").unwrap_or_default(),
        artist: text(&metadata, "xesam:artist").unwrap_or_default(),
        art,
        color,
        playing: proxy.playback_status().await? == "Playing",
        track: metadata
            .get("mpris:trackid")
            .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok()),
        length: metadata
            .get("mpris:length")
            .and_then(|v| i64::try_from(v.clone()).ok().or_else(|| u64::try_from(v.clone()).ok().map(|l| l as i64)))
            .unwrap_or(0),
        position: proxy.position().await.unwrap_or(0),
        at: Instant::now(),
        can_next: proxy.can_go_next().await.unwrap_or(false),
        can_previous: proxy.can_go_previous().await.unwrap_or(false),
    })
}

/// The players with something loaded, those playing first.
async fn players(conn: &zbus::Connection) -> Vec<Media> {
    let Ok(dbus) = fdo::DBusProxy::new(conn).await else {
        return Vec::new();
    };
    let names = dbus.list_names().await.unwrap_or_default();
    let mut players = Vec::new();
    // playerctld mirrors another player.
    for name in names
        .iter()
        .filter(|n| n.starts_with(PREFIX) && !n.ends_with(".playerctld"))
    {
        let media = match read(conn, name).await {
            Ok(media) => media,
            Err(err) => {
                tracing::debug!("cannot read {name}: {err}");
                continue;
            }
        };
        if !media.title.is_empty() {
            players.push(media);
        }
    }
    // Stable: the order players came in otherwise.
    players.sort_by_key(|m| !m.playing);
    players
}

pub fn subscription() -> Subscription<Vec<Media>> {
    Subscription::run_with("media", |_| {
        stream::channel(4, |mut output: mpsc::Sender<Vec<Media>>| async move {
            let Ok(conn) = crate::shell::dbus::session().await else {
                return futures::future::pending().await;
            };
            let rules = [
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .path(PATH)
                    .unwrap()
                    .interface("org.freedesktop.DBus.Properties")
                    .unwrap()
                    .build(),
                // A jump in what's playing, which changes no property.
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .path(PATH)
                    .unwrap()
                    .interface("org.mpris.MediaPlayer2.Player")
                    .unwrap()
                    .member("Seeked")
                    .unwrap()
                    .build(),
                // Players come and go. Only theirs: all of the bus's would
                // fill the queue and hold up the other signals.
                MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .sender("org.freedesktop.DBus")
                    .unwrap()
                    .member("NameOwnerChanged")
                    .unwrap()
                    .arg0ns("org.mpris.MediaPlayer2")
                    .unwrap()
                    .build(),
            ];
            let mut streams = Vec::new();
            for rule in rules {
                if let Ok(stream) = MessageStream::for_match_rule(rule, &conn, Some(64)).await {
                    streams.push(stream);
                }
            }
            let mut changes = futures::stream::select_all(streams);
            loop {
                if output.send(players(&conn).await).await.is_err() {
                    return;
                }
                if changes.next().await.is_none() {
                    return futures::future::pending().await;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                while futures::FutureExt::now_or_never(changes.next())
                    .flatten()
                    .is_some()
                {}
            }
        })
    })
}

#[derive(Clone, Copy, Debug)]
pub enum Control {
    PlayPause,
    Next,
    Previous,
}

pub async fn control(service: String, control: Control) -> zbus::Result<()> {
    let conn = crate::shell::dbus::session().await?;
    let proxy = player(&conn, &service).await?;
    match control {
        Control::PlayPause => proxy.play_pause().await,
        Control::Next => proxy.next().await,
        Control::Previous => proxy.previous().await,
    }
}

pub async fn seek(service: String, track: OwnedObjectPath, position: i64) -> zbus::Result<()> {
    let conn = crate::shell::dbus::session().await?;
    player(&conn, &service)
        .await?
        .set_position(&track, position)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_thumbnail_becomes_a_small_square_from_its_middle() {
        let wide = image::DynamicImage::new_rgb8(1280, 720);
        let cover = square_cover(&wide);
        assert_eq!((cover.width(), cover.height()), (COVER_SIDE, COVER_SIDE));
    }

    #[test]
    fn a_small_cover_is_not_blown_up() {
        let small = image::DynamicImage::new_rgb8(84, 100);
        let cover = square_cover(&small);
        assert_eq!((cover.width(), cover.height()), (84, 84));
    }

    /// A unique, empty directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("central_media_{}_{name}", std::process::id()));
            _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn age(path: &std::path::Path, to: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(to))
            .expect("age the file");
    }

    #[test]
    fn the_covers_live_in_the_folder_the_janitor_sweeps() {
        let dir = covers_dir(PathBuf::from("/some/cache"));
        assert_eq!(
            dir,
            PathBuf::from("/some/cache")
                .join(crate::central::APP_ID)
                .join(crate::shell::janitor::COVERS_DIR)
        );
    }

    #[tokio::test]
    async fn reusing_a_cover_renews_its_date_and_leaves_it_as_it_is() {
        let temp = TempDir::new("reuse");
        let cover = temp.0.join("0123456789abcdef-112.png");
        std::fs::write(&cover, b"the pixels").expect("write the cover");
        let aged = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        age(&cover, aged);

        assert!(reuse(&cover).await, "a cover that is there is reused");
        let modified = std::fs::metadata(&cover).and_then(|m| m.modified()).expect("mtime");
        assert!(
            modified > aged + Duration::from_secs(3600),
            "reusing the cover did not renew its date"
        );
        assert_eq!(std::fs::read(&cover).expect("the cover"), b"the pixels");
    }

    #[tokio::test]
    async fn a_cover_that_is_not_there_is_not_reused() {
        let temp = TempDir::new("missing");
        let cover = temp.0.join("nothing-112.png");
        assert!(!reuse(&cover).await);
        assert!(!cover.exists(), "asking must not make the file");
    }

    #[test]
    fn a_date_that_cannot_be_renewed_does_not_stop_the_reuse() {
        // No file: the renewal fails (and is only logged), it neither panics nor reports.
        let temp = TempDir::new("norenew");
        renew(&temp.0.join("gone.png"));
    }
}
