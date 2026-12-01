//! Tracks that carry one current value, like the song's metadata or cover art, rather than a
//! stream.
//!
//! Groups are only written while someone wants them: a new value is written as a group if the
//! track has subscribers, and the current value is written when the first one arrives. With
//! nobody subscribed, values are just held. A fetch (how a subscriber joining mid-song gets the
//! current value) is answered on demand either way.

use std::sync::Arc;

use moq_net::{Timestamp, bytes::Bytes, track};
use tokio::sync::watch;

/// A value as the frames of one group.
pub type Frames = Arc<[Bytes]>;

/// The write side of a latest-value track: send new values here, and [`serve`] publishes them.
pub type Sender = watch::Sender<Option<Frames>>;

/// Creates a latest-value track named `name` on `broadcast`. Returns the [`Sender`] that sets its
/// value and the future that serves it, which must be polled for the track to work.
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
    Ok((sender, serve(track, info, receiver)))
}

/// Writes a group for each new value in `latest` while the track has subscribers, and the current
/// value when they first arrive. Answers each group request with the current value (an empty group
/// if there is none yet). Returns once `latest`'s sender is gone.
pub async fn serve(
    mut track: track::Producer,
    info: track::Info,
    mut latest: watch::Receiver<Option<Frames>>,
) -> eyre::Result<()> {
    let dynamic = track.dynamic();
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
                // The first subscriber gets the current value without waiting for the next one.
                if subscribed && !was_subscribed && let Some(frames) = latest.borrow().clone() {
                    write_group(&mut track.append_group()?, &frames)?;
                }
            }
            request = dynamic.requested_group() => {
                let frames = latest.borrow().clone();
                match request?.accept(info.clone()) {
                    Ok(mut group) => write_group(&mut group, frames.as_deref().unwrap_or_default())?,
                    // Someone else already answered it, say: not this track's problem.
                    Err(err) => tracing::debug!("could not answer group request on {}: {err}", track.name()),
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
