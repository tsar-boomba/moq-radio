use eyre::eyre;
use symphonia::{
    core::{
        audio::{AudioBuffer, AudioMut, AudioSpec, Channels},
        codecs::audio::{
            AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
            well_known::{CODEC_ID_AAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS},
        },
        packet::PacketRef,
    },
    default::codecs::{AacDecoder, FlacDecoder, MpaDecoder},
};

pub struct Decoder {
    inner: DecoderInner,
    params: AudioCodecParameters,
    channels: usize,
}

pub enum DecoderInner {
    Symphonia(Box<dyn AudioDecoder + Sync + 'static>),
    Opus(opus::Decoder),
}

impl Decoder {
    pub fn from_audio_codec_params(
        audio_codec_params: &AudioCodecParameters,
    ) -> eyre::Result<Self> {
        if audio_codec_params.channels.is_none()
            || audio_codec_params
                .channels
                .as_ref()
                .is_some_and(|c| c.count() > 2)
        {
            // no channels/too many
            return Err(eyre!("invalid channel count (none or >2)"));
        };

        let inner = match audio_codec_params.codec {
            CODEC_ID_AAC => DecoderInner::Symphonia(Box::new(AacDecoder::try_new(
                audio_codec_params,
                &AudioDecoderOptions::default(),
            )?)),
            CODEC_ID_FLAC => DecoderInner::Symphonia(Box::new(FlacDecoder::try_new(
                audio_codec_params,
                &AudioDecoderOptions::default(),
            )?)),
            CODEC_ID_MP3 => DecoderInner::Symphonia(Box::new(MpaDecoder::try_new(
                audio_codec_params,
                &AudioDecoderOptions::default(),
            )?)),
            CODEC_ID_OPUS
                if let Some(sample_rate) = audio_codec_params.sample_rate
                    && let Some(channels) = &audio_codec_params.channels
                    && sample_rate == 48_000
                    && channels.count() <= 2 =>
            {
                let decoder = opus::Decoder::new(
                    sample_rate,
                    if channels.count() == 1 {
                        opus::Channels::Mono
                    } else {
                        opus::Channels::Stereo
                    },
                )?;

                // TODO: settings?

                DecoderInner::Opus(decoder)
            }
            unsupported_codec_id => {
                return Err(eyre!("unsupported audio codec id: {unsupported_codec_id}"));
            }
        };

        Ok(Self {
            inner,
            channels: audio_codec_params.channels.as_ref().unwrap().count(),
            params: audio_codec_params.clone(),
        })
    }

    /// Forgets decoder state, e.g. after a seek
    pub fn reset(&mut self) -> eyre::Result<()> {
        match &mut self.inner {
            DecoderInner::Symphonia(audio_decoder) => audio_decoder.reset(),
            DecoderInner::Opus(opus_decoder) => opus_decoder.reset_state()?,
        }
        Ok(())
    }

    /// Outputs f32 planar audio
    pub fn decode_ref<'a>(&mut self, packet: PacketRef<'a>) -> eyre::Result<AudioBuffer<f32>> {
        match &mut self.inner {
            DecoderInner::Symphonia(audio_decoder) => {
                let decoded = audio_decoder.decode_ref(&packet)?;
                // TODO: share instead of allocating for every packet?
                let mut owned = AudioBuffer::<f32>::new(decoded.spec().clone(), decoded.frames());
                owned.render_silence(None);
                decoded.copy_to(&mut owned);
                Ok(owned)
            }
            DecoderInner::Opus(opus_decoder) => {
                let total_samples = opus_decoder.get_nb_samples(packet.data)? * self.channels;
                // TODO: share instead of allocating for every packet?
                let mut interleaved_output = vec![0.0f32; total_samples];

                opus_decoder.decode_float(packet.data, &mut interleaved_output, false)?;

                let mut output = AudioBuffer::<f32>::new(
                    AudioSpec::new(48_000, Channels::Discrete(self.channels.try_into()?)),
                    total_samples / self.channels,
                );
                output.render_uninit(None);
                output.copy_from_slice_interleaved(&interleaved_output);

                Ok(output)
            }
        }
    }
}
