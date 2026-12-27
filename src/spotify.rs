use anyhow::{anyhow, Result};
use serde::Serialize;

use crate::db::TrackInfo;

/// Snapshot of the Spotify player, including paused state.
#[derive(Debug, Serialize)]
pub struct PlayerState {
    /// `playing`, `paused`, `stopped`, or `not_running`.
    pub state: String,
    pub position_ms: i64,
    pub volume: i64,
    pub artwork_url: String,
    pub track: Option<TrackInfo>,
}

/// Transport actions the web UI can send to Spotify.
#[derive(Debug, Clone, Copy)]
pub enum Control {
    PlayPause,
    Next,
    Previous,
}

impl Control {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "playpause" => Some(Self::PlayPause),
            "next" => Some(Self::Next),
            "previous" => Some(Self::Previous),
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    fn applescript_verb(self) -> &'static str {
        match self {
            Self::PlayPause => "playpause",
            Self::Next => "next track",
            Self::Previous => "previous track",
        }
    }
}

/// Client that reads track information from the local Spotify desktop app.
///
/// On macOS, this uses AppleScript via `osascript`. No API credentials are needed.
pub struct SpotifyClient;

impl SpotifyClient {
    /// Create a new Spotify client.
    ///
    /// Returns an error on unsupported platforms.
    pub fn new() -> Result<Self> {
        Ok(Self)
    }

    /// Get the currently playing track from the Spotify desktop app.
    ///
    /// Returns an error if Spotify is not running or no track is playing.
    pub async fn get_current_track(&self) -> Result<TrackInfo> {
        #[cfg(target_os = "macos")]
        {
            self.get_current_track_macos()
        }

        #[cfg(not(target_os = "macos"))]
        {
            Err(anyhow!("Only macOS is currently supported"))
        }
    }

    /// Get the player state, including the current track even when paused.
    pub async fn get_player_state(&self) -> Result<PlayerState> {
        #[cfg(target_os = "macos")]
        {
            self.get_player_state_macos()
        }

        #[cfg(not(target_os = "macos"))]
        {
            Err(anyhow!("Only macOS is currently supported"))
        }
    }

    /// Send a transport command (play/pause, next, previous) to Spotify.
    pub async fn control(&self, action: Control) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            let script = format!(
                r#"if application "Spotify" is running then tell application "Spotify" to {}"#,
                action.applescript_verb()
            );
            run_osascript(&script).map(|_| ())
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = action;
            Err(anyhow!("Only macOS is currently supported"))
        }
    }

    #[cfg(target_os = "macos")]
    fn get_player_state_macos(&self) -> Result<PlayerState> {
        // Fields are separated by ASCII unit separator (0x1F) so `|` in titles
        // can't break parsing.
        let script = r#"
            if application "Spotify" is not running then return "not_running"
            tell application "Spotify"
                set fieldSep to (ASCII character 31)
                set pState to player state as string
                if pState is "stopped" then return "stopped"
                set curTrack to current track
                return pState & fieldSep & (player position as string) & fieldSep & (sound volume as string) & fieldSep & (spotify url of curTrack) & fieldSep & (name of curTrack) & fieldSep & (artist of curTrack) & fieldSep & (album of curTrack) & fieldSep & (duration of curTrack as string) & fieldSep & (artwork url of curTrack)
            end tell
        "#;
        let out = run_osascript(script)?;
        parse_player_state(&out)
    }

    #[cfg(target_os = "macos")]
    fn get_current_track_macos(&self) -> Result<TrackInfo> {
        use anyhow::Context;
        use std::process::Command;

        let script = r#"
            if application "Spotify" is running then
                tell application "Spotify"
                    if player state is playing then
                        set trackURI to spotify url of current track
                        set trackName to name of current track
                        set artistName to artist of current track
                        set albumName to album of current track
                        set trackDuration to duration of current track
                        return trackURI & "|" & trackName & "|" & artistName & "|" & albumName & "|" & trackDuration
                    else
                        error "No track is currently playing"
                    end if
                end tell
            else
                error "Spotify is not running"
            end if
        "#;

        let output = Command::new("osascript")
            .arg("-e")
            .arg(script)
            .output()
            .context("Failed to execute osascript")?;

        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "Spotify is not running or no track is playing. \
                 Make sure Spotify desktop app is open and playing a song.\nError: {}",
                error.trim()
            ));
        }

        let result = String::from_utf8_lossy(&output.stdout);
        let parts: Vec<&str> = result.trim().split('|').collect();

        if parts.len() < 5 {
            return Err(anyhow!("Failed to parse Spotify track information"));
        }

        let track_id = parts[0].to_string(); // Spotify URI: spotify:track:xxxxx
        let track_name = parts[1].to_string();
        let artist_name = parts[2].to_string();
        let album_name = parts[3].to_string();
        let duration_ms = parts[4].parse::<i64>().unwrap_or(0);

        Ok(TrackInfo {
            track_id,
            track_name,
            artist_name,
            album_name,
            release_date: String::new(),
            duration_ms,
            popularity: 0,
            genres: String::new(),
            lyrics: None,
            producers: String::new(),
            writers: String::new(),
        })
    }
}

#[cfg(target_os = "macos")]
fn run_osascript(script: &str) -> Result<String> {
    use anyhow::Context;
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .context("Failed to execute osascript")?;
    if !output.status.success() {
        return Err(anyhow!(
            "osascript failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Parse the `\x1f`-separated output of the player-state AppleScript.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_player_state(raw: &str) -> Result<PlayerState> {
    let empty = |state: &str| PlayerState {
        state: state.to_string(),
        position_ms: 0,
        volume: 0,
        artwork_url: String::new(),
        track: None,
    };
    if raw == "not_running" || raw == "stopped" {
        return Ok(empty(raw));
    }
    let parts: Vec<&str> = raw.split('\x1f').collect();
    if parts.len() < 9 {
        return Err(anyhow!("Failed to parse Spotify player state: {raw:?}"));
    }
    // AppleScript may format reals with a locale decimal comma.
    let position_secs: f64 = parts[1].replace(',', ".").parse().unwrap_or(0.0);
    Ok(PlayerState {
        state: parts[0].to_string(),
        position_ms: (position_secs * 1000.0) as i64,
        volume: parts[2].parse().unwrap_or(0),
        artwork_url: parts[8].to_string(),
        track: Some(TrackInfo {
            track_id: parts[3].to_string(),
            track_name: parts[4].to_string(),
            artist_name: parts[5].to_string(),
            album_name: parts[6].to_string(),
            release_date: String::new(),
            duration_ms: parts[7].parse().unwrap_or(0),
            popularity: 0,
            genres: String::new(),
            lyrics: None,
            producers: String::new(),
            writers: String::new(),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_playing_state() {
        let raw = "playing\x1f12,5\x1f80\x1fspotify:track:abc\x1fA | B\x1fArtist\x1fAlbum\x1f200000\x1fhttps://img";
        let s = parse_player_state(raw).unwrap();
        assert_eq!(s.state, "playing");
        assert_eq!(s.position_ms, 12_500);
        assert_eq!(s.volume, 80);
        let t = s.track.unwrap();
        assert_eq!(t.track_name, "A | B");
        assert_eq!(t.duration_ms, 200_000);
    }

    #[test]
    fn parses_not_running() {
        let s = parse_player_state("not_running").unwrap();
        assert_eq!(s.state, "not_running");
        assert!(s.track.is_none());
    }
}
