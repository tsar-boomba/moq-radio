use std::{sync::Arc, time::Duration};

use moq_net::{Timescale, Timestamp, bytes::BytesMut, group, origin::Route, track};
use tokio::{
    sync::{broadcast, mpsc},
    time::Instant,
};
use tracing::debug_span;

use crate::{
    RADIO_BROADCAST,
    demuxer::{Demuxer, Metadata, Packet},
    songs::SongProvider,
    taf::{self, EncodedTaf},
};

/// How far behind schedule the publisher may fall before it stops catching up.
const MAX_BEHIND: Duration = Duration::from_millis(500);

/// How long the track may go without subscribers before the publisher stops writing to it.
const IDLE_AFTER: Duration = Duration::from_secs(30);

pub struct Publisher {
    origin: moq_net::origin::Producer,
    songs: Arc<dyn SongProvider>,
}

pub struct PublisherConfig {
    pub songs: Arc<dyn SongProvider>,
}

impl Publisher {
    pub fn new(origin: moq_net::origin::Producer, config: PublisherConfig) -> Self {
        Self {
            origin,
            songs: config.songs,
        }
    }

    pub async fn run(self) -> eyre::Result<()> {
        tracing::info!("Starting publisher task");
        let broadcast = self.origin.publish(RADIO_BROADCAST, Route::default())?;
        let music_track = broadcast.create_track(
            "music",
            track::Info::default().with_timescale(Timescale::MICRO),
        )?;
        let mut meta_track = broadcast.create_track(
            "metadata",
            track::Info::default().with_timescale(Timescale::MICRO),
        )?;

        let (packet_sender, mut packet_recv) = mpsc::channel(16);
        let (new_song_send, mut new_song_recv) = broadcast::channel(1);
        let demux_fut = demux_task(self.songs.clone(), packet_sender);

        let pub_fut = async move {
            let mut writer = PacketWriter::new(&music_track);
            // When the next packet is due. Advanced by each packet's duration rather than
            // sleeping for it, so sleep overshoot doesn't add up and slow the stream down.
            let mut next_due = Instant::now();
            // When the track last had a subscriber.
            let mut last_demand = Instant::now();
            let mut last_metadata = Arc::new(Metadata::default());
            // Not writing packets, since nobody has subscribed for `IDLE_AFTER`. Songs keep
            // playing on schedule either way, like a radio station nobody is tuned in to.
            let mut idle = false;

            loop {
                let Some(packet) = packet_recv.recv().await else {
                    return Ok::<_, eyre::Report>(());
                };

                if !packet.same_meta(&last_metadata) {
                    // Broadcast out new meta so we can publish meta track
                    new_song_send.send(packet.metadata().clone()).ok();
                    last_metadata = packet.metadata().clone();
                }

                let now = Instant::now();
                if music_track.subscription().is_some() {
                    last_demand = now;
                }
                let no_demand = now.duration_since(last_demand) >= IDLE_AFTER;
                if no_demand != idle {
                    idle = no_demand;
                    if idle {
                        tracing::info!("no subscribers for {IDLE_AFTER:?}, pausing writes");
                        // Finish the open group, so writing resumes with a new one (and a TAF).
                        writer.reset()?;
                    } else {
                        tracing::info!("subscriber joined, resuming writes");
                    }
                }
                if !idle {
                    writer.write_packet(&packet).await?;
                }

                // After a stall (a slow song load, say), start the clock again rather than
                // bursting out everything that's overdue.
                let now = Instant::now();
                if now.saturating_duration_since(next_due) > MAX_BEHIND {
                    next_due = now;
                }
                next_due += Duration::from_micros(packet.duration_micros());
                tokio::time::sleep_until(next_due).await;
            }
        };

        let meta_fut = async move {
            // Publish new meta to the track/respond to requests for the track
            let meta_dynamic = meta_track.dynamic();
            let mut latest_meta = Arc::new(Metadata::default());

            loop {
                tokio::select! {
                    new_meta = new_song_recv.recv() => {
                        let new_meta = new_meta?;
                        latest_meta = new_meta;
                        meta_track.write_frame(Timestamp::now(), serde_json::to_vec(&*latest_meta)?)?;
                    }
                    request = meta_dynamic.requested_group() => {
                        let mut group = request?.accept(track::Info::default().with_timescale(Timescale::MICRO))?;
                        group.write_frame(Timestamp::now(), serde_json::to_vec(&*latest_meta)?).ok();
                    }
                }
            }

            #[allow(unreachable_code)]
            Ok::<_, eyre::Report>(())
        };

        tokio::select! {
            demux_res = demux_fut => {
                tracing::warn!("demux task res: {demux_res:?}");
            },
            pub_res = pub_fut => {
                tracing::warn!("pub task res: {pub_res:?}");
            }
            meta_res = meta_fut => {
                tracing::warn!("meta task res: {meta_res:?}");
            }
        }

        Ok(())
    }
}

/// Gets next song from `SongProvider` and just straight demuxes that shi into a channel.
/// Channel provides all backpressure based on its capacity, this task doesn't care, it just
/// keeps demuxin. Will probably add some kinda control later to like skip songs maybe.
async fn demux_task(songs: Arc<dyn SongProvider>, packet_sender: mpsc::Sender<Packet>) {
    'outer: loop {
        let Some(song) = songs.next().await else {
            unimplemented!("next impl returned none");
        };
        let mut song_id = song.id();
        if let Some(filename) = song_id.split("/").last() {
            song_id = filename.to_string();
        }

        tracing::debug!("Publisher will play {song_id}");
        let span = debug_span!("demux", song = song_id);
        let _span = span.enter();

        let media_source = match song.as_media_source().await {
            Ok(media_source) => media_source,
            Err(err) => {
                tracing::warn!("Failed to create media source for song {song_id}: {err:?}");
                continue;
            }
        };

        let mut demuxer = match Demuxer::from_media_source(media_source).await {
            Ok(demuxer) => demuxer,
            Err(err) => {
                tracing::warn!("Failed to demux song {song_id}: {err:?}");
                continue;
            }
        };

        loop {
            let maybe_packet = match demuxer.next_packet().await {
                Ok(packet) => packet,
                Err(err) => {
                    tracing::warn!("demux error: {err:?}");
                    continue 'outer;
                }
            };
            let Some(packet) = maybe_packet else {
                tracing::warn!("finished playing");
                break;
            };

            let Ok(_) = packet_sender.send(packet).await else {
                // Channel is closed, so just return
                return;
            };
        }
    }
}

struct PacketWriter<'a> {
    group_dur_micros: u64,
    track: &'a track::Producer,
    group: Option<group::Producer>,
    last_taf: EncodedTaf,
}

impl<'a> PacketWriter<'a> {
    /// 250 ms
    const TARGET_GROUP_DUR_MICROS: u64 = 250 * 1000;

    fn new(track: &'a track::Producer) -> Self {
        Self {
            track,
            group: None,
            group_dur_micros: 0,
            last_taf: EncodedTaf::default(),
        }
    }

    /// Finishes current group (if any) and resets internal state.
    fn reset(&mut self) -> eyre::Result<()> {
        if let Some(group) = &self.group {
            group.finish()?;
        }

        self.group_dur_micros = 0;
        self.last_taf = EncodedTaf::default();
        self.group = None;

        Ok(())
    }

    async fn write_packet(&mut self, packet: &Packet) -> eyre::Result<()> {
        let packet_taf = taf::encode(packet.params())?;
        if self.last_taf != packet_taf {
            // Need to start new group.
            self.reset()?;
        }

        let mut frame = BytesMut::with_capacity(packet_taf.len() + packet.data.len());
        let group = match &mut self.group {
            Some(group) => group,
            None => {
                // Start new group and write taf
                let group = self.track.append_group()?;
                packet_taf.write_to(&mut frame);
                self.last_taf = packet_taf;
                self.group = Some(group);
                self.group.as_mut().unwrap()
            }
        };

        frame.extend_from_slice(&packet.data);
        match group.write_frame(
            Timestamp::from_micros(packet.timestamp_micros())?,
            frame.freeze(),
        ) {
            Ok(()) => {}
            Err(err) => {
                tracing::warn!("error writing packet to music track: {err:?}");
                // TODO: skip or something, just think harder
                std::process::exit(1);
            }
        };

        // Now check if we should finish the group
        self.group_dur_micros += packet.duration_micros();
        if self.group_dur_micros >= Self::TARGET_GROUP_DUR_MICROS {
            self.reset()?;
        }

        Ok(())
    }
}
