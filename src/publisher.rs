use std::{
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use moq_net::{
    Timescale, Timestamp,
    bytes::{Bytes, BytesMut},
    group,
    origin::Route,
    track,
};
use serde::Serialize;
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::Instant,
};
use tracing::debug_span;

use crate::{
    RADIO_BROADCAST,
    cover::{COVER_PRIORITY, COVER_SIZES, CoverTracks},
    demuxer::{Demuxer, Metadata, Packet},
    latest, listeners,
    songs::SongProvider,
    taf::{self, EncodedTaf},
};

/// How far behind schedule the publisher may fall before it stops catching up.
const MAX_BEHIND: Duration = Duration::from_millis(500);

/// How long the track may go without subscribers before the publisher stops writing to it.
const IDLE_AFTER: Duration = Duration::from_secs(30);

/// Min time between stats updates
const STATS_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Sent on the "stats" track
#[derive(Debug, Clone, Default, Serialize)]
struct StationStats {
    listeners: usize,
    peak_listeners: usize,
    songs_played: u64,
    /// Unix ms
    started_at: u64,
}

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
            track::Info::default()
                .with_timescale(Timescale::MICRO)
                .with_priority(MUSIC_PRIORITY),
        )?;
        let (meta_sender, meta_serve) = latest::create(
            &broadcast,
            "metadata",
            track::Info::default()
                .with_timescale(Timescale::MICRO)
                .with_priority(META_PRIORITY),
        )?;
        let (stats_sender, stats_serve) = latest::create(
            &broadcast,
            "stats",
            track::Info::default()
                .with_timescale(Timescale::MICRO)
                .with_priority(STATS_PRIORITY),
        )?;
        let listeners_track = broadcast.create_track(listeners::TRACK, track::Info::default())?;
        let (mut covers, covers_serve) = CoverTracks::create(
            &broadcast,
            COVER_SIZES,
            track::Info::default()
                .with_timescale(Timescale::MICRO)
                .with_priority(COVER_PRIORITY),
        )?;

        let (packet_sender, mut packet_recv) = mpsc::channel(16);
        let (new_song_send, mut new_song_recv) = broadcast::channel(1);
        let mut cover_song_recv = new_song_send.subscribe();
        let mut stats_song_recv = new_song_send.subscribe();
        let (listeners_send, mut listeners_recv) = watch::channel(0);
        let listeners_fut = listeners::count(listeners_track, listeners_send);
        let demux_fut = demux_task(self.songs.clone(), packet_sender);

        let pub_fut = async move {
            let mut writer = PacketWriter::new(&music_track);
            // When the next packet is due. Advanced by each packet's duration rather than
            // sleeping for it, so sleep overshoot doesn't add up and slow the stream down.
            let mut next_due = Instant::now();
            // `next_due` as wall-clock microseconds, which frames are stamped with: when each
            // packet goes out. Runs straight through song changes and only jumps when the pacing
            // resyncs, so subscribers can measure delay and jitter as arrival minus timestamp.
            let mut due_micros = wall_micros()?;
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
                    writer.write_packet(&packet, due_micros).await?;
                }

                // After a stall (a slow song load, say), start the clock again rather than
                // bursting out everything that's overdue.
                let now = Instant::now();
                if now.saturating_duration_since(next_due) > MAX_BEHIND {
                    next_due = now;
                    due_micros = wall_micros()?;
                }
                next_due += Duration::from_micros(packet.duration_micros());
                due_micros += packet.duration_micros();
                tokio::time::sleep_until(next_due).await;
            }
        };

        let meta_fut = async move {
            // Until the first song starts, joiners get empty metadata.
            meta_sender.send_replace(Some(json_frames(&Metadata::default())?));
            loop {
                let Some(meta) = recv_latest(&mut new_song_recv).await else {
                    return Ok::<_, eyre::Report>(());
                };
                meta_sender.send_replace(Some(json_frames(&*meta)?));
            }
        };

        let cover_fut = async move {
            loop {
                let Some(meta) = recv_latest(&mut cover_song_recv).await else {
                    return Ok::<_, eyre::Report>(());
                };
                covers.update(meta.cover().cloned()).await?;
            }
        };

        let stats_fut = async move {
            let mut stats = StationStats {
                started_at: wall_micros()? / 1000,
                ..Default::default()
            };
            loop {
                stats_sender.send_replace(Some(json_frames(&stats)?));
                tokio::time::sleep(STATS_MIN_INTERVAL).await;
                tokio::select! {
                    changed = listeners_recv.changed() => {
                        if changed.is_err() {
                            return Ok::<_, eyre::Report>(());
                        }
                    }
                    meta = recv_latest(&mut stats_song_recv) => {
                        if meta.is_none() {
                            return Ok(());
                        }
                        stats.songs_played += 1;
                    }
                }
                stats.listeners = *listeners_recv.borrow_and_update();
                stats.peak_listeners = stats.peak_listeners.max(stats.listeners);
            }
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
            cover_res = cover_fut => {
                tracing::warn!("cover task res: {cover_res:?}");
            }
            serve_res = meta_serve => {
                tracing::warn!("meta track res: {serve_res:?}");
            }
            serve_res = covers_serve => {
                tracing::warn!("cover tracks res: {serve_res:?}");
            }
            stats_res = stats_fut => {
                tracing::warn!("stats task res: {stats_res:?}");
            }
            serve_res = stats_serve => {
                tracing::warn!("stats track res: {serve_res:?}");
            }
            listeners_res = listeners_fut => {
                tracing::warn!("listeners track res: {listeners_res:?}");
            }
        }

        Ok(())
    }
}

/// Publisher priorities, only used to break ties between equally prioritized subscriptions:
/// music first, so song info and especially cover art never hold up audio.
const MUSIC_PRIORITY: u8 = 192;
const META_PRIORITY: u8 = 96;
const STATS_PRIORITY: u8 = 64;

/// Now, in microseconds since the Unix epoch.
///
/// Not `Timestamp::now()`: moq-net deliberately anchors that at 2020 minus a random offset of up
/// to ~69 s, so it can't be compared with a subscriber's clock. Derived from a monotonic clock
/// after the first call, so a wall-clock adjustment can't make it jump.
fn wall_micros() -> eyre::Result<u64> {
    static ANCHOR: LazyLock<(std::time::Instant, SystemTime)> =
        LazyLock::new(|| (std::time::Instant::now(), SystemTime::now()));
    let (instant, system) = *ANCHOR;
    Ok((system + instant.elapsed())
        .duration_since(UNIX_EPOCH)?
        .as_micros()
        .try_into()?)
}

fn json_frames(value: &impl Serialize) -> eyre::Result<latest::Frames> {
    Ok(Arc::from([Bytes::from(serde_json::to_vec(value)?)]))
}

/// The next song's metadata, skipping any that were superseded before we got to them. `None`
/// once the sender is gone.
async fn recv_latest(recv: &mut broadcast::Receiver<Arc<Metadata>>) -> Option<Arc<Metadata>> {
    loop {
        match recv.recv().await {
            Ok(meta) => return Some(meta),
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => return None,
        }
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

    /// Writes `packet` as a frame stamped `timestamp_micros` (wall clock).
    async fn write_packet(&mut self, packet: &Packet, timestamp_micros: u64) -> eyre::Result<()> {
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
        match group.write_frame(Timestamp::from_micros(timestamp_micros)?, frame.freeze()) {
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
