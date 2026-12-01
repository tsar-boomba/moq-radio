//! Cover art, published as one latest-value track per size.
//!
//! Each track's groups hold two frames: a JSON [`Header`], then the image bytes. The header's
//! hash matches the `cover_hash` in the song's metadata, so a subscriber can tell which song a
//! cover belongs to (the tracks arrive independently).

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::Cursor,
    sync::Arc,
};

use image::{
    DynamicImage, GenericImageView, ImageFormat, codecs::jpeg::JpegEncoder, imageops::FilterType,
};
use moq_net::{bytes::Bytes, track};
use serde::Serialize;

use crate::latest;

/// The sizes published, each as its own track.
pub const COVER_SIZES: &[CoverSize] = &[
    CoverSize::Original,
    CoverSize::Max(700),
    CoverSize::Max(300),
];

/// JPEG quality of downscaled covers.
const JPEG_QUALITY: u8 = 85;

/// Publisher priority of cover tracks: below music and metadata, so a big image arriving with a
/// new song doesn't hold up the song's first audio.
pub const COVER_PRIORITY: u8 = 32;

/// Cover art as found in a song file.
#[derive(Debug)]
pub struct Cover {
    pub data: Bytes,
    pub mime: Option<String>,
    /// Identifies the image, for matching covers to songs and skipping repeats (an album's songs
    /// share a cover). Hex of a 64-bit hash of the bytes; only needs to be stable while the
    /// publisher runs.
    pub hash: String,
}

impl Cover {
    pub fn new(data: Vec<u8>, mime: Option<String>) -> Self {
        let mut hasher = DefaultHasher::new();
        data.hash(&mut hasher);
        Self {
            data: Bytes::from(data),
            mime,
            hash: format!("{:016x}", hasher.finish()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverSize {
    /// The image as embedded in the file, untouched.
    Original,
    /// Fit within this many pixels on each side, keeping the aspect ratio. Never upscaled: a
    /// smaller image is published as the original.
    Max(u32),
}

impl CoverSize {
    pub fn track_name(self) -> String {
        match self {
            Self::Original => "cover.original".to_string(),
            Self::Max(px) => format!("cover.{px}"),
        }
    }
}

/// First frame of each cover group.
#[derive(Debug, Serialize)]
struct Header<'a> {
    hash: &'a str,
    mime: Option<&'a str>,
    width: Option<u32>,
    height: Option<u32>,
}

/// The cover tracks of a broadcast.
pub struct CoverTracks {
    tracks: Vec<(CoverSize, latest::Sender)>,
    /// Hash of the cover last published, to skip republishing the same image.
    current: Option<String>,
}

impl CoverTracks {
    /// Creates a track for each of `sizes`. Returns them and the future that serves them, which
    /// must be polled for the tracks to work.
    pub fn create(
        broadcast: &moq_net::broadcast::Producer,
        sizes: &[CoverSize],
        info: track::Info,
    ) -> eyre::Result<(
        Self,
        impl Future<Output = eyre::Result<()>> + Send + 'static,
    )> {
        let mut tracks = Vec::with_capacity(sizes.len());
        let mut serving = tokio::task::JoinSet::new();
        for &size in sizes {
            let (sender, serve) = latest::create(broadcast, &size.track_name(), info.clone())?;
            tracks.push((size, sender));
            serving.spawn(serve);
        }

        let serve = async move {
            while let Some(res) = serving.join_next().await {
                res??;
            }
            Ok(())
        };
        Ok((
            Self {
                tracks,
                current: None,
            },
            serve,
        ))
    }

    /// Publishes `cover` at every size. A song without a cover publishes nothing: its metadata
    /// has no `cover_hash`, which tells subscribers to show none.
    pub async fn update(&mut self, cover: Option<Arc<Cover>>) -> eyre::Result<()> {
        let Some(cover) = cover else {
            return Ok(());
        };
        if self.current.as_deref() == Some(&cover.hash) {
            return Ok(());
        }

        let sizes: Vec<CoverSize> = self.tracks.iter().map(|(size, _)| *size).collect();
        let hash = cover.hash.clone();
        // Decoding and resizing are CPU-heavy; keep them off the async workers.
        let rendered = tokio::task::spawn_blocking(move || render(&cover, &sizes)).await?;

        for ((size, sender), frames) in self.tracks.iter().zip(rendered) {
            tracing::debug!(
                "cover {hash} at {size:?}: {} bytes",
                frames.get(1).map_or(0, |f| f.len())
            );
            sender.send_replace(Some(frames));
        }
        self.current = Some(hash);
        Ok(())
    }
}

/// The frames of `cover` at each of `sizes`.
fn render(cover: &Cover, sizes: &[CoverSize]) -> Vec<latest::Frames> {
    let image = match image::load_from_memory(&cover.data) {
        Ok(image) => Some(image),
        Err(err) => {
            // Publish what we have at every size; the subscriber may still be able to show it.
            tracing::warn!(
                "could not decode cover {}, publishing it as is: {err}",
                cover.hash
            );
            None
        }
    };
    let mime = cover.mime.clone().or_else(|| {
        image::guess_format(&cover.data)
            .ok()
            .map(|f| f.to_mime_type().to_string())
    });
    let original = || {
        frames(
            cover,
            mime.as_deref(),
            image.as_ref().map(|i| i.dimensions()),
            cover.data.clone(),
        )
    };

    sizes
        .iter()
        .map(|&size| match (size, &image) {
            (CoverSize::Max(px), Some(image)) if image.width() > px || image.height() > px => {
                match downscale(image, px) {
                    Ok((data, dims)) => frames(
                        cover,
                        Some(ImageFormat::Jpeg.to_mime_type()),
                        Some(dims),
                        data,
                    ),
                    Err(err) => {
                        tracing::warn!("could not downscale cover {} to {px}: {err}", cover.hash);
                        original()
                    }
                }
            }
            _ => original(),
        })
        .collect()
}

/// `image` fit within `px` × `px`, as JPEG.
fn downscale(image: &DynamicImage, px: u32) -> eyre::Result<(Bytes, (u32, u32))> {
    let resized = image.resize(px, px, FilterType::Lanczos3);
    // JPEG has no alpha channel.
    let rgb = resized.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode_image(&rgb)?;
    Ok((Bytes::from(out.into_inner()), resized.dimensions()))
}

fn frames(
    cover: &Cover,
    mime: Option<&str>,
    dims: Option<(u32, u32)>,
    data: Bytes,
) -> latest::Frames {
    let header = Header {
        hash: &cover.hash,
        mime,
        width: dims.map(|d| d.0),
        height: dims.map(|d| d.1),
    };
    let header = serde_json::to_vec(&header).expect("cover header serializes");
    Arc::from([Bytes::from(header), data])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(frames: &latest::Frames) -> serde_json::Value {
        serde_json::from_slice(&frames[0]).unwrap()
    }

    #[test]
    fn renders_sizes() {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(1000, 500)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let cover = Cover::new(png.into_inner(), None);

        let rendered = render(
            &cover,
            &[
                CoverSize::Original,
                CoverSize::Max(700),
                CoverSize::Max(2000),
            ],
        );

        // Original: untouched bytes, mime guessed from them.
        assert_eq!(rendered[0][1], cover.data);
        let h = header(&rendered[0]);
        assert_eq!(h["mime"], "image/png");
        assert_eq!(
            (h["width"].as_u64(), h["height"].as_u64()),
            (Some(1000), Some(500))
        );
        assert_eq!(h["hash"], cover.hash.as_str());

        // Downscaled to fit, keeping the aspect ratio, as JPEG.
        let h = header(&rendered[1]);
        assert_eq!(h["mime"], "image/jpeg");
        assert_eq!(
            (h["width"].as_u64(), h["height"].as_u64()),
            (Some(700), Some(350))
        );
        assert!(image::load_from_memory_with_format(&rendered[1][1], ImageFormat::Jpeg).is_ok());

        // Never upscaled.
        assert_eq!(rendered[2][1], cover.data);
    }
}
