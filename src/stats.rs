//! Nerd stats for each audio track, on a `<track>.stats` latest-value track

use std::time::{Duration, Instant};

use moq_net::{Timescale, bytes::Bytes, track};
use serde::Serialize;
use symphonia::core::codecs::audio::{
    AudioCodecParameters,
    well_known::{CODEC_ID_AAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS},
};

use crate::latest;

pub const SUFFIX: &str = ".stats";

const INTERVAL: Duration = Duration::from_secs(1);
const PRIORITY: u8 = 48;

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TrackStats {
    pub codec: &'static str,
    /// Of the song file, music only
    pub container: Option<&'static str>,
    pub sample_rate: u32,
    pub channels: usize,
    pub bits_per_sample: Option<u32>,
    /// Bits per second over the last few seconds
    pub bitrate: u64,
    /// What the encoder aims for, opus tracks only
    pub target_bitrate: Option<u64>,
    pub frame_ms: f64,
    pub group_ms: u64,
    pub publish_delay_ms: u64,
    /// Radio only
    pub mix_delay_ms: Option<u64>,
    /// Voice auto gain
    pub gain_db: Option<f32>,
}

pub fn codec_name(params: &AudioCodecParameters) -> &'static str {
    match params.codec {
        CODEC_ID_OPUS => "opus",
        CODEC_ID_FLAC => "flac",
        CODEC_ID_AAC => "aac",
        CODEC_ID_MP3 => "mp3",
        _ => "unknown",
    }
}

pub struct StatsTrack {
    sender: latest::Sender,
    sent_at: Option<Instant>,
    last: Option<TrackStats>,
}

impl StatsTrack {
    /// `<track>.stats` on `broadcast`
    pub fn create(broadcast: &moq_net::broadcast::Producer, track: &str) -> eyre::Result<Self> {
        let name = format!("{track}{SUFFIX}");
        let (sender, serve) = latest::create(
            broadcast,
            &name,
            track::Info::default()
                .with_timescale(Timescale::MICRO)
                .with_priority(PRIORITY),
        )?;
        tokio::spawn(async move {
            if let Err(err) = serve.await {
                tracing::warn!("{name} track ended: {err:?}");
            }
        });
        Ok(Self {
            sender,
            sent_at: None,
            last: None,
        })
    }

    /// At most once per [`INTERVAL`], and only if something changed
    pub fn update(&mut self, stats: impl FnOnce() -> TrackStats) -> eyre::Result<()> {
        if self.sent_at.is_some_and(|at| at.elapsed() < INTERVAL) {
            return Ok(());
        }
        self.sent_at = Some(Instant::now());
        let stats = stats();
        if self.last.as_ref() == Some(&stats) {
            return Ok(());
        }
        let frame = Bytes::from(serde_json::to_vec(&stats)?);
        self.sender.send_replace(Some([frame].into()));
        self.last = Some(stats);
        Ok(())
    }
}
