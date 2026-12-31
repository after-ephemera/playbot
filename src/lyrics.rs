//! Keyless lyrics lookup across multiple sources.
//!
//! Sources are tried in order of precision, stopping at the first confident
//! match:
//!
//! 1. LRCLIB exact lookup (`/api/get`) using title, artist, album and duration
//! 2. LRCLIB structured search (`/api/search?track_name=..&artist_name=..`)
//! 3. LRCLIB free-text search (`/api/search?q=..`)
//! 4. lyrics.ovh (`/v1/{artist}/{title}`)
//!
//! Each source is queried with a few title/artist variants (e.g. with
//! "- Remastered 2011" or "(feat. X)" stripped), and search results are scored
//! against the requested track so we never show lyrics for the wrong song.

use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::time::Duration;

use crate::db::TrackInfo;

/// LRCLIB: a free, open lyrics API that requires no API key.
/// https://lrclib.net/docs
const LRCLIB_BASE_URL: &str = "https://lrclib.net/api";

/// lyrics.ovh: a free, keyless lyrics API.
/// https://lyricsovh.docs.apiary.io/
const LYRICS_OVH_BASE_URL: &str = "https://api.lyrics.ovh/v1";

/// LRCLIB asks clients to identify themselves via User-Agent.
const USER_AGENT: &str = concat!(
    "playbot/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/after-ephemera/playbot)"
);

/// Max allowed difference between Spotify's duration and a search result's.
const DURATION_TOLERANCE_SECS: f64 = 5.0;

/// Words that mark a " - suffix" or "(group)" in a title as edition noise.
const TITLE_NOISE: &[&str] = &[
    "remaster",
    "live",
    "version",
    "edit",
    "mix",
    "mono",
    "stereo",
    "acoustic",
    "demo",
    "bonus",
    "deluxe",
    "anniversary",
    "single",
    "explicit",
    "clean",
    "instrumental",
    "from ",
    "feat",
    "ft.",
    "with ",
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibTrack {
    track_name: String,
    artist_name: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    plain_lyrics: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LyricsOvhResponse {
    lyrics: Option<String>,
}

/// What we're looking for.
#[derive(Debug, Clone)]
struct Query {
    title: String,
    artist: String,
    album: String,
    duration_secs: Option<f64>,
}

impl Query {
    fn from_track(track: &TrackInfo) -> Self {
        Self {
            title: track.track_name.clone(),
            artist: track.artist_name.clone(),
            album: track.album_name.clone(),
            duration_secs: (track.duration_ms > 0).then_some(track.duration_ms as f64 / 1000.0),
        }
    }
}

/// A lyrics result returned by one of the sources, before validation.
#[derive(Debug)]
struct Candidate {
    title: String,
    artist: String,
    duration_secs: Option<f64>,
    instrumental: bool,
    lyrics: Option<String>,
}

impl From<LrclibTrack> for Candidate {
    fn from(t: LrclibTrack) -> Self {
        Self {
            title: t.track_name,
            artist: t.artist_name,
            duration_secs: t.duration,
            instrumental: t.instrumental,
            lyrics: t.plain_lyrics,
        }
    }
}

impl Candidate {
    fn lyrics(&self) -> Option<&str> {
        self.lyrics
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
    }
}

/// The outcome of a full lookup.
#[derive(Debug, PartialEq)]
enum Outcome {
    Found {
        title: String,
        artist: String,
        lyrics: String,
        source: &'static str,
    },
    Instrumental,
    NotFound,
}

/// Client for fetching song lyrics automatically, without any API key.
pub struct LyricsClient {
    http: reqwest::Client,
}

impl LyricsClient {
    /// Create a new lyrics client.
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap_or_default();
        Self { http }
    }

    /// Fetch lyrics for a track, trying each source until one matches.
    ///
    /// Returns the lyrics as a formatted string, or a "not found" /
    /// "instrumental" message if no source has lyrics. Only returns an error
    /// if every lyrics service was unreachable.
    pub async fn get_lyrics(&self, track: &TrackInfo) -> Result<String> {
        let query = Query::from_track(track);
        let outcome = self.lookup(&query).await?;
        Ok(format_outcome(&outcome, &query))
    }

    async fn lookup(&self, query: &Query) -> Result<Outcome> {
        let variants = query_variants(query);

        // lyrics.ovh is slow (~5s on a miss), so start it in the background
        // while LRCLIB runs, and cancel it if LRCLIB finds a match.
        let fallback = tokio::spawn(lookup_lyrics_ovh(self.http.clone(), variants.clone()));

        let lrclib_err = match self.lookup_lrclib(query, &variants).await {
            Ok((Some(outcome), _)) => {
                fallback.abort();
                return Ok(outcome);
            }
            // LRCLIB knows it's instrumental; lyrics.ovh tends to return junk
            // for those, so trust LRCLIB.
            Ok((None, true)) => {
                fallback.abort();
                return Ok(Outcome::Instrumental);
            }
            Ok((None, false)) => None,
            Err(e) => Some(e),
        };

        let fallback = fallback
            .await
            .unwrap_or_else(|e| Err(anyhow!("lyrics.ovh task failed: {e}")));
        match (fallback, lrclib_err) {
            (Ok(Some(outcome)), _) => Ok(outcome),
            (Ok(None), _) | (Err(_), None) => Ok(Outcome::NotFound),
            (Err(ovh), Some(lrclib)) => Err(anyhow!(
                "Failed to reach any lyrics service (LRCLIB: {lrclib:#}; lyrics.ovh: {ovh:#})"
            )),
        }
    }

    /// Returns (match, saw_matching_instrumental). Errors only if the very
    /// first request fails at the transport level, so an LRCLIB outage
    /// doesn't cost one timeout per variant.
    async fn lookup_lrclib(
        &self,
        query: &Query,
        variants: &[(String, String)],
    ) -> Result<(Option<Outcome>, bool)> {
        let mut saw_instrumental = false;

        // 1. Exact lookup. LRCLIB matches duration within ±2s itself.
        if let Some(duration) = query.duration_secs {
            let duration = format!("{}", duration.round() as i64);
            let resp = self
                .http
                .get(format!("{LRCLIB_BASE_URL}/get"))
                .query(&[
                    ("track_name", query.title.as_str()),
                    ("artist_name", query.artist.as_str()),
                    ("album_name", query.album.as_str()),
                    ("duration", duration.as_str()),
                ])
                .send()
                .await
                .map_err(reqwest::Error::without_url)?;
            if resp.status().is_success() {
                if let Ok(track) = resp.json::<LrclibTrack>().await {
                    let c = Candidate::from(track);
                    if let Some(o) = accept(&c, query, "LRCLIB") {
                        return Ok((Some(o), false));
                    }
                    saw_instrumental |= c.instrumental;
                }
            } else if resp.status() != reqwest::StatusCode::NOT_FOUND {
                resp.error_for_status()?;
            }
        }

        // 2. Structured search, then 3. free-text search, for each variant.
        let mut searches: Vec<Vec<(&str, String)>> = variants
            .iter()
            .map(|(t, a)| vec![("track_name", t.clone()), ("artist_name", a.clone())])
            .collect();
        searches.extend(
            variants
                .iter()
                .map(|(t, a)| vec![("q", format!("{t} {a}"))]),
        );
        searches.dedup();

        for params in searches {
            let results: Vec<LrclibTrack> = match self
                .http
                .get(format!("{LRCLIB_BASE_URL}/search"))
                .query(&params)
                .send()
                .await
                .and_then(|r| r.error_for_status())
            {
                Ok(r) => r.json().await.unwrap_or_default(),
                // Already got through once; treat later failures as misses.
                Err(_) => continue,
            };
            let candidates: Vec<Candidate> = results.into_iter().map(Candidate::from).collect();
            if let Some(o) = best_match(&candidates, query, "LRCLIB") {
                return Ok((Some(o), false));
            }
            saw_instrumental |= candidates
                .iter()
                .any(|c| c.instrumental && matches_track(c, query));
        }

        Ok((None, saw_instrumental))
    }
}

/// Query lyrics.ovh for every variant concurrently and take the first hit.
///
/// lyrics.ovh only does exact artist/title lookups and returns no metadata,
/// so the request path itself is the match. Errors only if every request
/// failed to reach the service.
async fn lookup_lyrics_ovh(
    http: reqwest::Client,
    variants: Vec<(String, String)>,
) -> Result<Option<Outcome>> {
    let mut tasks = tokio::task::JoinSet::new();
    for (title, artist) in variants {
        tasks.spawn(fetch_lyrics_ovh(http.clone(), title, artist));
    }

    let mut last_err = None;
    let mut reached = false;
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(Some(outcome))) => return Ok(Some(outcome)),
            Ok(Ok(None)) => reached = true,
            Ok(Err(e)) => last_err = Some(e),
            Err(e) => last_err = Some(anyhow!("lyrics.ovh task failed: {e}")),
        }
    }
    match (reached, last_err) {
        (false, Some(e)) => Err(e),
        _ => Ok(None),
    }
}

/// One lyrics.ovh lookup. `Ok(None)` means the service answered but had no
/// lyrics.
async fn fetch_lyrics_ovh(
    http: reqwest::Client,
    title: String,
    artist: String,
) -> Result<Option<Outcome>> {
    let mut url = reqwest::Url::parse(LYRICS_OVH_BASE_URL)?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("bad lyrics.ovh base URL"))?
        .push(&artist)
        .push(&title);
    let resp = http
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let Ok(body) = resp.json::<LyricsOvhResponse>().await else {
        return Ok(None);
    };
    Ok(body
        .lyrics
        .map(|l| clean_lyrics_ovh(&l))
        .filter(|l| !l.is_empty())
        .map(|lyrics| Outcome::Found {
            title,
            artist,
            lyrics,
            source: "lyrics.ovh",
        }))
}

/// Format a lookup outcome for display.
fn format_outcome(outcome: &Outcome, query: &Query) -> String {
    match outcome {
        Outcome::Found {
            title,
            artist,
            lyrics,
            source,
        } => format!("🎵 {title}\n👤 {artist}\n\n{lyrics}\n\n(lyrics via {source})"),
        Outcome::Instrumental => {
            format!("'{}' by '{}' is instrumental", query.title, query.artist)
        }
        Outcome::NotFound => {
            format!(
                "No lyrics found for '{}' by '{}'",
                query.title, query.artist
            )
        }
    }
}

/// Distinct (title, artist) pairs to try, most specific first.
fn query_variants(query: &Query) -> Vec<(String, String)> {
    let titles = [query.title.trim().to_string(), clean_title(&query.title)];
    let artists = [
        query.artist.trim().to_string(),
        primary_artist(&query.artist),
    ];
    let mut out: Vec<(String, String)> = Vec::new();
    for a in &artists {
        for t in &titles {
            let pair = (t.clone(), a.clone());
            if !t.is_empty() && !a.is_empty() && !out.contains(&pair) {
                out.push(pair);
            }
        }
    }
    out
}

/// Strip edition noise like " - Remastered 2011", "(feat. X)", "[Live]".
fn clean_title(title: &str) -> String {
    let mut s = title.trim().to_string();

    // Drop " - suffix" segments that describe the edition.
    if let Some(idx) = s.find(" - ") {
        let suffix = s[idx + 3..].to_lowercase();
        if TITLE_NOISE.iter().any(|w| suffix.contains(w)) {
            s.truncate(idx);
        }
    }

    // Drop (...) and [...] groups that describe the edition or features.
    for (open, close) in [('(', ')'), ('[', ']')] {
        while let Some(start) = s.find(open) {
            let Some(len) = s[start..].find(close) else {
                break;
            };
            let inner = s[start + 1..start + len].to_lowercase();
            if TITLE_NOISE.iter().any(|w| inner.contains(w)) {
                s.replace_range(start..=start + len, "");
            } else {
                break;
            }
        }
    }

    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// First listed artist, e.g. "A, B" / "A feat. B" -> "A".
fn primary_artist(artist: &str) -> String {
    let lower = artist.to_lowercase();
    let cut = [", ", " feat. ", " feat ", " ft. ", " featuring ", " with "]
        .iter()
        .filter_map(|sep| lower.find(sep))
        .min()
        .unwrap_or(artist.len());
    artist[..cut].trim().to_string()
}

/// Lowercase, `&` -> "and", punctuation stripped, whitespace collapsed,
/// leading "the " dropped.
fn normalize(s: &str) -> String {
    let s = s.to_lowercase().replace('&', " and ");
    let s: String = s
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
    joined
        .strip_prefix("the ")
        .map(str::to_string)
        .unwrap_or(joined)
}

/// Whether `a` and `b` are equal, or one contains the other as whole words.
fn loosely_equal(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    format!(" {long} ").contains(&format!(" {short} "))
}

/// Whether a candidate plausibly is the requested track.
fn matches_track(c: &Candidate, query: &Query) -> bool {
    let want_title = normalize(&clean_title(&query.title));
    let got_title = normalize(&clean_title(&c.title));
    if !loosely_equal(&want_title, &got_title) {
        return false;
    }

    let got_artist = normalize(&c.artist);
    let artist_ok = [&query.artist, &primary_artist(&query.artist)]
        .iter()
        .any(|a| loosely_equal(&normalize(a), &got_artist));
    if !artist_ok {
        return false;
    }

    match (query.duration_secs, c.duration_secs) {
        (Some(want), Some(got)) if got > 0.0 => (want - got).abs() <= DURATION_TOLERANCE_SECS,
        _ => true,
    }
}

/// Accept a single candidate if it matches and has lyrics.
fn accept(c: &Candidate, query: &Query, source: &'static str) -> Option<Outcome> {
    let lyrics = c.lyrics()?;
    matches_track(c, query).then(|| Outcome::Found {
        title: c.title.clone(),
        artist: c.artist.clone(),
        lyrics: lyrics.to_string(),
        source,
    })
}

/// Best matching candidate with lyrics; prefers the closest duration.
fn best_match(candidates: &[Candidate], query: &Query, source: &'static str) -> Option<Outcome> {
    candidates
        .iter()
        .filter(|c| c.lyrics().is_some() && matches_track(c, query))
        .min_by(|a, b| {
            let dist = |c: &Candidate| match (query.duration_secs, c.duration_secs) {
                (Some(w), Some(g)) => (w - g).abs(),
                _ => DURATION_TOLERANCE_SECS,
            };
            dist(a).total_cmp(&dist(b))
        })
        .and_then(|c| accept(c, query, source))
}

/// lyrics.ovh often prefixes "Paroles de la chanson X par Y" and uses CRLF.
fn clean_lyrics_ovh(lyrics: &str) -> String {
    let normalized = lyrics.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = normalized.lines().peekable();
    if lines
        .peek()
        .is_some_and(|l| l.trim_start().starts_with("Paroles de la chanson"))
    {
        lines.next();
    }
    lines.collect::<Vec<_>>().join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(title: &str, artist: &str, duration: Option<f64>) -> Query {
        Query {
            title: title.into(),
            artist: artist.into(),
            album: String::new(),
            duration_secs: duration,
        }
    }

    fn cand(title: &str, artist: &str, duration: Option<f64>, lyrics: Option<&str>) -> Candidate {
        Candidate {
            title: title.into(),
            artist: artist.into(),
            duration_secs: duration,
            instrumental: false,
            lyrics: lyrics.map(String::from),
        }
    }

    #[test]
    fn cleans_edition_noise_from_titles() {
        assert_eq!(clean_title("Let It Be - Remastered 2009"), "Let It Be");
        assert_eq!(clean_title("Song (feat. Someone)"), "Song");
        assert_eq!(clean_title("Song [Live at Wembley]"), "Song");
        assert_eq!(clean_title("Song - Radio Edit"), "Song");
        // Meaningful parts are kept.
        assert_eq!(clean_title("Hey Jude"), "Hey Jude");
        assert_eq!(clean_title("Help! (Reprise)"), "Help! (Reprise)");
        assert_eq!(clean_title("Rock - Paper"), "Rock - Paper");
    }

    #[test]
    fn extracts_primary_artist() {
        assert_eq!(primary_artist("Daft Punk, Pharrell Williams"), "Daft Punk");
        assert_eq!(primary_artist("A feat. B"), "A");
        assert_eq!(primary_artist("Simon & Garfunkel"), "Simon & Garfunkel");
    }

    #[test]
    fn variants_are_deduplicated() {
        let q = query("Hey Jude", "The Beatles", None);
        assert_eq!(query_variants(&q).len(), 1);
        let q = query(
            "Get Lucky - Radio Edit",
            "Daft Punk, Pharrell Williams",
            None,
        );
        assert_eq!(query_variants(&q).len(), 4);
    }

    #[test]
    fn normalizes_for_comparison() {
        assert_eq!(normalize("The Beatles"), "beatles");
        assert_eq!(normalize("Simon & Garfunkel"), "simon and garfunkel");
        assert_eq!(normalize("Don't Stop Me Now!"), "don t stop me now");
    }

    #[test]
    fn rejects_wrong_song() {
        let q = query("Yesterday", "The Beatles", Some(125.0));
        let c = cand("Yesterday Once More", "Carpenters", Some(230.0), Some("x"));
        assert!(!matches_track(&c, &q));
    }

    #[test]
    fn rejects_duration_mismatch() {
        let q = query("Song", "Artist", Some(200.0));
        assert!(!matches_track(
            &cand("Song", "Artist", Some(260.0), Some("x")),
            &q
        ));
        assert!(matches_track(
            &cand("Song", "Artist", Some(203.0), Some("x")),
            &q
        ));
        assert!(matches_track(&cand("Song", "Artist", None, Some("x")), &q));
    }

    #[test]
    fn matches_featured_and_remastered_variants() {
        let q = query(
            "Get Lucky (feat. Pharrell Williams) - Radio Edit",
            "Daft Punk, Pharrell Williams",
            None,
        );
        assert!(matches_track(
            &cand("Get Lucky", "Daft Punk", None, Some("x")),
            &q
        ));
    }

    #[test]
    fn best_match_skips_bad_candidates_and_prefers_closest_duration() {
        let q = query("Song", "Artist", Some(200.0));
        let cands = vec![
            cand("Other", "Artist", Some(200.0), Some("wrong song")),
            cand("Song", "Artist", Some(200.0), None),
            cand("Song", "Artist", Some(204.0), Some("far")),
            cand("Song", "Artist", Some(201.0), Some("close")),
        ];
        match best_match(&cands, &q, "test") {
            Some(Outcome::Found { lyrics, .. }) => assert_eq!(lyrics, "close"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn formats_outcomes() {
        let q = query("Song", "Artist", None);
        let found = Outcome::Found {
            title: "Song".into(),
            artist: "Artist".into(),
            lyrics: "la la la".into(),
            source: "LRCLIB",
        };
        assert_eq!(
            format_outcome(&found, &q),
            "🎵 Song\n👤 Artist\n\nla la la\n\n(lyrics via LRCLIB)"
        );
        assert!(format_outcome(&Outcome::Instrumental, &q).contains("instrumental"));
        assert!(format_outcome(&Outcome::NotFound, &q).starts_with("No lyrics found"));
    }

    #[test]
    fn cleans_lyrics_ovh_output() {
        let raw = "Paroles de la chanson Song par Artist\r\nline one\r\nline two\r\n";
        assert_eq!(clean_lyrics_ovh(raw), "line one\nline two");
    }

    #[test]
    fn parses_lrclib_json() {
        let json = r#"[{"id":1,"trackName":"T","artistName":"A","albumName":"B","duration":354.0,"instrumental":false,"plainLyrics":"hi","syncedLyrics":null}]"#;
        let parsed: Vec<LrclibTrack> = serde_json::from_str(json).unwrap();
        assert_eq!(parsed[0].plain_lyrics.as_deref(), Some("hi"));
        assert_eq!(parsed[0].duration, Some(354.0));
    }

    /// Hits the real services. Run with `cargo test -- --ignored live_`.
    #[tokio::test]
    #[ignore]
    async fn live_lookup_finds_known_songs() {
        let client = LyricsClient::new();
        for (title, artist, album, ms) in [
            (
                "Bohemian Rhapsody",
                "Queen",
                "A Night At The Opera",
                354_000,
            ),
            (
                "Let It Be - Remastered 2009",
                "The Beatles",
                "Let It Be",
                243_000,
            ),
            (
                "Get Lucky (feat. Pharrell Williams and Nile Rodgers) - Radio Edit",
                "Daft Punk, Pharrell Williams, Nile Rodgers",
                "Get Lucky",
                248_000,
            ),
        ] {
            let q = Query {
                title: title.into(),
                artist: artist.into(),
                album: album.into(),
                duration_secs: Some(ms as f64 / 1000.0),
            };
            let outcome = client.lookup(&q).await.unwrap();
            assert!(
                matches!(outcome, Outcome::Found { .. }),
                "{title}: {outcome:?}"
            );
        }
    }
}
