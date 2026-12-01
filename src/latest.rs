//! Tracks with one current value (metadata, covers). Only written while subscribed.
//!
//! Readers should just subscribe, not fetch: relays cache fetched groups so they'd go stale.

use std::sync::Arc;

use moq_net::{Timestamp, bytes::Bytes, track};
use tokio::sync::watch;

pub type Frames = Arc<[Bytes]>;

pub type Sender = watch::Sender<Option<Frames>>;

/// The returned future must be polled
pub fn create(
    broadcast: &moq_net::broadcast::Producer,
    name: &str,
    info: track::Info,
) -> eyre::Result<(
    Sender,
    impl Future<Output = eyre::Result<()>> + Send + 'static,
)> {
    let track = broadcast.create_track(name, info.clone())?;
    let (sender, receiver) = watch::channel(None);
    Ok((sender, serve(track, receiver)))
}

pub async fn serve(
    mut track: track::Producer,
    mut latest: watch::Receiver<Option<Frames>>,
) -> eyre::Result<()> {
    let mut subscribed = track.subscription().is_some();
    loop {
        tokio::select! {
            changed = latest.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let frames = latest.borrow_and_update().clone();
                if subscribed && let Some(frames) = frames {
                    write_group(&mut track.append_group()?, &frames)?;
                }
            }
            subscription = track.subscription_changed() => {
                let was_subscribed = subscribed;
                subscribed = subscription?.is_some();
                // first subscriber gets the current value right away
                if subscribed && !was_subscribed && let Some(frames) = latest.borrow().clone() {
                    write_group(&mut track.append_group()?, &frames)?;
                }
            }
        }
    }
}

fn write_group(group: &mut moq_net::group::Producer, frames: &[Bytes]) -> eyre::Result<()> {
    for frame in frames {
        group.write_frame(Timestamp::now(), frame.clone())?;
    }
    group.finish()?;
    Ok(())
}
