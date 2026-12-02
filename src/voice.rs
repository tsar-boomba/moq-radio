//! Voice track from a mic. Mic audio is resampled to 48kHz (also correcting the mic's clock
//! drift against the timeline), gated, then opus encoded in 20ms frames.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use cpal::{
    FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use eyre::{ContextCompat, eyre};
use moq_net::bytes::Bytes;
use rubato::{
    Adjustable, Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction, audioadapter_buffers::direct::SequentialSliceOfSlices,
};
use tokio::{
    sync::{broadcast, watch},
    time::Instant,
};

use crate::{
    mix::{VoiceFeed, VoiceFrame},
    publisher::VoiceConfig,
    stats::{StatsTrack, TrackStats},
    timeline, writer,
};

pub const TRACK: &str = "voice";

const RATE: u32 = 48_000;
/// 20ms
pub const FRAME: usize = 960;
const FRAME_MICROS: u64 = 20_000;
const BITRATE: i32 = 32_000;

/// Mic audio kept buffered to absorb callback jitter
const TARGET_BUFFER: Duration = Duration::from_millis(20);
/// Drop mic audio past this
const MAX_BUFFER: Duration = Duration::from_millis(500);
/// 0.5% max speed adjustment for mic drift
const MAX_RATE_ADJUST: f64 = 0.005;
/// 10ms over target plays 0.1% faster
const RATE_GAIN: f64 = 0.1;

const HIGH_PASS_HZ: f32 = 80.0;
const OPEN_DB: f32 = -40.0;
const CLOSE_DB: f32 = -46.0;
/// Keeps the gate open between words
const HOLD: Duration = Duration::from_millis(400);
const ATTACK: Duration = Duration::from_millis(10);
const RELEASE: Duration = Duration::from_millis(100);
/// Frames held back so the gate can open before speech starts, 60ms
const LOOKAHEAD_FRAMES: usize = 3;

/// How long after its timestamps voice comes out
pub const LATENCY: Duration = Duration::from_micros(
    TARGET_BUFFER.as_micros() as u64 + (LOOKAHEAD_FRAMES as u64 + 1) * FRAME_MICROS,
);

/// Speaking level the auto gain aims for
const TARGET_DB: f32 = -18.0;
const MAX_GAIN_DB: f32 = 30.0;
const START_GAIN_DB: f32 = 12.0;
/// How fast the auto gain adjusts
const GAIN_DB_PER_SEC: f32 = 10.0;
/// Peaks above this get limited
const CEILING: f32 = 0.9;

/// Starts capturing, the returned future encodes it for every station
pub fn start(
    config: &VoiceConfig,
) -> eyre::Result<(VoiceFeed, impl Future<Output = eyre::Result<()>> + use<>)> {
    let mic = Mic::open(config.device.as_deref())?;
    let (frames, _) = broadcast::channel(16);
    let (live_send, live) = watch::channel(false);
    let voice = VoiceFeed {
        frames: frames.clone(),
        live,
    };
    Ok((voice, run(mic, frames, live_send)))
}

/// Writes the encoded voice to a station's voice track
pub async fn serve(
    track: moq_net::track::Producer,
    mut stats: StatsTrack,
    mut frames: broadcast::Receiver<VoiceFrame>,
    publish_delay: Duration,
) -> eyre::Result<()> {
    let taf = writer::opus_taf(1)?;
    let mut writer = writer::FrameWriter::new(track, publish_delay);
    loop {
        let frame = match frames.recv().await {
            Ok(frame) => frame,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::debug!("voice track lagged {n} frames");
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        };
        writer.write(&taf, &frame.packet, frame.timestamp_micros)?;
        stats.update(|| TrackStats {
            codec: "opus",
            sample_rate: RATE,
            channels: 1,
            bitrate: writer.bitrate(),
            target_bitrate: Some(BITRATE as u64),
            frame_ms: writer.frame_ms(),
            group_ms: timeline::GROUP_MICROS / 1000,
            publish_delay_ms: publish_delay.as_millis() as u64,
            gain_db: Some((frame.gain_db * 10.0).round() / 10.0),
            ..Default::default()
        })?;
    }
}

async fn run(
    mic: Mic,
    frames: broadcast::Sender<VoiceFrame>,
    live: watch::Sender<bool>,
) -> eyre::Result<()> {
    // not Voip, its speech coder mangles whistles and other tones
    let mut encoder = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Audio)?;
    encoder.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
    let mut packet = vec![0u8; 4000];
    let mut input = MicInput::new(mic)?;
    let mut gate = Gate::default();
    let mut agc = AutoGain::default();

    // frames held back for the gate's lookahead
    let mut held = VecDeque::<(u64, Vec<f32>, bool)>::new();
    // timestamps approximate capture time
    let latency = (TARGET_BUFFER.as_micros() as u64) + FRAME_MICROS;
    let mut next_micros = timeline::now_micros()?.saturating_sub(latency);
    let mut next_tick = Instant::now();

    loop {
        tokio::time::sleep_until(next_tick).await;
        // resync after a stall instead of bursting
        let now = Instant::now();
        if now.saturating_duration_since(next_tick) > Duration::from_millis(200) {
            tracing::warn!("voice fell behind, resyncing");
            next_micros = timeline::now_micros()?.saturating_sub(latency);
            next_tick = now;
            held.clear();
        }
        next_tick += Duration::from_micros(FRAME_MICROS);

        let samples = input.next_frame()?;
        let open = gate.detect(&samples);
        held.push_back((next_micros, samples, open));
        next_micros += FRAME_MICROS;
        if held.len() <= LOOKAHEAD_FRAMES {
            continue;
        }

        let (held_ts, mut held_samples, held_open) = held.pop_front().unwrap();
        // open early so the first syllable isn't cut
        let open = held_open || held.iter().any(|(_, _, open)| *open);
        agc.apply(&mut held_samples, held_open);
        gate.apply(&mut held_samples, open);
        live.send_if_modified(|l| std::mem::replace(l, gate.is_live()) != gate.is_live());

        let len = encoder.encode_float(&held_samples, &mut packet)?;
        frames
            .send(VoiceFrame {
                timestamp_micros: held_ts,
                samples: held_samples.into(),
                open,
                packet: Bytes::copy_from_slice(&packet[..len]),
                gain_db: agc.gain_db,
            })
            .ok();
    }
}

/// Mono mic samples at the device's rate, filled by the cpal callback
type Fifo = Arc<Mutex<VecDeque<f32>>>;

struct Mic {
    _stream: cpal::Stream,
    fifo: Fifo,
    rate: u32,
}

impl Mic {
    fn open(name: Option<&str>) -> eyre::Result<Self> {
        let host = cpal::default_host();
        let device = match name {
            None => host.default_input_device().context("no input device")?,
            Some(name) => host
                .input_devices()?
                .find(|d| d.description().is_ok_and(|desc| desc.name() == name))
                .with_context(|| format!("no input device named {name:?}"))?,
        };
        let default = device.default_input_config()?;
        let config = StreamConfig {
            channels: default.channels(),
            sample_rate: default.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };
        tracing::info!(
            "voice from {:?} at {}Hz",
            device.description().map(|d| d.name().to_owned()),
            config.sample_rate
        );

        let fifo = Fifo::default();
        let stream = match default.sample_format() {
            SampleFormat::F32 => build_stream::<f32>(&device, config, &fifo)?,
            SampleFormat::I16 => build_stream::<i16>(&device, config, &fifo)?,
            SampleFormat::I32 => build_stream::<i32>(&device, config, &fifo)?,
            SampleFormat::U16 => build_stream::<u16>(&device, config, &fifo)?,
            format => return Err(eyre!("unsupported input sample format: {format}")),
        };
        stream.play()?;
        Ok(Self {
            _stream: stream,
            fifo,
            rate: config.sample_rate,
        })
    }
}

fn build_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    fifo: &Fifo,
) -> eyre::Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let fifo = fifo.clone();
    let channels = config.channels as usize;
    let max = MAX_BUFFER.as_secs_f64() * config.sample_rate as f64;
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            let mut fifo = fifo.lock().unwrap();
            // downmix to mono
            fifo.extend(data.chunks(channels).map(|frame| {
                frame.iter().map(|&s| s.to_sample::<f32>()).sum::<f32>() / channels as f32
            }));
            let excess = fifo.len().saturating_sub(max as usize);
            fifo.drain(..excess);
        },
        |err| tracing::warn!("mic error: {err}"),
        None,
    )?)
}

/// Pulls 20ms frames at 48kHz from the mic, speeding up or slowing down a hair to keep the
/// mic's buffer at its target
struct MicInput {
    mic: Mic,
    resampler: Async<f32>,
    input: Vec<f32>,
    out: Vec<f32>,
    /// Smoothed buffer level, seconds
    level: f64,
    started: bool,
}

impl MicInput {
    fn new(mic: Mic) -> eyre::Result<Self> {
        let params = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: None,
            oversampling_factor: 128,
            interpolation: SincInterpolationType::Linear,
            window: WindowFunction::BlackmanHarris2,
        };
        let resampler = Async::new_sinc(
            RATE as f64 / mic.rate as f64,
            1.0 + MAX_RATE_ADJUST * 2.0,
            &params,
            FRAME,
            1,
            FixedAsync::Output,
        )?;
        Ok(Self {
            mic,
            resampler,
            input: Vec::new(),
            out: vec![0.0; FRAME],
            level: TARGET_BUFFER.as_secs_f64(),
            started: false,
        })
    }

    /// Silence while the mic hasn't buffered enough
    fn next_frame(&mut self) -> eyre::Result<Vec<f32>> {
        {
            let mut fifo = self.mic.fifo.lock().unwrap();
            let buffered = fifo.len() as f64 / self.mic.rate as f64;
            if !self.started {
                if buffered < TARGET_BUFFER.as_secs_f64() {
                    return Ok(vec![0.0; FRAME]);
                }
                self.started = true;
            }

            // steer by the smoothed level so jitter doesn't wobble the rate
            self.level += 0.02 * (buffered - self.level);
            let error = self.level - TARGET_BUFFER.as_secs_f64();
            let adjust = (error * RATE_GAIN).clamp(-MAX_RATE_ADJUST, MAX_RATE_ADJUST);
            // a lower ratio consumes more input, draining the buffer
            self.resampler
                .set_resample_ratio_relative(1.0 - adjust, true)?;

            // after setting the ratio, it changes how much input is needed
            let need = self.resampler.input_frames_next();
            if fifo.len() < need {
                tracing::debug!("mic underrun");
                self.started = false;
                return Ok(vec![0.0; FRAME]);
            }

            self.input.clear();
            self.input.extend(fifo.drain(..need));
        }

        let input = [self.input.as_slice()];
        let input = SequentialSliceOfSlices::new(&input, 1, self.input.len())?;
        let mut output = [self.out.as_mut_slice()];
        let mut output = SequentialSliceOfSlices::new_mut(&mut output, 1, FRAME)?;
        let (_, written) = self
            .resampler
            .process_into_buffer(&input, &mut output, None)?;
        let mut frame = self.out[..written].to_vec();
        frame.resize(FRAME, 0.0);
        Ok(frame)
    }
}

/// Evens out the voice level, only adapting while talking
struct AutoGain {
    gain_db: f32,
    /// Linear gain the last frame ended on
    last: f32,
}

impl Default for AutoGain {
    fn default() -> Self {
        Self {
            gain_db: START_GAIN_DB,
            last: db_to_gain(START_GAIN_DB),
        }
    }
}

impl AutoGain {
    fn apply(&mut self, frame: &mut [f32], talking: bool) {
        if talking {
            let rms = (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
            let want = (TARGET_DB - gain_to_db(rms)).clamp(0.0, MAX_GAIN_DB);
            let max_step = GAIN_DB_PER_SEC * FRAME_MICROS as f32 / 1e6;
            self.gain_db += (want - self.gain_db).clamp(-max_step, max_step);
        }

        // limit so peaks don't clip
        let peak = frame.iter().fold(0f32, |m, s| m.max(s.abs()));
        let limit = CEILING / peak.max(1e-9);
        let gain = db_to_gain(self.gain_db).min(limit);

        // ramp across the frame so gain changes don't click
        let step = (gain - self.last) / frame.len() as f32;
        for (i, s) in frame.iter_mut().enumerate() {
            *s *= (self.last + step * (i + 1) as f32).min(limit);
        }
        self.last = gain;
    }
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn gain_to_db(gain: f32) -> f32 {
    20.0 * gain.max(1e-9).log10()
}

/// Noise gate with a high pass in front of the detector
struct Gate {
    /// High pass state
    prev_in: f32,
    prev_out: f32,
    open: bool,
    /// When the level last went above the close threshold, in frames
    quiet_frames: u32,
    gain: f32,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            prev_in: 0.0,
            prev_out: 0.0,
            open: false,
            quiet_frames: 0,
            gain: 0.0,
        }
    }
}

impl Gate {
    /// Whether `frame` has voice
    fn detect(&mut self, frame: &[f32]) -> bool {
        let rc = 1.0 / (2.0 * std::f32::consts::PI * HIGH_PASS_HZ);
        let a = rc / (rc + 1.0 / RATE as f32);
        let mut sum = 0.0;
        for &x in frame {
            let y = a * (self.prev_out + x - self.prev_in);
            self.prev_in = x;
            self.prev_out = y;
            sum += y * y;
        }
        let rms = (sum / frame.len() as f32).sqrt();
        let db = 20.0 * rms.max(1e-9).log10();

        let hold_frames = (HOLD.as_micros() as u64 / FRAME_MICROS) as u32;
        if db > OPEN_DB {
            self.open = true;
            self.quiet_frames = 0;
        } else if db < CLOSE_DB {
            self.quiet_frames += 1;
            if self.quiet_frames > hold_frames {
                self.open = false;
            }
        } else {
            self.quiet_frames = 0;
        }
        self.open
    }

    /// Fades `frame` in or out
    fn apply(&mut self, frame: &mut [f32], open: bool) {
        let (target, ramp) = if open { (1.0, ATTACK) } else { (0.0, RELEASE) };
        let step = 1.0 / (ramp.as_secs_f32() * RATE as f32);
        for s in frame {
            self.gain = if self.gain < target {
                (self.gain + step).min(target)
            } else {
                (self.gain - step).max(target)
            };
            *s *= self.gain;
        }
    }

    fn is_live(&self) -> bool {
        self.gain > 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(amplitude: f32) -> Vec<f32> {
        (0..FRAME)
            .map(|i| {
                amplitude * (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / RATE as f32).sin()
            })
            .collect()
    }

    #[test]
    fn gate_opens_holds_and_closes() {
        let mut gate = Gate::default();
        assert!(!gate.detect(&tone(0.001)), "quiet stays closed");
        assert!(gate.detect(&tone(0.3)), "speech opens");
        let hold = (HOLD.as_micros() as u64 / FRAME_MICROS) as usize;
        let silence = vec![0.0; FRAME];
        for _ in 0..hold {
            assert!(gate.detect(&silence), "held open between words");
        }
        // the high pass rings for a moment after the tone
        let closed = (0..3).any(|_| !gate.detect(&silence));
        assert!(closed, "closes after the hold");
    }

    #[test]
    fn auto_gain_raises_quiet_voice_without_clipping() {
        let mut agc = AutoGain::default();
        let mut frame = tone(0.02);
        for _ in 0..200 {
            frame = tone(0.02);
            agc.apply(&mut frame, true);
        }
        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / FRAME as f32).sqrt();
        assert!(
            (gain_to_db(rms) - TARGET_DB).abs() < 1.0,
            "reaches target, at {}",
            gain_to_db(rms)
        );

        let mut loud = tone(0.5);
        agc.apply(&mut loud, true);
        assert!(loud.iter().all(|s| s.abs() <= CEILING + 1e-3), "limited");
    }

    #[test]
    fn loud_whistle_stays_smooth() {
        // 2kHz whistle wobbling in level, loud enough that the limiter works hard
        let freq = 2_000.0;
        let mut agc = AutoGain::default();
        let mut prev = 0f32;
        let mut worst = 0f32;
        for f in 0..100 {
            let mut frame: Vec<f32> = (0..FRAME)
                .map(|i| {
                    let n = (f * FRAME + i) as f32;
                    let level = 0.3 + 0.25 * (n / RATE as f32 * 3.0).sin();
                    level * (n * 2.0 * std::f32::consts::PI * freq / RATE as f32).sin()
                })
                .collect();
            agc.apply(&mut frame, true);
            for s in frame {
                assert!(s.abs() <= CEILING + 1e-3, "clipped: {s}");
                worst = worst.max((s - prev).abs());
                prev = s;
            }
        }
        // a clean sine at the ceiling never moves more than this between samples
        let max_slope = 2.0 * std::f32::consts::PI * freq / RATE as f32 * CEILING;
        assert!(
            worst <= max_slope * 1.1,
            "jumped {worst}, a sine moves at most {max_slope}"
        );
    }

    #[test]
    fn gate_fades() {
        let mut gate = Gate::default();
        let mut frame = vec![1.0; FRAME];
        gate.apply(&mut frame, true);
        assert!(
            frame[0] < 0.1 && frame[FRAME - 1] == 1.0,
            "fades in within a frame"
        );
        let mut frame = vec![1.0; FRAME];
        gate.apply(&mut frame, false);
        assert!(
            frame[FRAME - 1] > 0.0 && frame[FRAME - 1] < 1.0,
            "fades out over frames"
        );
    }
}
