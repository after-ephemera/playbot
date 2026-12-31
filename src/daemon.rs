use anyhow::Result;
use std::time::{Duration, Instant};

use crate::db::Database;
use crate::mcp;
use crate::spotify::SpotifyClient;
use crate::web;

/// What the daemon runs alongside its poll loop.
pub struct Options {
    pub poll_secs: u64,
    /// Serve MCP on stdio. Off for launchd, where stdin is `/dev/null` and
    /// the MCP server would see EOF and stop the daemon immediately.
    pub mcp: bool,
    /// Also serve the web UI on this port.
    pub web_port: Option<u16>,
}

/// Run the poll loop plus the optional MCP and web servers.
///
/// The poll loop records play events to the database. Everything stops on
/// Ctrl-C, SIGTERM (`launchctl bootout`), or when any part exits (e.g. the
/// MCP server seeing stdin close).
pub async fn run(db_path: &str, opts: Options) -> Result<()> {
    let mut parts = vec![format!("polling every {}s", opts.poll_secs)];
    if opts.mcp {
        parts.push("MCP on stdio".into());
    }
    if let Some(port) = opts.web_port {
        parts.push(format!("web UI on http://127.0.0.1:{port}"));
    }
    eprintln!("🎧 Playbot daemon started ({}).", parts.join(", "));

    let mcp = async {
        match opts.mcp {
            true => mcp::serve(Database::new(db_path)?).await,
            false => std::future::pending().await,
        }
    };
    let web = async {
        match opts.web_port {
            Some(port) => web::serve(Database::new(db_path)?, port).await,
            None => std::future::pending().await,
        }
    };

    tokio::select! {
        r = poll_loop(db_path, opts.poll_secs) => r,
        r = mcp => r,
        r = web => r,
        _ = shutdown_signal() => {
            eprintln!("🛑 Daemon stopped.");
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn poll_loop(db_path: &str, poll_secs: u64) -> Result<()> {
    let db = Database::new(db_path)?;
    let client = SpotifyClient::new()?;
    let mut current_track_id: Option<String> = None;
    let mut current_event_id: Option<i64> = None;
    let mut track_start: Option<Instant> = None;

    loop {
        tokio::time::sleep(Duration::from_secs(poll_secs)).await;

        match client.get_current_track().await {
            Ok(track) => {
                let changed = current_track_id.as_deref() != Some(&track.track_id);
                if changed {
                    if let (Some(eid), Some(start)) = (current_event_id, track_start) {
                        let elapsed_ms = start.elapsed().as_millis() as i64;
                        let _ = db.record_play_end(eid, elapsed_ms);
                    }

                    if db.get_track_info(&track.track_id)?.is_none() {
                        db.insert_track_info(&track)?;
                    }

                    let eid = db.record_play_start(&track.track_id)?;
                    current_event_id = Some(eid);
                    track_start = Some(Instant::now());

                    eprintln!("▶  {} — {}", track.track_name, track.artist_name);
                    current_track_id = Some(track.track_id);
                }
            }
            Err(_) => {
                if let (Some(eid), Some(start)) = (current_event_id.take(), track_start.take()) {
                    let elapsed_ms = start.elapsed().as_millis() as i64;
                    let _ = db.record_play_end(eid, elapsed_ms);
                }
                current_track_id = None;
            }
        }
    }
}
