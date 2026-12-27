# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
cargo build                  # debug build
cargo build --release        # optimized build -> target/release/pb
cargo run -- <args>          # run locally, e.g. cargo run -- --search "bohemian"
cargo install --path .       # install the `pb` binary to ~/.cargo/bin/

cargo test                   # run all tests
cargo test <name>            # run a single test by name, e.g. cargo test search_finds_by_artist

cargo fmt                    # format (CI runs `cargo fmt --check`)
cargo clippy -- -D warnings  # lint; warnings are errors in CI
```

CI (`.github/workflows/ci.yml`) runs fmt-check, clippy (`-D warnings`), build, and test on `macos-latest`. Run all three (`fmt`, `clippy`, `test`) before submitting a PR.

## Architecture

`pb` is a single-binary Rust CLI (binary name `pb`, package name `playbot`) that reports the currently playing Spotify track with lyrics and metadata, caching everything in a local SQLite database. There are **no API keys / OAuth** — it reads the local Spotify desktop app directly and fetches lyrics from a keyless service.

### Data flow (the core path: `pb` with no args)

`main.rs` orchestrates everything in three stages:
1. `initialize()` — ensures `~/.pb/` exists, resolves the config path, runs one-time migrations of a legacy `config.toml`/`playbot.db` from CWD into `~/.pb/`, then opens and `init()`s the DB.
2. `dispatch()` — routes to a handler based on CLI flags (`--browse`, `--count`, `--search`, `--recent`, else now-playing).
3. `handle_now_playing()` — gets the current track from Spotify, checks the cache by `track_id`, fetches lyrics on a miss (or with `--refresh`), writes back to the cache, and prints.

### Module responsibilities

- **`spotify.rs`** — `SpotifyClient` reads the current track via macOS AppleScript (`osascript`). The script returns a `|`-delimited string parsed into a `TrackInfo`. `track_id` is the Spotify URI (`spotify:track:xxxxx`). **macOS-only**: non-macOS builds compile but return an error at runtime (`#[cfg(target_os = "macos")]`).
- **`db.rs`** — `Database` wraps a `rusqlite` `Connection`. `TrackInfo` is the central data struct shared across all modules (comma-separated strings for `genres`/`producers`/`writers`). Schema migrations are versioned via a `schema_version` table inside `init()` — add new migrations as `if current_version < N { ... }` blocks. Use `Database::new(":memory:")` for tests.
- **`lyrics.rs`** — `LyricsClient::get_lyrics(&TrackInfo)` tries keyless sources in order: [LRCLIB](https://lrclib.net/docs) exact `/api/get` (title/artist/album/duration) → LRCLIB structured search → LRCLIB free-text search → [lyrics.ovh](https://lyricsovh.docs.apiary.io/) (started concurrently since it's slow on misses). Each source is queried with title/artist variants (edition noise like "- Remastered" / "(feat. X)" stripped, primary artist), and search results are validated by normalized title, artist, and duration (±5s) so wrong-song lyrics are rejected. An LRCLIB "instrumental" match short-circuits. Live tests: `cargo test -- --ignored live_`. Returns a "not found"/"instrumental" message when there are no lyrics; only errors when the service is unreachable, and `main.rs` treats that as non-fatal (prints a warning, caches the track without lyrics so the next run retries).
- **`config.rs`** — loads TOML config (`~/.pb/config.toml`), whose only field is `database.path`. Expands a leading `~/` to `$HOME`.
- **`web.rs`** — `axum` server for `pb --web` (localhost only). Serves the single-page UI from `web/index.html` (embedded via `include_str!`, so rebuild after editing it) and a JSON API: `GET /api/now`, `POST /api/control/{playpause|next|previous}`, `GET /api/tracks?q=&sort=`, `GET /api/track/{id}`, `POST /api/track/{id}/lyrics`, `GET /api/stats?days=`. The DB sits behind `Arc<Mutex<_>>`; never hold the lock across an `.await` (lyrics fetches happen outside it). Router tests use `tower::ServiceExt::oneshot` against an in-memory DB. Theming is pure CSS: each theme in `web/index.html` is a `[data-theme="id"]` block of design tokens (color, radius, fonts, blur, glow, backdrop) plus an entry in the JS `THEMES` list; components read only tokens.
- **`daemon.rs`** — poll loop that records `play_events`, plus optional MCP-on-stdio (`--no-mcp` disables it; required under launchd, where stdin is `/dev/null` and MCP's EOF would end the daemon) and optional web UI (`--daemon --web`). Stops on Ctrl-C or SIGTERM. `scripts/service.sh` installs `contrib/launchd/com.playbot.daemon.plist` as a login agent; `PB_LABEL`/`PB_BIN`/`PB_CONFIG`/`PB_LOG` env overrides let you test it in isolation.
- **`tui.rs`** — `ratatui` + `crossterm` interactive browser (`--browse`). `App` holds view state with `InputMode` (Normal/Editing for search) and `ViewMode` (List/Detail). Vim-style keys (`j/k`, `h/l`, `Enter`, `Esc`, `q`).

### Conventions

- Errors use `anyhow::Result` with `.context(...)` throughout; AppleScript/parse failures surface user-facing guidance.
- The DB layer never knows about Spotify or lyrics — handlers in `main.rs` compose the modules and assemble the final `TrackInfo` before caching.
- DB unit tests run on any platform (in-memory SQLite); full manual testing requires macOS with Spotify running and playing.
