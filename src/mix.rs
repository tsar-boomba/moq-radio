//! Radio track: the music with the voice mixed in (music ducked while talking), as stereo opus.
//! Mixes a bit behind the timeline so voice for each slot has arrived.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use moq_net::bytes::Bytes;
use symphonia::core::{packet::PacketRef, units};
use tokio::sync::{broadcast, mpsc, watch};

use crate::{
    decoder::Decoder,
    demuxer::Packet,
    resample::{Frame, Resampler, stereo},
    stats::{StatsTrack, TrackStats},
    taf::{self, EncodedTaf},
    timeline, writer,
};

pub const TRACK: &str = "radio";

const RATE: u32 = 48_000;
/// 20ms
const FRAME: usize = 960;
const FRAME_MICROS: u64 = 20_000;
const BITRATE: i32 = 128_000;

const DUCK_GAIN: f32 = 0.3;
const DUCK_ATTACK: Duration = Duration::from_millis(50);
const DUCK_RELEASE: Duration = Duration::from_millis(500);
/// Start ducking this far before the voice comes in
const DUCK_LOOKAHEAD: usize = 2_400;

/// Mix peaks above this get limited
const CEILING: f32 = 0.95;
const LIMIT_RELEASE: Duration = Duration::from_millis(100);

/// Music this far off where it should be gets placed again
const MAX_DRIFT_MICROS: u64 = 20_000;

/// A music packet and its timestamp
pub type MusicPacket = (Packet, u64);

/// 20ms of gated voice
#[derive(Debug, Clone)]
pub struct VoiceFrame {
    pub timestamp_micros: u64,
    pub samples: Arc<[f32]>,
    /// Whether the gate was open
    pub open: bool,
    /// `samples` as opus, for the voice tracks
    pub packet: Bytes,
    /// Auto gain applied
    pub gain_db: f32,
}

/// Voice shared by every station
#[derive(Debug, Clone)]
pub struct VoiceFeed {
    pub frames: broadcast::Sender<VoiceFrame>,
    /// Whether the gate is open
    pub live: watch::Receiver<bool>,
}

pub async fn run(
    track: moq_net::track::Producer,
    mut stats: StatsTrack,
    mut music: mpsc::Receiver<MusicPacket>,
    mut voice: Option<broadcast::Receiver<VoiceFrame>>,
    delays: timeline::Delays,
) -> eyre::Result<()> {
    let taf = writer::opus_taf(2)?;
    let mut writer = writer::FrameWriter::new(track, delays.publish);
    let mut encoder = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::Audio)?;
    encoder.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
    let mut packet = vec![0u8; 4000];

    let mut music_in = MusicIn::default();
    let mut music_buf = TimedBuffer::<Frame>::default();
    let mut voice_buf = TimedBuffer::<f32>::default();
    let mut open_buf = TimedBuffer::<bool>::default();
    let mut duck = 1.0f32;
    // peak envelope for the limiter
    let mut peak = 0f32;
    let release = (-1.0 / (LIMIT_RELEASE.as_secs_f32() * RATE as f32)).exp();
    let mut out = vec![0f32; FRAME * 2];
    let mut active = false;

    let delay = delays.mix.as_micros() as u64;
    let mut slot = slot_before(timeline::now_micros()?.saturating_sub(delay));

    loop {
        let now = timeline::now_micros()?;
        let due = slot + FRAME_MICROS + delay;
        if now > due + 500_000 {
            tracing::warn!("radio fell behind, resyncing");
            slot = slot_before(now - delay);
            continue;
        }

        tokio::select! {
            packet = music.recv() => {
                let Some((packet, ts)) = packet else {
                    return Ok(());
                };
                if active {
                    music_in.push(&packet, ts, &mut music_buf)?;
                }
            }
            frame = recv_voice(&mut voice) => {
                if active {
                    let at = sample_index(frame.timestamp_micros);
                    voice_buf.write(at, &frame.samples);
                    open_buf.write(at, &vec![frame.open; frame.samples.len()]);
                }
            }
            _ = tokio::time::sleep(Duration::from_micros(due.saturating_sub(now))) => {
                let wanted = writer.wanted()?;
                if !wanted {
                    // nobody listening, don't bother decoding or encoding
                    if active {
                        music_in = MusicIn::default();
                        music_buf = TimedBuffer::default();
                        voice_buf = TimedBuffer::default();
                        open_buf = TimedBuffer::default();
                    }
                    active = false;
                    slot += FRAME_MICROS;
                    continue;
                }
                active = true;

                let at = sample_index(slot);
                let music = music_buf.read(at, FRAME);
                let voice = voice_buf.read(at, FRAME);
                let talking = open_buf.read(at, FRAME + DUCK_LOOKAHEAD).contains(&true);
                let (target, ramp) = if talking { (DUCK_GAIN, DUCK_ATTACK) } else { (1.0, DUCK_RELEASE) };
                let step = (1.0 - DUCK_GAIN) / (ramp.as_secs_f32() * RATE as f32);
                for (i, ([l, r], v)) in music.iter().zip(&voice).enumerate() {
                    duck = if duck > target { (duck - step).max(target) } else { (duck + step).min(target) };
                    let (l, r) = (l * duck + v, r * duck + v);
                    // smooth limiter instead of hard clipping
                    peak = l.abs().max(r.abs()).max(peak * release);
                    let gain = (CEILING / peak).min(1.0);
                    out[i * 2] = l * gain;
                    out[i * 2 + 1] = r * gain;
                }

                let len = encoder.encode_float(&out, &mut packet)?;
                writer.write(&taf, &packet[..len], slot)?;
                stats.update(|| TrackStats {
                    codec: "opus",
                    sample_rate: RATE,
                    channels: 2,
                    bitrate: writer.bitrate(),
                    target_bitrate: Some(BITRATE as u64),
                    frame_ms: writer.frame_ms(),
                    group_ms: timeline::GROUP_MICROS / 1000,
                    publish_delay_ms: delays.publish.as_millis() as u64,
                    mix_delay_ms: Some(delays.mix.as_millis() as u64),
                    ..Default::default()
                })?;
                slot += FRAME_MICROS;
            }
        }
    }
}

/// Pending forever without voice
async fn recv_voice(voice: &mut Option<broadcast::Receiver<VoiceFrame>>) -> VoiceFrame {
    loop {
        let Some(recv) = voice else {
            return std::future::pending().await;
        };
        match recv.recv().await {
            Ok(frame) => return frame,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::debug!("radio mix lagged {n} voice frames");
            }
            Err(broadcast::error::RecvError::Closed) => *voice = None,
        }
    }
}

/// The 20ms slot `micros` is in
fn slot_before(micros: u64) -> u64 {
    micros / FRAME_MICROS * FRAME_MICROS
}

/// 48kHz samples since the epoch
fn sample_index(micros: u64) -> u64 {
    // 48 per ms, `* RATE` would overflow
    micros * 48 / 1_000
}

/// Decodes music and resamples it to 48kHz stereo, placed on the timeline
#[derive(Default)]
struct MusicIn {
    decoder: Option<(EncodedTaf, Decoder)>,
    resampler: Option<Resampler>,
    /// Where the next output sample goes
    next_out: u64,
    /// Timestamp the next packet should have
    expected: Option<u64>,
    frames: Vec<Frame>,
}

impl MusicIn {
    fn push(&mut self, packet: &Packet, ts: u64, buf: &mut TimedBuffer<Frame>) -> eyre::Result<()> {
        let packet_taf = taf::encode(packet.params())?;
        if self.decoder.as_ref().is_none_or(|(t, _)| *t != packet_taf) {
            // new song format
            let decoder = Decoder::from_audio_codec_params(packet.params())?;
            self.decoder = Some((packet_taf, decoder));
            self.expected = None;
        }
        if self
            .expected
            .is_none_or(|e| e.abs_diff(ts) > MAX_DRIFT_MICROS)
        {
            if self.expected.is_some() {
                tracing::debug!("radio music drifted, placing it again");
            }
            let rate = packet.params().sample_rate.unwrap_or(RATE);
            self.resampler = (rate != RATE)
                .then(|| Resampler::new(rate, RATE))
                .transpose()?;
            self.next_out = sample_index(ts);
        }
        self.expected = Some(ts + packet.duration_micros());

        let (_, decoder) = self.decoder.as_mut().unwrap();
        let audio = match decoder.decode_ref(PacketRef::new(
            0,
            units::Timestamp::ZERO,
            units::Duration::ZERO,
            &packet.data,
        )) {
            Ok(audio) => audio,
            Err(err) => {
                tracing::debug!("radio skipping music packet that failed to decode: {err}");
                return Ok(());
            }
        };

        self.frames.clear();
        match &mut self.resampler {
            Some(resampler) => resampler.process(&audio, &mut self.frames)?,
            None => {
                let (left, right) = stereo(&audio)?;
                self.frames
                    .extend(left.iter().zip(right).map(|(&l, &r)| [l, r]));
            }
        }
        buf.write(self.next_out, &self.frames);
        self.next_out += self.frames.len() as u64;
        Ok(())
    }
}

/// Samples placed by 48kHz sample index
#[derive(Default)]
struct TimedBuffer<S> {
    start: u64,
    samples: VecDeque<S>,
}

impl<S: Copy + Default> TimedBuffer<S> {
    /// Gaps get filled with silence, overlaps keep what was there
    fn write(&mut self, at: u64, data: &[S]) {
        let max_gap = u64::from(RATE);
        let end = self.start + self.samples.len() as u64;
        if self.samples.is_empty() || at > end + max_gap || at + max_gap < self.start {
            self.samples.clear();
            self.start = at;
            self.samples.extend(data);
            return;
        }
        let mut data = data;
        if at > end {
            self.samples
                .extend(std::iter::repeat_n(S::default(), (at - end) as usize));
        } else {
            let overlap = (end - at) as usize;
            data = data.get(overlap..).unwrap_or_default();
        }
        self.samples.extend(data);
    }

    /// Drops everything before `at`, then copies `n` samples from it, silence where there's none
    fn read(&mut self, at: u64, n: usize) -> Vec<S> {
        let drop = (at.saturating_sub(self.start) as usize).min(self.samples.len());
        self.samples.drain(..drop);
        self.start = (self.start + drop as u64).max(at);

        let offset = (self.start - at) as usize;
        (0..n)
            .map(|i| {
                i.checked_sub(offset)
                    .and_then(|i| self.samples.get(i).copied())
                    .unwrap_or_default()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_buffer_places_by_index() {
        let mut buf = TimedBuffer::<f32>::default();
        buf.write(100, &[1.0, 2.0]);
        // gap filled with silence
        buf.write(104, &[5.0]);
        // overlap keeps the original, the rest goes on the end
        buf.write(104, &[9.0, 6.0]);
        assert_eq!(buf.read(99, 8), [0.0, 1.0, 2.0, 0.0, 0.0, 5.0, 6.0, 0.0]);
        // reading drops what's before
        assert_eq!(buf.read(104, 2), [5.0, 6.0]);
        assert_eq!(buf.read(102, 3), [0.0, 0.0, 5.0]);
    }
}
