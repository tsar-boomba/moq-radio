//! # Tiny Audio Format
//!
//! Literally the bare minimum information to decode some audio
//!
//! - Sample rate
//! - Channels
//! - Codec
//!
//! The main "innovation" here is that common configurations can be encoded with the minimal amount of data
//!
//! ## TOC Byte
//!
//! The first byte: xFFFCCSS
//!
//! F are the format (codec) bits:
//! - 000: Opus
//! - 001: FLAC (has extradata, described below)
//! - 010: LE-AAC (has extradata; only LE is supported)
//! - 011: MP3
//! - rest: reserved
//!
//! C is the 1 bit for channel config:
//! - 00: stereo
//! - 01: mono
//! - rest: reserved
//!
//! SS is the 2 bits for sample rate:
//! - 00: 48kHz
//! - 01: 44.1kHz
//! - rest: reserved
//!
//! ## Extra data
//!
//! Some codecs need extra data to be decoded (FLAC and AAC for now). To handle this, those codecs will
//! encode their extra data as a byte specifying the length, then the actual extra data.
//!
//! Example for FLAC: <toc byte><length byte><extra data>
//! Example for OPUS: <toc byte>

use eyre::{Context, ContextCompat, eyre};
use moq_net::bytes::BytesMut;
use symphonia::core::{
    audio::Channels,
    codecs::audio::{
        AudioCodecId, AudioCodecParameters,
        well_known::{CODEC_ID_AAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS},
    },
};

const FORMAT_SHIFT: u8 = 4;
const FORMAT_MASK: u8 = 0b111 << FORMAT_SHIFT;

const CHANNEL_SHIFT: u8 = 2;
const CHANNEL_MASK: u8 = 1 << CHANNEL_SHIFT;

const SAMPLE_RATE_MASK: u8 = 0b11;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EncodedTaf {
    toc: u8,
    extra_data: Option<Box<[u8]>>,
}

impl EncodedTaf {
    pub fn len(&self) -> usize {
        1 + self.extra_data.as_deref().map(|s| s.len()).unwrap_or(0)
    }

    pub fn write_to(&self, buf: &mut BytesMut) {
        buf.extend_from_slice(&[self.toc]);
        if let Some(extra_data) = self.extra_data.as_deref() {
            buf.extend_from_slice(extra_data);
        }
    }
}

/// params must have `channels`
pub fn encode(params: &AudioCodecParameters) -> eyre::Result<EncodedTaf> {
    let sample_rate = params.sample_rate.context("sample rate missing")?;
    let channel_count = params
        .channels
        .as_ref()
        .context("channels missing")?
        .count();
    let codec_id = params.codec;

    let (format_bits, has_extra_data) = match codec_id {
        CODEC_ID_OPUS => (0b00_u8, false),
        CODEC_ID_FLAC => (0b01, true),
        CODEC_ID_AAC => (0b10, true),
        CODEC_ID_MP3 => (0b11, false),
        codec_id => return Err(eyre!("unsupported TAF codec id: {codec_id}")),
    };

    let channel_bit = match channel_count {
        2 => 0b00_u8,
        1 => 0b01,
        channel_count => return Err(eyre!("unsupported channel count: {channel_count}")),
    };

    let sample_rate_bits = match sample_rate {
        48_000 => 0b00_u8,
        44_100 => 0b01,
        sample_rate => return Err(eyre!("unsupported sample rate: {sample_rate}")),
    };

    let toc_byte = format_bits << FORMAT_SHIFT | channel_bit << CHANNEL_SHIFT | sample_rate_bits;

    if !has_extra_data {
        return Ok(EncodedTaf {
            toc: toc_byte,
            extra_data: None,
        });
    }

    let extra_data = params.extra_data.as_deref().context("extra data missing")?;
    let mut encoded_extra_data = Vec::with_capacity(extra_data.len() + 1);
    encoded_extra_data.push(
        extra_data
            .len()
            .try_into()
            .context("extra data too long (>255)")?,
    );
    encoded_extra_data.extend_from_slice(extra_data);

    Ok(EncodedTaf {
        toc: toc_byte,
        extra_data: Some(encoded_extra_data.into_boxed_slice()),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedTaf<'a> {
    sample_rate: u16,
    channels: u8,
    codec_id: AudioCodecId,
    extra_data: Option<&'a [u8]>,
}

impl<'a> DecodedTaf<'a> {
    pub fn as_params(&self) -> AudioCodecParameters {
        let mut params = AudioCodecParameters::new();
        params
            .with_sample_rate(self.sample_rate.into())
            .with_channels(Channels::Discrete(self.channels.into()))
            .for_codec(self.codec_id);

        if let Some(extra_data) = self.extra_data {
            params.with_extra_data(Box::from(extra_data));
        }

        params
    }
}

/// Returns info and consumed bytes
pub fn decode<'a>(data: &'a [u8]) -> eyre::Result<(DecodedTaf<'a>, usize)> {
    let toc_byte = *data.get(0).context("data empty")?;

    let sample_rate_bits = toc_byte & SAMPLE_RATE_MASK;
    let channels_bits = (toc_byte & CHANNEL_MASK) >> CHANNEL_SHIFT;
    let codec_bits = (toc_byte & FORMAT_MASK) >> FORMAT_SHIFT;

    let sample_rate = match sample_rate_bits {
        0b00 => 48_000_u16,
        0b01 => 44_100,
        _ => return Err(eyre!("invalid sample rate bits")),
    };

    let channels = match channels_bits {
        0b00 => 2_u8,
        0b01 => 1,
        _ => return Err(eyre!("invalid channels bits")),
    };

    let codec_id = match codec_bits {
        0b00 => CODEC_ID_OPUS,
        0b01 => CODEC_ID_FLAC,
        0b10 => CODEC_ID_AAC,
        0b11 => CODEC_ID_MP3,
        _ => return Err(eyre!("invalid codec bits")),
    };

    let mut decoded_taf = DecodedTaf {
        channels,
        sample_rate,
        codec_id,
        extra_data: None,
    };
    let mut consumed = 1_usize;

    if matches!(codec_id, CODEC_ID_AAC | CODEC_ID_FLAC) {
        // read extra data
        let extra_data_len = *data.get(1).context("data too short")? as usize;
        let extra_data = data
            .get(2..(2 + extra_data_len))
            .context("data too short for parse extra data length")?;

        consumed += 1 + extra_data_len;
        decoded_taf.extra_data = Some(extra_data);
    }

    Ok((decoded_taf, consumed))
}

#[cfg(test)]
mod tests {
    use symphonia::core::{
        audio::Channels,
        codecs::audio::{
            AudioCodecParameters,
            well_known::{CODEC_ID_AAC, CODEC_ID_OPUS},
        },
    };

    use crate::taf::{EncodedTaf, encode};

    #[test]
    fn test_encode() {
        let mut params = AudioCodecParameters::new();
        params
            .with_sample_rate(48_000)
            .with_channels(Channels::Discrete(2))
            .for_codec(CODEC_ID_OPUS);

        assert_eq!(
            encode(&params).unwrap(),
            EncodedTaf {
                toc: 0,
                extra_data: None,
            }
        );

        params
            .with_sample_rate(44_100)
            .with_channels(Channels::Discrete(1))
            .for_codec(CODEC_ID_AAC)
            .with_extra_data(Box::from([0xde, 0xad, 0xbe, 0xef]));

        assert_eq!(
            encode(&params).unwrap(),
            EncodedTaf {
                toc: 0b00100101,
                extra_data: Some(Box::from([4, 0xde, 0xad, 0xbe, 0xef]))
            }
        );
    }
}
