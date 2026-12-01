use std::{sync::Arc, time::Duration};

use moq_net::{Timescale, bytes::Bytes, origin::Route, track};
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
    latest, listeners, mix,
    songs::SongProvider,
    stats::{self, StatsTrack, TrackStats},
    taf, timeline,
    writer::FrameWriter,
};

/// How far behind before we stop catching up
const MAX_BEHIND: Duration = Duration::from_millis(500);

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
    /// Whether there's a voice track
    voice: bool,
    /// Whether the voice is on air right now
    live: bool,
}

pub struct Publisher {
    origin: moq_net::origin::Producer,
    songs: Arc<dyn SongProvider>,
    #[cfg_attr(not(feature = "voice"), allow(dead_code))]
    voice: Option<VoiceConfig>,
}

pub struct PublisherConfig {
    pub songs: Arc<dyn SongProvider>,
    /// Publish a voice track from a mic
    pub voice: Option<VoiceConfig>,
}

#[derive(Debug, Clone, Default)]
pub struct VoiceConfig {
    /// Input device name, default device if `None`
    pub device: Option<String>,
}

impl Publisher {
    pub fn new(origin: moq_net::origin::Producer, config: PublisherConfig) -> Self {
        Self {
            origin,
            songs: config.songs,
            voice: config.voice,
        }
    }

    pub async fn run(self) -> eyre::Result<()> {
        tracing::info!("Starting publisher task");
        let broadcast = self.origin.publish(RADIO_BROADCAST, Route::default())?;
        #[cfg(feature = "voice")]
        let voice_latency = self.voice.is_some().then_some(crate::voice::LATENCY);
        #[cfg(not(feature = "voice"))]
        let voice_latency = None;
        let delays = timeline::Delays::new(voice_latency);
        tracing::info!("{delays:?}");
        #[cfg(feature = "voice")]
        let (voice, voice_fut) = match &self.voice {
            Some(config) => {
                let track = broadcast.create_track(
                    crate::voice::TRACK,
                    track::Info::default()
                        .with_timescale(Timescale::MICRO)
                        .with_priority(MUSIC_PRIORITY),
                )?;
                let (voice, fut) = crate::voice::start(
                    config,
                    track,
                    StatsTrack::create(&broadcast, crate::voice::TRACK)?,
                    delays.publish,
                )?;
                (Some(voice), futures_or_pending(Some(fut)))
            }
            None => (None, futures_or_pending(None)),
        };
        #[cfg(not(feature = "voice"))]
        let voice_fut = std::future::pending::<eyre::Result<()>>();
        #[cfg(feature = "voice")]
        let mut live_recv = voice.as_ref().map(|v| v.live.clone());
        #[cfg(feature = "voice")]
        let voice_frames = voice.as_ref().map(|v| v.frames.subscribe());
        #[cfg(not(feature = "voice"))]
        let voice_frames = None;
        #[cfg(not(feature = "voice"))]
        let mut live_recv: Option<watch::Receiver<bool>> = None;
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

        let radio_track = broadcast.create_track(
            mix::TRACK,
            track::Info::default()
                .with_timescale(Timescale::MICRO)
                .with_priority(MUSIC_PRIORITY),
        )?;
        let (radio_send, radio_recv) = mpsc::channel(64);
        let radio_fut = mix::run(
            radio_track,
            StatsTrack::create(&broadcast, mix::TRACK)?,
            radio_recv,
            voice_frames,
            delays,
        );
        let mut music_stats = StatsTrack::create(&broadcast, "music")?;

        let (packet_sender, mut packet_recv) = mpsc::channel(16);
        let (new_song_send, mut new_song_recv) = broadcast::channel(1);
        let mut cover_song_recv = new_song_send.subscribe();
        let mut stats_song_recv = new_song_send.subscribe();
        let (listeners_send, mut listeners_recv) = watch::channel(0);
        let listeners_fut = listeners::count(listeners_track, listeners_send);
        let demux_fut = demux_task(self.songs.clone(), packet_sender);

        let pub_fut = async move {
            let mut writer = FrameWriter::new(music_track, delays.publish);
            // advanced by packet duration so sleep overshoot doesn't add up
            let mut next_due = Instant::now();
            // wall clock version of `next_due`, frames are stamped with it for jitter measuring
            let mut due_micros = timeline::now_micros()?;
            let mut last_metadata = Arc::new(Metadata::default());

            loop {
                let Some(packet) = packet_recv.recv().await else {
                    return Ok::<_, eyre::Report>(());
                };

                if !packet.same_meta(&last_metadata) {
                    // Broadcast out new meta so we can publish meta track
                    new_song_send.send(packet.metadata().clone()).ok();
                    last_metadata = packet.metadata().clone();
                }

                // songs keep playing on schedule while idle, the writer just drops them
                writer.write(&taf::encode(packet.params())?, &packet.data, due_micros)?;
                music_stats.update(|| {
                    let params = packet.params();
                    TrackStats {
                        codec: stats::codec_name(params),
                        container: packet.metadata().container(),
                        sample_rate: params.sample_rate.unwrap_or_default(),
                        channels: params.channels.as_ref().map_or(0, |c| c.count()),
                        bits_per_sample: params.bits_per_sample,
                        bitrate: writer.bitrate(),
                        frame_ms: writer.frame_ms(),
                        group_ms: timeline::GROUP_MICROS / 1000,
                        publish_delay_ms: delays.publish.as_millis() as u64,
                        ..Default::default()
                    }
                })?;
                if radio_send.try_send((packet.clone(), due_micros)).is_err() {
                    tracing::debug!("radio mix behind, dropping a music packet");
                }

                // resync after a stall instead of bursting
                let now = Instant::now();
                if now.saturating_duration_since(next_due) > MAX_BEHIND {
                    next_due = now;
                    due_micros = timeline::now_micros()?;
                }
                next_due += Duration::from_micros(packet.duration_micros());
                due_micros += packet.duration_micros();
                tokio::time::sleep_until(next_due).await;
            }
        };

        let meta_fut = async move {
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
                started_at: timeline::now_micros()? / 1000,
                voice: live_recv.is_some(),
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
                    Some(live) = live_changed(&mut live_recv) => {
                        stats.live = live;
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
            radio_res = radio_fut => {
                tracing::warn!("radio task res: {radio_res:?}");
            }
            voice_res = voice_fut => {
                tracing::warn!("voice task res: {voice_res:?}");
            }
            listeners_res = listeners_fut => {
                tracing::warn!("listeners track res: {listeners_res:?}");
            }
        }

        Ok(())
    }
}

/// Only break ties between subscriber priorities
const MUSIC_PRIORITY: u8 = 192;
const META_PRIORITY: u8 = 96;
const STATS_PRIORITY: u8 = 64;

/// `None` once the sender's gone, pending forever without a voice track
async fn live_changed(live: &mut Option<watch::Receiver<bool>>) -> Option<bool> {
    let Some(recv) = live else {
        return std::future::pending().await;
    };
    recv.changed().await.ok()?;
    Some(*recv.borrow_and_update())
}

/// Runs `fut`, or never finishes without one
#[cfg(feature = "voice")]
async fn futures_or_pending(
    fut: Option<impl Future<Output = eyre::Result<()>>>,
) -> eyre::Result<()> {
    match fut {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

fn json_frames(value: &impl Serialize) -> eyre::Result<latest::Frames> {
    Ok(Arc::from([Bytes::from(serde_json::to_vec(value)?)]))
}

/// Skips lagged metadata, `None` once closed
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
