use std::time::Duration;

use eyre::eyre;
use moq_net::track::Subscription;
use symphonia::core::packet::PacketRef;

use crate::{RADIO_BROADCAST, decoder::Decoder, output::CpalOut, taf};

pub struct Subscriber {
    origin: moq_net::origin::Consumer,
}

pub struct SubscriberConfig {}

impl Subscriber {
    pub fn new(origin: moq_net::origin::Consumer, _config: SubscriberConfig) -> Self {
        Self { origin }
    }

    pub async fn run(self) -> eyre::Result<()> {
        let mut music_sub = subscribe_music(&self.origin).await?;
        let mut decoder = None::<Decoder>;
        let mut decoder_taf = Vec::<u8>::new();
        let mut output = CpalOut::new()?;

        tracing::debug!("subscriber subscribed");

        loop {
            while let Some(mut group) = music_sub.recv_group().await? {
                tracing::trace!("sub recv new group");
                let mut first_frame = true;

                loop {
                    // Need to check for Old error
                    let mut frame = match group.next_frame().await {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break,
                        Err(err) if group_dropped(&err) => {
                            tracing::debug!("skipping dropped group: {err}");
                            break;
                        }
                        Err(err) => return Err(err.into()),
                    };

                    tracing::trace!("sub recv frame for ts: {:?}", frame.timestamp);
                    let data = match frame.read_all().await {
                        Ok(data) => data,
                        Err(err) if group_dropped(&err) => {
                            tracing::debug!("skipping dropped group: {err}");
                            break;
                        }
                        Err(err) => return Err(err.into()),
                    };
                    let mut consumed = 0usize;

                    if first_frame {
                        // decode taf
                        let (taf, consumd) = taf::decode(&data)?;
                        consumed = consumd;
                        let taf_bytes = &data[..consumed];
                        if decoder.is_none() || decoder_taf != taf_bytes {
                            decoder = Some(Decoder::from_audio_codec_params(&taf.as_params())?);
                            decoder_taf = taf_bytes.to_vec();
                            tracing::debug!("new decoder for TAF: {taf:#?}");
                        }
                        first_frame = false;
                    }

                    let Some(decoder) = &mut decoder else {
                        return Err(eyre!("decoder not created!"));
                    };
                    let codec_data = &data[consumed..];
                    let audio = match decoder.decode_ref(PacketRef::new(
                        0,
                        symphonia::core::units::Timestamp::ZERO,
                        symphonia::core::units::Duration::ZERO,
                        codec_data,
                    )) {
                        Ok(audio) => audio,
                        Err(err) => {
                            // One bad packet (a truncated last frame, say) shouldn't stop
                            // playback: skip it, like Symphonia's own player does.
                            tracing::warn!(
                                "skipping packet that failed to decode ({} bytes, ts {:?}): {err}",
                                codec_data.len(),
                                frame.timestamp,
                            );
                            continue;
                        }
                    };

                    output.write(&audio).await?;
                    if output.take_underrun() {
                        tracing::warn!("audio output underrun");
                    }
                }
            }
        }
    }
}

/// First wait between attempts to subscribe; doubles after each failure.
const RETRY_START: Duration = Duration::from_millis(250);
/// Longest wait between attempts to subscribe.
const RETRY_MAX: Duration = Duration::from_secs(5);

/// Subscribes to the music track, retrying while the broadcast or track isn't there yet:
/// before the session connects or the publisher announces, and between publisher restarts.
async fn subscribe_music(
    origin: &moq_net::origin::Consumer,
) -> eyre::Result<moq_net::track::Subscriber> {
    let mut wait = RETRY_START;
    loop {
        let attempt = async {
            let broadcast = origin.request_broadcast(RADIO_BROADCAST).await?;
            let music_track = broadcast.track("music")?;
            music_track
                .subscribe(Subscription::default().with_max_age(Duration::from_secs(1)))
                .await
        };
        match attempt.await {
            Ok(music_sub) => return Ok(music_sub),
            Err(err) if not_there_yet(&err) => {
                tracing::info!("music track not available ({err}), retrying in {wait:?}");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(RETRY_MAX);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Whether `err` means the broadcast or track isn't published (yet), so trying again later
/// may work.
fn not_there_yet(err: &moq_net::Error) -> bool {
    use moq_net::{Error, StreamError};
    matches!(
        err,
        Error::Unroutable
            | Error::NotFound
            | Error::Stream(StreamError::Unroutable | StreamError::NotFound)
    )
}

/// Whether `err` means only this group was dropped, so the next one can be read. A group
/// dropped locally gives `Old` or `Evicted`; one the relay dropped arrives as the same
/// codes on the group's stream.
fn group_dropped(err: &moq_net::Error) -> bool {
    use moq_net::{Error, StreamError};
    matches!(
        err,
        Error::Old | Error::Evicted | Error::Stream(StreamError::Old | StreamError::Evicted)
    )
}
