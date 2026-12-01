use std::{path::PathBuf, sync::Arc};

use clap::Parser;
#[cfg(feature = "subscriber")]
use moq_radio::subscriber::{Subscriber, SubscriberConfig};
use moq_radio::{
    publisher::{Publisher, PublisherConfig},
    songs::DirSongProvider,
};

#[derive(Debug, clap::Parser)]
enum Command {
    Publish {
        /// Folder of songs to play.
        #[arg(long, default_value = "/Users/ibomb/radio")]
        songs: PathBuf,
        /// Publish a voice track from a mic, optionally naming the input device
        #[cfg(feature = "voice")]
        #[arg(long, num_args = 0..=1)]
        mic: Option<Option<String>>,
    },
    #[cfg(feature = "subscriber")]
    Subscribe {
        /// Audio track to play: music, radio or voice
        #[arg(long, default_value = "music")]
        track: String,
    },
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("moq_radio=debug,warn")
        .init();
    let command = Command::parse();
    let origin = moq_tokio::origin::spawn();

    let session_fut = run_session(origin.clone(), matches!(command, Command::Publish { .. }));
    let media_fut = async {
        match command {
            Command::Publish {
                songs,
                #[cfg(feature = "voice")]
                mic,
            } => {
                #[cfg(feature = "voice")]
                let voice = mic.map(|device| moq_radio::publisher::VoiceConfig { device });
                #[cfg(not(feature = "voice"))]
                let voice = None;
                run_publisher(
                    origin,
                    PublisherConfig {
                        songs: Arc::new(DirSongProvider::new(&songs).await?),
                        voice,
                    },
                )
                .await
            }
            #[cfg(feature = "subscriber")]
            Command::Subscribe { track } => {
                run_subscriber(origin.consume(), SubscriberConfig { track }).await
            }
        }
    };

    tokio::select! {
        session_res = session_fut => {
            println!("session task ended: {session_res:?}");
        },
        media_res = media_fut => {
            println!("media task ended: {media_res:?}");
        },
    };

    Ok(())
}

// Connect to the server and publish our origin of broadcasts.
async fn run_session(origin: moq_net::origin::Producer, publish: bool) -> eyre::Result<()> {
    // Optional: Use moq_tokio to make a QUIC client.
    let client = moq_tokio::connect::Config::default().init(Default::default())?;

    // For local development, use: http://localhost:4443
    // The "anon" path is usually configured to bypass authentication; be careful!
    let url = url::Url::parse("https://cdn.moq.dev/anon/moq-radio/test").unwrap();

    // Establish a WebTransport/QUIC connection and MoQ handshake.
    // The connection automatically redials with backoff if it drops.
    let connection = if publish {
        client.with_publisher(&origin)
    } else {
        client.with_subscriber(origin)
    }
    .connect(url);

    // Wait until the connection gives up for good.
    connection.closed().await?;

    println!("conn to relay closed, exiting...");

    std::process::exit(0);
}

async fn run_publisher(
    origin: moq_net::origin::Producer,
    config: PublisherConfig,
) -> eyre::Result<()> {
    let publisher = Publisher::new(origin, config);

    publisher.run().await?;

    Ok(())
}

#[cfg(feature = "subscriber")]
async fn run_subscriber(
    origin: moq_net::origin::Consumer,
    config: SubscriberConfig,
) -> eyre::Result<()> {
    let subscriber = Subscriber::new(origin, config);

    subscriber.run().await?;

    Ok(())
}
