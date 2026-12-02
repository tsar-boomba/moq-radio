use std::time::Duration;

use eyre::{eyre};
use moq_net::track::{Position, Subscription};
use symphonia::core::packet::PacketRef;

use crate::{decoder::Decoder, demuxer::Metadata, listeners, output::CpalOut, taf};

pub struct Subscriber {
    origin: moq_net::origin::Consumer,
    station: String,
    track: String,
}

pub struct SubscriberConfig {
    /// Broadcast path
    pub station: String,
    /// Audio track to play: music, radio or voice
    pub track: String,
}

impl Subscriber {
    pub fn new(origin: moq_net::origin::Consumer, config: SubscriberConfig) -> Self {
        Self {
            origin,
            station: config.station,
            track: config.track,
        }
    }

    pub async fn run(self) -> eyre::Result<()> {
        let Subscriptions {
            mut music_sub,
            mut meta_sub,
            listeners_track,
        } = subscribe_music(&self.origin, &self.station, &self.track).await?;
        let mut decoder = None::<Decoder>;
        let mut decoder_taf = Vec::<u8>::new();
        let mut output = CpalOut::new()?;

        tracing::debug!("subscriber subscribed");

        let meta_fut = async move {
            loop {
                while let Some(mut group) = meta_sub.recv_group().await? {
                    tracing::debug!("recv meta group");
                    // Need to check for Old error
                    let mut frame = match group.next_frame().await {
                        Ok(Some(frame)) => frame,
                        Ok(None) => {
                            tracing::warn!("malformed meta group");
                            continue;
                        }
                        Err(err) if group_dropped(&err) => {
                            tracing::debug!("skipping dropped group: {err}");
                            continue;
                        }
                        Err(err) => return Err::<(), eyre::Report>(err.into()),
                    };

                    let data: Metadata = serde_json::from_slice(&frame.read_all().await?)?;

                    tracing::info!("{data:#?}");
                }
            }

            #[allow(unreachable_code)]
            Ok::<_, eyre::Report>(())
        };

        let music_fut = async move {
            let mut joined = false;
            loop {
                while let Some(mut group) = music_sub.recv_group().await? {
                    tracing::trace!("sub recv new group");
                    if !joined {
                        // joined, so tolerate late groups but not ones from before we joined
                        music_sub.update(
                            Subscription::default()
                                .with_max_age(MUSIC_MAX_AGE)
                                .with_start(Position::group(group.sequence)),
                        )?;
                        joined = true;
                    }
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
                            Err(err) => return Err::<(), eyre::Report>(err.into()),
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
                                // skip bad packets like symphonia's player does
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
        };

        tokio::select! {
            music_res = music_fut => {
                tracing::error!("music task ended: {music_res:?}");
                music_res
            },
            meta_res = meta_fut => {
                tracing::error!("meta task ended: {meta_res:?}");
                meta_res
            }
            heartbeat_res = listeners::heartbeat(listeners_track) => {
                tracing::error!("listener heartbeat ended: {heartbeat_res:?}");
                heartbeat_res
            }
        }
    }
}

/// How late a group can be before it's skipped
const MUSIC_MAX_AGE: Duration = Duration::from_secs(1);

/// Doubles after each failure
const RETRY_START: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);

struct Subscriptions {
    music_sub: moq_net::track::Subscriber,
    meta_sub: moq_net::track::Subscriber,
    listeners_track: moq_net::track::Consumer,
}

/// Retries until the broadcast is there
async fn subscribe_music(
    origin: &moq_net::origin::Consumer,
    station: &str,
    track: &str,
) -> eyre::Result<Subscriptions> {
    let mut wait = RETRY_START;
    loop {
        let attempt = async {
            let broadcast = origin.request_broadcast(station).await?;
            let music_track = broadcast.track(track)?;
            let meta_track = broadcast.track("metadata")?;

            // max age 0 so we join at the live edge, raised after the first group
            let music_sub = music_track
                .subscribe(Subscription::default().with_max_age(Duration::ZERO))
                .await?;

            // don't fetch, relay could give us a stale cached group
            let meta_sub = meta_track
                .subscribe(Subscription::default().with_max_age(Duration::from_secs(5)))
                .await?;

            Ok::<_, moq_net::Error>(Subscriptions {
                music_sub,
                meta_sub,
                listeners_track: broadcast.track(listeners::TRACK)?,
            })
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

/// Broadcast or track not published (yet)
fn not_there_yet(err: &moq_net::Error) -> bool {
    use moq_net::{Error, StreamError};
    matches!(
        err,
        Error::Unroutable
            | Error::NotFound
            | Error::Stream(StreamError::Unroutable | StreamError::NotFound)
    )
}

/// Only this group was dropped, locally or by the relay
fn group_dropped(err: &moq_net::Error) -> bool {
    use moq_net::{Error, StreamError};
    matches!(
        err,
        Error::Old | Error::Evicted | Error::Stream(StreamError::Old | StreamError::Evicted)
    )
}
