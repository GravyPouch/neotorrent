//! Serve a local media file the way the app's built-in player gets it, and
//! print the URL. Handy for trying a file against AVPlayer or an AirPlay
//! receiver without the app:
//!
//!     cargo run --release -p neotorrent-core --example play -- movie.mkv [direct|remux|transcode]

use std::path::PathBuf;
use std::time::Duration;

use librqbit::{create_torrent, CreateTorrentOptions};
use neotorrent_core::media::Level;
use neotorrent_core::session::{snapshot, NeoTorrentSession};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let file = PathBuf::from(
        args.next()
            .ok_or("usage: play <file> [direct|remux|transcode]")?,
    )
    .canonicalize()?;
    let level = match args.next().as_deref() {
        Some("remux") => Level::Remux,
        Some("transcode") => Level::Transcode,
        _ => Level::Auto,
    };
    let state = std::env::temp_dir().join(format!("neotorrent-play-{}", std::process::id()));
    let torrent = state.join("file.torrent");
    std::fs::create_dir_all(&state)?;
    let created = create_torrent(&file, CreateTorrentOptions::default()).await?;
    std::fs::write(&torrent, created.as_bytes()?)?;

    let downloads = file
        .parent()
        .ok_or("file has no parent folder")?
        .to_path_buf();
    let session = NeoTorrentSession::new(downloads, state.clone()).await?;
    let id = session
        .add(&torrent.to_string_lossy(), None, false)
        .await?
        .id;
    while !snapshot(&session.handle(id)?).is_finished {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let playback = session.start_playback(id, 0, Vec::new(), level).await?;
    println!("{:?} {}", playback.kind, playback.url);
    println!(
        "stream {}",
        format_args!(
            "http://127.0.0.1:{}/torrents/{id}/stream/0",
            session.streaming_port()
        )
    );

    // Also offer it as a DLNA media server, and list the renderers around.
    let port = session
        .set_sharing(Some("NeoTorrent (example)".into()), Vec::new())
        .await?;
    println!("dlna http://127.0.0.1:{port}/dlna/device.xml");
    for target in session.cast_targets(Duration::from_secs(2)).await? {
        println!("renderer {} {}", target.name, target.location);
    }

    tokio::signal::ctrl_c().await?;
    session.set_sharing(None, Vec::new()).await?;
    session.stop_playback(&playback.token);
    session.shutdown().await;
    let _ = std::fs::remove_dir_all(state);
    Ok(())
}
