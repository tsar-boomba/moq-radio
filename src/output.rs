use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use cpal::{
    FromSample, SampleFormat, SizedSample, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use eyre::eyre;
use rubato::{
    Fft, FixedSync, Resampler as _, audioadapter_buffers::direct::SequentialSliceOfSlices,
};
use symphonia::core::audio::{Audio, AudioBuffer};
use tokio::sync::Notify;

/// Audio frames per resampled chunk
const CHUNK: usize = 512;

/// Audio queued before playback starts, and again after an underrun.
const PREBUFFER_MS: usize = 400;

/// Most audio queued ahead of the callback.
const QUEUE_MS: usize = 2_000;

/// A stereo frame.
type Frame = [f32; 2];

/// The left and right planes of `audio`. A mono plane is used for both.
fn stereo(audio: &AudioBuffer<f32>) -> eyre::Result<(&[f32], &[f32])> {
    let mut planes = audio.iter_planes();
    match (planes.next(), planes.next()) {
        (Some(left), Some(right)) => Ok((left, right)),
        (Some(mono), None) => Ok((mono, mono)),
        _ => Err(eyre!("audio has no channels")),
    }
}

/// Resamples stereo audio from one rate to another, in chunks.
/// Song frames short of a full chunk are kept for the next call.
pub struct Resampler {
    fft: Fft<f32>,
    input_rate: u32,
    /// Song frames not yet resampled.
    pending: [Vec<f32>; 2],
    /// Room for one chunk of output.
    out: [Vec<f32>; 2],
}

impl Resampler {
    pub fn new(input_rate: u32, output_rate: u32) -> eyre::Result<Self> {
        let fft = Fft::new(
            input_rate as usize,
            output_rate as usize,
            CHUNK,
            2,
            FixedSync::Input,
        )?;
        let max = fft.output_frames_max();
        Ok(Self {
            fft,
            input_rate,
            pending: [Vec::new(), Vec::new()],
            out: [vec![0.0; max], vec![0.0; max]],
        })
    }

    /// Resamples `audio`, appending the result to `output`.
    pub fn process(
        &mut self,
        audio: &AudioBuffer<f32>,
        output: &mut Vec<Frame>,
    ) -> eyre::Result<()> {
        let (left, right) = stereo(audio)?;
        self.pending[0].extend_from_slice(left);
        self.pending[1].extend_from_slice(right);

        let mut used = 0;
        while self.pending[0].len() - used >= self.fft.input_frames_next() {
            let need = self.fft.input_frames_next();
            let in_planes = [
                &self.pending[0][used..used + need],
                &self.pending[1][used..used + need],
            ];
            let in_buf = SequentialSliceOfSlices::new(&in_planes, 2, need)?;

            let [out_left, out_right] = &mut self.out;
            let max = out_left.len();
            let mut out_planes = [out_left.as_mut_slice(), out_right.as_mut_slice()];
            let mut out_buf = SequentialSliceOfSlices::new_mut(&mut out_planes, 2, max)?;

            let (read, written) = self.fft.process_into_buffer(&in_buf, &mut out_buf, None)?;
            used += read;
            output.extend(
                self.out[0][..written]
                    .iter()
                    .zip(&self.out[1][..written])
                    .map(|(&l, &r)| [l, r]),
            );
        }

        for plane in &mut self.pending {
            plane.drain(..used);
        }
        Ok(())
    }
}

struct Queue {
    /// Frames at the device's rate, waiting to be played.
    frames: VecDeque<Frame>,
    /// Playing silence until `frames` holds `Shared::prebuffer` frames.
    buffering: bool,
}

/// What the writer and the audio callback share.
struct Shared {
    queue: Mutex<Queue>,
    /// Frames to queue before playing: at the start, and after running dry.
    prebuffer: usize,
    /// Most frames the queue holds.
    capacity: usize,
    /// Woken when the callback takes frames, so the writer can queue more.
    space: Notify,
    /// Set when the callback ran out of frames while playing.
    underrun: AtomicBool,
}

impl Shared {
    /// Queues as many of `frames` as fit, and says how many.
    fn push(&self, frames: &[Frame]) -> usize {
        let mut queue = self.queue.lock().unwrap();
        let queued = (self.capacity - queue.frames.len()).min(frames.len());
        queue.frames.extend(&frames[..queued]);
        
        if queue.buffering && queue.frames.len() >= self.prebuffer {
            queue.buffering = false;
        }

        queued
    }

    /// Fills `out` (interleaved, `channels` per frame) from the queue, with silence while
    /// buffering. Running dry starts buffering again, so playback resumes in one piece rather
    /// than packet by packet. Mono devices get the average of both channels; extra channels
    /// get silence.
    fn pull<T: SizedSample + FromSample<f32>>(&self, out: &mut [T], device_channels: usize) {
        let mut ran_dry = false;
        {
            let mut queue = self.queue.lock().unwrap();
            for frame in out.chunks_exact_mut(device_channels) {
                let next = (!queue.buffering)
                    .then(|| queue.frames.pop_front())
                    .flatten();

                let [left, right] = next.unwrap_or_else(|| {
                    // Queue empty or currently buffering up
                    if !queue.buffering {
                        queue.buffering = true;
                        ran_dry = true;
                    }

                    [0.0; 2]
                });

                match frame {
                    [mono] => *mono = T::from_sample((left + right) / 2.0),
                    [l, r, rest @ ..] => {
                        *l = T::from_sample(left);
                        *r = T::from_sample(right);
                        rest.fill(T::EQUILIBRIUM);
                    }
                    [] => {}
                }
            }
        }

        if ran_dry {
            self.underrun.store(true, Ordering::Relaxed);
        }

        self.space.notify_one();
    }
}

/// Plays audio on the default output device.
pub struct CpalOut {
    shared: Arc<Shared>,
    _stream: cpal::Stream,
    device_rate: u32,
    /// For songs at a rate other than the device's.
    resampler: Option<Resampler>,
    /// Frames to queue, reused between writes.
    frames: Vec<Frame>,
}

impl CpalOut {
    /// Opens the default output device at its own rate and starts playing: silence, until
    /// enough has been written to buffer against network jitter.
    pub fn new() -> eyre::Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| eyre!("no audio output device"))?;
        let default = device.default_output_config()?;
        let config = StreamConfig {
            channels: default.channels(),
            sample_rate: default.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };
        let frames_per_ms = config.sample_rate as usize / 1000;
        let capacity = QUEUE_MS * frames_per_ms;
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                frames: VecDeque::with_capacity(capacity),
                buffering: true,
            }),
            prebuffer: PREBUFFER_MS * frames_per_ms,
            capacity,
            space: Notify::new(),
            underrun: AtomicBool::new(false),
        });

        let stream = match default.sample_format() {
            SampleFormat::F32 => build_stream::<f32>(&device, config, &shared)?,
            SampleFormat::I16 => build_stream::<i16>(&device, config, &shared)?,
            SampleFormat::I32 => build_stream::<i32>(&device, config, &shared)?,
            SampleFormat::U16 => build_stream::<u16>(&device, config, &shared)?,
            format => return Err(eyre!("unsupported output sample format: {format}")),
        };
        stream.play()?;

        Ok(Self {
            shared,
            _stream: stream,
            device_rate: config.sample_rate,
            resampler: None,
            frames: Vec::new(),
        })
    }

    /// Queues `audio` for playback, resampling it to the device's rate if needed. Waits while
    /// the queue is full.
    pub async fn write(&mut self, audio: &AudioBuffer<f32>) -> eyre::Result<()> {
        let rate = audio.spec().rate();
        self.frames.clear();
        if rate == self.device_rate {
            // No need to resample, just copy samples into self.frames
            let (left, right) = stereo(audio)?;
            self.frames
                .extend(left.iter().zip(right).map(|(&l, &r)| [l, r]));
        } else {
            // Need to resample into self.frames
            let resampler = match &mut self.resampler {
                Some(resampler) if resampler.input_rate == rate => resampler,
                slot => {
                    tracing::debug!(
                        "audio: {rate} Hz resampled to the device's {} Hz",
                        self.device_rate
                    );
                    slot.insert(Resampler::new(rate, self.device_rate)?)
                }
            };
            resampler.process(audio, &mut self.frames)?;
        }

        let mut done = 0;
        loop {
            done += self.shared.push(&self.frames[done..]);
            if done == self.frames.len() {
                return Ok(());
            }

            // Need to wait for queue to be empty enough so we're not
            // just queueing tons of deocded audio
            self.shared.space.notified().await;
        }
    }

    /// Whether the device ran out of audio since the last call.
    pub fn take_underrun(&self) -> bool {
        self.shared.underrun.swap(false, Ordering::Relaxed)
    }
}

fn build_stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: &Arc<Shared>,
) -> eyre::Result<cpal::Stream> {
    let channels = usize::from(config.channels);
    let shared = shared.clone();
    let stream = device.build_output_stream::<T, _, _>(
        config,
        move |out: &mut [T], _| shared.pull(out, channels),
        |err| tracing::error!("output stream error: {err}"),
        None,
    )?;
    Ok(stream)
}
