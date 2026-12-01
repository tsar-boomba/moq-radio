//! Resampling decoded audio to another rate, as stereo frames

use eyre::eyre;
use rubato::{
    Fft, FixedSync, Resampler as _, audioadapter_buffers::direct::SequentialSliceOfSlices,
};
use symphonia::core::audio::{Audio, AudioBuffer};

/// Audio frames per resampled chunk
const CHUNK: usize = 512;

/// A stereo frame.
pub type Frame = [f32; 2];

/// The left and right planes of `audio`. A mono plane is used for both.
pub fn stereo(audio: &AudioBuffer<f32>) -> eyre::Result<(&[f32], &[f32])> {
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
    pub input_rate: u32,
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
