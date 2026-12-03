use std::path::PathBuf;

use clap::Parser;
#[cfg(feature = "subscriber")]
use moq_radio::subscriber::{Subscriber, SubscriberConfig};
use moq_radio::{
    publisher::{Publisher, PublisherConfig},
    songs::DirSongProvider,
    station,
};

#[derive(Debug, clap::Parser)]
struct Cli {
    /// Relay to connect to
    #[arg(
        long,
        global = true,
        default_value = "https://cdn.moq.dev/anon/moq-radio/test"
    )]
    relay: url::Url,
    /// Broadcast path of the station
    #[arg(long, global = true, default_value = "ibomb")]
    station: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    Publish {
        /// Folder of songs to play.
        #[arg(long, default_value = "/Users/ibomb/radio")]
        songs: PathBuf,
        /// Also publish a substation for each folder under `songs`
        #[arg(long)]
        substations: bool,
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
    let Cli {
        relay,
        station,
        command,
    } = Cli::parse();
    let origin = moq_tokio::origin::spawn();

    let session_fut = run_session(
        origin.clone(),
        relay,
        matches!(command, Command::Publish { .. }),
    );
    let media_fut = async {
        match command {
            Command::Publish {
                songs,
                substations,
                #[cfg(feature = "voice")]
                mic,
            } => {
                #[cfg(feature = "voice")]
                let voice = mic.map(|device| moq_radio::publisher::VoiceConfig { device });
                #[cfg(not(feature = "voice"))]
                let voice = None;
                let provider = DirSongProvider::new(&songs).await?;
                run_publisher(
                    origin,
                    PublisherConfig {
                        stations: station::from_dir(&station, provider, &songs, substations),
                        voice,
                        mix: true,
                    },
                )
                .await
            }
            #[cfg(feature = "subscriber")]
            Command::Subscribe { track } => {
                run_subscriber(origin.consume(), SubscriberConfig { station, track }).await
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
async fn run_session(
    origin: moq_net::origin::Producer,
    url: url::Url,
    publish: bool,
) -> eyre::Result<()> {
    let client = moq_tokio::connect::Config::default().init(Default::default())?;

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
