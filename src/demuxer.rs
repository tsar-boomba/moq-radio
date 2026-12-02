use std::{ops::Deref, sync::Arc};

use eyre::{ContextCompat, eyre};
use serde::{Deserialize, Serialize};
use symphonia::core::{
    codecs::audio::{
        AudioCodecId, AudioCodecParameters,
        well_known::{CODEC_ID_AAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS},
    },
    common::Limit,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::{FromTokio, MediaSource, MediaSourceStream, MediaSourceStreamOptions},
    meta::{MetadataOptions, RawValue, StandardTag, StandardVisualKey, Tag, Visual},
    packet::Packet as SymphoniaPacket,
    units::{Time, TimeBase},
};

use crate::{
    cover::Cover,
    tags::{SongTags, TAG_LIMIT, YearKind, Years, parse_flag, parse_number},
};

/// Embedded pictures bigger than this are skipped.
const VISUAL_LIMIT: usize = 16 * 1024 * 1024;

const SUPPORTED_CODEC_IDS: &[AudioCodecId] =
    &[CODEC_ID_AAC, CODEC_ID_OPUS, CODEC_ID_FLAC, CODEC_ID_MP3];

pub struct Demuxer {
    format_reader: Box<dyn FormatReader>,
    metadata: Option<Arc<Metadata>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Metadata {
    tags: SongTags,
    #[serde(skip)]
    audio_codec_params: AudioCodecParameters,
    #[serde(skip)]
    time_base: TimeBase,
    /// e.g. mp4, ogg
    #[serde(skip)]
    container: Option<&'static str>,
    duration_micros: u64,
    /// Only set for the playing song so the library doesn't hold every cover
    #[serde(skip)]
    cover: Option<Arc<Cover>>,

    cover_hash: Option<String>,
}

#[derive(Clone)]
pub struct Packet {
    packet: SymphoniaPacket,
    metadata: Arc<Metadata>,
    duration_micros: u64,
}

impl Demuxer {
    /// Probes input for format and returns `Self` if it is recognized.
    pub async fn from_media_source(
        media_source: Box<dyn MediaSource<Error = symphonia::core::io::Error> + Sync + 'static>,
    ) -> eyre::Result<Self> {
        let format_reader = symphonia::default::get_probe()
            .probe(
                &Hint::default(),
                MediaSourceStream::new(
                    media_source,
                    MediaSourceStreamOptions {
                        buffer_len: 1024 * 1024,
                    },
                ),
                FormatOptions::default(),
                MetadataOptions::default()
                    .limit_tag_bytes(Limit::Maximum(TAG_LIMIT))
                    .limit_visual_bytes(Limit::Maximum(VISUAL_LIMIT)),
            )
            .await?;

        Ok(Self {
            format_reader,
            metadata: None,
        })
    }

    /// Probes file for format and returns `Self` if it is recognized.
    pub async fn from_file(file: tokio::fs::File) -> eyre::Result<Self> {
        Self::from_media_source(Box::new(FromTokio::new(file))).await
    }

    pub async fn metadata(&mut self) -> eyre::Result<Metadata> {
        let mut meta = Metadata::default();
        let track = self
            .format_reader
            .default_track(TrackType::Audio)
            .context("unreadable")?;
        let Some(audio_codec_params) = track.codec_params.as_ref().and_then(|p| p.audio()).cloned()
        else {
            return Err(eyre!("no audio track found"));
        };

        if !SUPPORTED_CODEC_IDS.contains(&audio_codec_params.codec) {
            return Err(eyre!("unsupported audio codec"));
        }

        meta.audio_codec_params = audio_codec_params;
        meta.container = Some(match self.format_reader.format_info().short_name {
            "isomp4" => "mp4",
            name => name,
        });
        meta.time_base = track.time_base.context("missing time base")?;
        meta.duration_micros = duration_micros(
            &meta.time_base,
            track
                .duration
                .map(|d| d.get())
                .or(track.num_frames)
                .unwrap_or(0),
        );
        let mut years = Years::default();
        if let Some(rev) = self.format_reader.metadata().skip_to_latest() {
            collect_tags(&rev.media.tags, &mut meta.tags, &mut years);
        }
        if meta.tags.year == 0 {
            meta.tags.year = years.resolve();
        }

        Ok(meta)
    }

    /// Front cover, or else the first picture
    pub fn cover(&mut self) -> Option<Cover> {
        let mut log = self.format_reader.metadata();
        let rev = log.skip_to_latest()?;
        let visuals = &rev.media.visuals;
        let visual = visuals
            .iter()
            .find(|v| v.usage == Some(StandardVisualKey::FrontCover))
            .or_else(|| visuals.first())?;
        cover_from_visual(visual)
    }

    /// Jumps to about `micros`. Returns where playback should resume, packets
    /// ending before it are lead-in to drop. Reset the decoder after
    pub async fn seek(&mut self, micros: u64) -> eyre::Result<u64> {
        let track = self
            .format_reader
            .default_track(TrackType::Audio)
            .context("unreadable")?;
        let (id, time_base) = (track.id, track.time_base.context("missing time base")?);
        let time = Time::try_from_secs_f64(micros as f64 / 1_000_000.0).context("bad seek time")?;
        let seeked = self
            .format_reader
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(id),
                },
            )
            .await?;
        Ok(duration_micros(
            &time_base,
            u64::try_from(seeked.required_ts.get()).unwrap_or(0),
        ))
    }

    pub async fn next_packet(&mut self) -> eyre::Result<Option<Packet>> {
        let track = self
            .format_reader
            .default_track(TrackType::Audio)
            .cloned()
            .context("unreadable")?;
        let metadata = match self.metadata.as_ref() {
            Some(metadata) => metadata.clone(),
            None => {
                let mut metadata = self.metadata().await?;
                metadata.cover = self.cover().map(Arc::new);
                metadata.cover_hash = metadata.cover.as_ref().map(|c| c.hash.clone());
                let metadata = Arc::new(metadata);
                self.metadata = Some(metadata.clone());
                metadata
            }
        };

        loop {
            match self.format_reader.next_packet().await? {
                Some(packet) => {
                    if packet.track_id != track.id {
                        continue;
                    }

                    let duration_micros = duration_micros(&metadata.time_base, packet.dur.get());

                    return Ok(Some(Packet {
                        packet,
                        metadata,
                        duration_micros,
                    }));
                }
                None => return Ok(None),
            }
        }
    }
}

fn cover_from_visual(visual: &Visual) -> Option<Cover> {
    (!visual.data.is_empty()).then(|| Cover::new(visual.data.to_vec(), visual.media_type.clone()))
}

impl Metadata {
    pub fn tags(&self) -> &SongTags {
        &self.tags
    }

    pub fn total_micros(&self) -> u64 {
        self.duration_micros
    }

    pub fn cover(&self) -> Option<&Arc<Cover>> {
        self.cover.as_ref()
    }

    pub fn container(&self) -> Option<&'static str> {
        self.container
    }
}

impl Packet {
    pub fn metadata(&self) -> &Arc<Metadata> {
        &self.metadata
    }

    /// ptr equality
    pub fn same_meta(&self, other: &Arc<Metadata>) -> bool {
        Arc::ptr_eq(&self.metadata, other)
    }

    pub fn params(&self) -> &AudioCodecParameters {
        &self.metadata.audio_codec_params
    }

    pub fn duration_micros(&self) -> u64 {
        self.duration_micros
    }

    /// When it plays, from the start of the song
    pub fn start_micros(&self) -> u64 {
        duration_micros(
            &self.metadata.time_base,
            u64::try_from(self.packet.pts.get()).unwrap_or(0),
        )
    }
}

impl Deref for Packet {
    type Target = SymphoniaPacket;

    fn deref(&self) -> &Self::Target {
        &self.packet
    }
}

/// Vorbis `ARTISTS` or MP4's `com.apple.iTunes:ARTISTS`
fn is_artists_key(key: &str) -> bool {
    let name = key.rsplit(':').next().unwrap_or(key);
    name.eq_ignore_ascii_case("ARTISTS")
}

fn raw_str(value: &RawValue) -> Option<&str> {
    match value {
        RawValue::String(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Resolve `years` once every tag is in
fn collect_tags(tags: &[Tag], out: &mut SongTags, years: &mut Years) {
    for tag in tags {
        let key = tag.raw.key.as_str();
        if is_artists_key(key) {
            if let Some(v) = raw_str(&tag.raw.value) {
                out.artists_tag.push(String::from(v));
            }
            continue;
        }
        match &tag.std {
            Some(StandardTag::TrackTitle(s)) => {
                out.title.get_or_insert_with(|| String::from(s.as_str()));
            }
            Some(StandardTag::Artist(s)) => out.artists.push(String::from(s.as_str())),
            Some(StandardTag::AlbumArtist(s)) => out.album_artists.push(String::from(s.as_str())),
            Some(StandardTag::Album(s)) => {
                out.album.get_or_insert_with(|| String::from(s.as_str()));
            }
            Some(StandardTag::TrackNumber(n)) if out.track == 0 => {
                out.track = u16::try_from(*n).unwrap_or(0)
            }
            Some(StandardTag::DiscNumber(n)) if out.disc == 0 => {
                out.disc = u16::try_from(*n).unwrap_or(0)
            }
            Some(StandardTag::ReleaseDate(s)) => years.add(YearKind::Release, s),
            Some(StandardTag::ReleaseYear(y)) => years.add_year(YearKind::Release, *y),
            Some(StandardTag::RecordingDate(s)) => years.add(YearKind::Recording, s),
            Some(StandardTag::RecordingYear(y)) => years.add_year(YearKind::Recording, *y),
            Some(StandardTag::OriginalReleaseDate(s)) => years.add(YearKind::OriginalRelease, s),
            Some(StandardTag::OriginalReleaseYear(y)) => {
                years.add_year(YearKind::OriginalRelease, *y)
            }
            Some(StandardTag::OriginalRecordingDate(s)) => {
                years.add(YearKind::OriginalRecording, s)
            }
            Some(StandardTag::OriginalRecordingYear(y)) => {
                years.add_year(YearKind::OriginalRecording, *y)
            }
            Some(StandardTag::CompilationFlag(b)) => out.compilation |= *b,
            Some(_) => {}
            // Values Symphonia couldn't parse, like a track number of " 3/12".
            None => {
                let Some(v) = raw_str(&tag.raw.value) else {
                    continue;
                };
                let is = |k: &str| key.eq_ignore_ascii_case(k);
                if (is("TRACKNUMBER") || is("TRACK")) && out.track == 0 {
                    out.track = parse_number(v);
                } else if (is("DISCNUMBER") || is("DISC")) && out.disc == 0 {
                    out.disc = parse_number(v);
                } else if is("COMPILATION") {
                    out.compilation |= parse_flag(v);
                }
            }
        }
    }
}

#[must_use]
pub fn duration_micros(time_base: &TimeBase, samples: u64) -> u64 {
    let ms = u128::from(samples) * u128::from(time_base.numer.get()) * 1000 * 1000
        / u128::from(time_base.denom.get());
    u64::try_from(ms).unwrap_or(u64::MAX)
}
