//! Writes audio frames to a track in timeline-aligned groups, each starting with a TAF header

use std::time::{Duration, Instant};

use moq_net::{Timestamp, bytes::BytesMut, group, track};
use symphonia::core::{
    audio::Channels,
    codecs::audio::{AudioCodecParameters, well_known::CODEC_ID_OPUS},
};

use crate::{
    taf::{self, EncodedTaf},
    timeline,
};

/// Stop writing after this long with no subscribers
const IDLE_AFTER: Duration = Duration::from_secs(30);

pub struct FrameWriter {
    track: track::Producer,
    group: Option<group::Producer>,
    /// Timeline slot of the open group
    group_slot: u64,
    taf: EncodedTaf,
    last_demand: Instant,
    idle: bool,
}

impl FrameWriter {
    pub fn new(track: track::Producer) -> Self {
        Self {
            track,
            group: None,
            group_slot: 0,
            taf: EncodedTaf::default(),
            last_demand: Instant::now(),
            idle: false,
        }
    }

    /// Drops frames while nobody's been subscribed for a while
    pub fn write(
        &mut self,
        taf: &EncodedTaf,
        data: &[u8],
        timestamp_micros: u64,
    ) -> eyre::Result<()> {
        if !self.wanted()? {
            return Ok(());
        }

        let slot = timeline::group_slot(timestamp_micros);
        if self.group.is_some() && (&self.taf != taf || self.group_slot != slot) {
            self.finish_group()?;
        }

        let mut frame = BytesMut::with_capacity(taf.len() + data.len());
        if self.group.is_none() {
            self.group = Some(self.track.append_group()?);
            self.group_slot = slot;
            self.taf = taf.clone();
            taf.write_to(&mut frame);
        }
        frame.extend_from_slice(data);

        let group = self.group.as_mut().unwrap();
        group.write_frame(Timestamp::from_micros(timestamp_micros)?, frame.freeze())?;
        Ok(())
    }

    /// False once nobody's been subscribed for a while
    pub fn wanted(&mut self) -> eyre::Result<bool> {
        let now = Instant::now();
        if self.track.subscription().is_some() {
            self.last_demand = now;
        }
        let idle = now.duration_since(self.last_demand) >= IDLE_AFTER;
        if idle != self.idle {
            self.idle = idle;
            let name = self.track.name();
            if idle {
                tracing::info!("no subscribers to {name} for {IDLE_AFTER:?}, pausing writes");
                // so we resume with a new group (and TAF)
                self.finish_group()?;
            } else {
                tracing::info!("subscriber joined {name}, resuming writes");
            }
        }
        Ok(!idle)
    }

    fn finish_group(&mut self) -> eyre::Result<()> {
        if let Some(group) = self.group.take() {
            group.finish()?;
        }
        Ok(())
    }
}

/// TAF for 48kHz opus
pub fn opus_taf(channels: u16) -> eyre::Result<EncodedTaf> {
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(CODEC_ID_OPUS)
        .with_sample_rate(48_000)
        .with_channels(Channels::Discrete(channels));
    taf::encode(&params)
}
