//! Listener counting. Relays merge subscriptions so we can't count those, instead listeners
//! fetch a group every [`HEARTBEAT`] with their random id in the sequence number.
//!
//! Fetches are always rejected so the relay never caches them.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use moq_net::track;
use tokio::sync::watch;

pub const TRACK: &str = "listeners";

pub const HEARTBEAT: Duration = Duration::from_secs(30);

/// Allows for one missed heartbeat
const FORGET_AFTER: Duration = Duration::from_secs(75);

const PRUNE_INTERVAL: Duration = Duration::from_secs(5);

/// Low bits of the sequence are the beat count, high bits are the id. Fits in a JS number
pub const BEAT_BITS: u32 = 20;

pub fn sequence(id: u32, beat: u64) -> u64 {
    (u64::from(id) << BEAT_BITS) | (beat & ((1 << BEAT_BITS) - 1))
}

/// Counts the listeners heard from recently into `count`
pub async fn count(track: track::Producer, count: watch::Sender<usize>) -> eyre::Result<()> {
    let dynamic = track.dynamic();
    let mut last_seen = HashMap::<u64, Instant>::new();
    let mut prune = tokio::time::interval(PRUNE_INTERVAL);
    loop {
        tokio::select! {
            request = dynamic.requested_group() => {
                let request = request?;
                last_seen.insert(request.sequence() >> BEAT_BITS, Instant::now());
                request.reject(moq_net::Error::NotFound);
            }
            _ = prune.tick() => {
                let now = Instant::now();
                last_seen.retain(|_, seen| now.duration_since(*seen) < FORGET_AFTER);
            }
        }
        count.send_if_modified(|n| std::mem::replace(n, last_seen.len()) != last_seen.len());
    }
}

pub async fn heartbeat(track: track::Consumer) -> eyre::Result<()> {
    let id = getrandom::u32()?;
    for beat in 0.. {
        let _ = track.fetch_group(sequence(id, beat), None).await;
        tokio::time::sleep(HEARTBEAT).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_keeps_id_in_high_bits() {
        let id = u32::MAX;
        assert_eq!(sequence(id, 0) >> BEAT_BITS, u64::from(id));
        assert_eq!(
            sequence(id, 1 << BEAT_BITS) >> BEAT_BITS,
            u64::from(id),
            "beats wrap"
        );
        assert_ne!(sequence(id, 0), sequence(id, 1));
        assert!(sequence(id, (1 << BEAT_BITS) - 1) < 1 << 53);
    }

    #[tokio::test]
    async fn counts_listeners_by_id() {
        let origin = moq_tokio::origin::spawn();
        let broadcast = origin.publish("radio", Default::default()).unwrap();
        let producer = broadcast
            .create_track(TRACK, track::Info::default())
            .unwrap();
        let consumer = broadcast.consume().track(TRACK).unwrap();
        let (send, mut recv) = watch::channel(0);
        tokio::spawn(count(producer, send));
        // let count start answering first
        tokio::task::yield_now().await;

        let timeout = Duration::from_secs(1);
        for seq in [sequence(1, 0), sequence(1, 1), sequence(2, 0)] {
            let res = tokio::time::timeout(timeout, consumer.fetch_group(seq, None))
                .await
                .expect("heartbeat answered");
            assert!(res.is_err(), "heartbeats are rejected");
        }
        let counted = tokio::time::timeout(timeout, recv.wait_for(|n| *n == 2))
            .await
            .is_ok();
        assert!(counted, "expected 2 listeners, have {}", *recv.borrow());
    }
}
