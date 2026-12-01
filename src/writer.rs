//! Writes audio frames to a track in timeline-aligned groups, each starting with a TAF header.
//! Every track goes out the same delay after its timestamps, so listeners can switch between them

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use moq_net::{
    Timestamp,
    bytes::{Bytes, BytesMut},
    group, track,
};
use symphonia::core::{
    audio::Channels,
    codecs::audio::{AudioCodecParameters, well_known::CODEC_ID_OPUS},
};

use tokio::sync::mpsc;

use crate::{
    taf::{self, EncodedTaf},
    timeline,
};

/// Stop writing after this long with no subscribers
const IDLE_AFTER: Duration = Duration::from_secs(30);

pub struct FrameWriter {
    track: track::Producer,
    /// To the task that writes frames once they're due, `delay` after their timestamps
    send: mpsc::UnboundedSender<Queued>,
    last_demand: Instant,
    idle: bool,
    /// Timestamp and size of recent frames, for the bitrate
    recent: VecDeque<(u64, usize)>,
}

/// How much history the bitrate covers
const BITRATE_WINDOW_MICROS: u64 = 5_000_000;

enum Queued {
    Frame {
        taf: EncodedTaf,
        data: Bytes,
        timestamp_micros: u64,
    },
    /// So writing resumes with a new group (and TAF)
    FinishGroup,
}

impl FrameWriter {
    pub fn new(track: track::Producer, delay: Duration) -> Self {
        let (send, recv) = mpsc::unbounded_channel();
        let name = track.name().to_owned();
        let groups = GroupWriter {
            track: track.clone(),
            group: None,
            group_slot: 0,
            taf: EncodedTaf::default(),
        };
        tokio::spawn(async move {
            if let Err(err) = groups.run(recv, delay).await {
                tracing::error!("writing {name} failed: {err:?}");
            }
        });
        Self {
            track,
            send,
            last_demand: Instant::now(),
            idle: false,
            recent: VecDeque::new(),
        }
    }

    /// Bits per second over the last few seconds
    pub fn bitrate(&self) -> u64 {
        let (Some(first), Some(last)) = (self.recent.front(), self.recent.back()) else {
            return 0;
        };
        let span = last.0.saturating_sub(first.0);
        if span == 0 {
            return 0;
        }
        // the last frame's duration isn't known, so leave it out
        let bytes: usize = self.recent.iter().rev().skip(1).map(|(_, b)| b).sum();
        bytes as u64 * 8 * 1_000_000 / span
    }

    /// Average frame length
    pub fn frame_ms(&self) -> f64 {
        let (Some(first), Some(last)) = (self.recent.front(), self.recent.back()) else {
            return 0.0;
        };
        let frames = self.recent.len().saturating_sub(1).max(1);
        last.0.saturating_sub(first.0) as f64 / frames as f64 / 1000.0
    }

    fn record(&mut self, timestamp_micros: u64, bytes: usize) {
        // a jump (resync, new song after a stall) starts over
        if self.recent.back().is_some_and(|(last, _)| {
            timestamp_micros < *last || timestamp_micros - last > 1_000_000
        }) {
            self.recent.clear();
        }
        self.recent.push_back((timestamp_micros, bytes));
        while self
            .recent
            .front()
            .is_some_and(|(ts, _)| ts + BITRATE_WINDOW_MICROS < timestamp_micros)
        {
            self.recent.pop_front();
        }
    }

    /// Goes out the writer's delay after `timestamp_micros`. Drops frames while nobody's
    /// been subscribed for a while
    pub fn write(
        &mut self,
        taf: &EncodedTaf,
        data: &[u8],
        timestamp_micros: u64,
    ) -> eyre::Result<()> {
        self.record(timestamp_micros, data.len());
        if !self.wanted()? {
            return Ok(());
        }
        self.queue(Queued::Frame {
            taf: taf.clone(),
            data: Bytes::copy_from_slice(data),
            timestamp_micros,
        })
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
                self.queue(Queued::FinishGroup)?;
            } else {
                tracing::info!("subscriber joined {name}, resuming writes");
            }
        }
        Ok(!idle)
    }

    fn queue(&self, queued: Queued) -> eyre::Result<()> {
        self.send
            .send(queued)
            .map_err(|_| eyre::eyre!("{} writer task ended", self.track.name()))
    }
}

struct GroupWriter {
    track: track::Producer,
    group: Option<group::Producer>,
    /// Timeline slot of the open group
    group_slot: u64,
    taf: EncodedTaf,
}

impl GroupWriter {
    async fn run(
        mut self,
        mut recv: mpsc::UnboundedReceiver<Queued>,
        delay: Duration,
    ) -> eyre::Result<()> {
        let delay = delay.as_micros() as u64;
        while let Some(queued) = recv.recv().await {
            match queued {
                Queued::Frame {
                    taf,
                    data,
                    timestamp_micros,
                } => {
                    let due = timestamp_micros + delay;
                    let now = timeline::now_micros()?;
                    if due > now {
                        tokio::time::sleep(Duration::from_micros(due - now)).await;
                    }
                    self.write(&taf, &data, timestamp_micros)?;
                }
                Queued::FinishGroup => self.finish_group()?,
            }
        }
        Ok(())
    }

    fn write(&mut self, taf: &EncodedTaf, data: &[u8], timestamp_micros: u64) -> eyre::Result<()> {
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
