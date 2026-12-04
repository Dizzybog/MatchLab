//! Partner submissions and a Torznab search API over them.
//!
//! POST /torznab/submit stores a partner's original torrent (title + infohash)
//! with the identity /match gives it, once per infohash. GET /torznab/api
//! serves the stored rows to Torznab clients such as StremThru or Prowlarr.
//! Both routes stay 404 until MATCHLAB_TORZNAB_PASSWORD is set.

use std::env;
use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use quick_xml::escape::escape;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::json;

use crate::{
    indexing_response, matching_available, public_match_response, run_match, AppState,
    MatchPolicy, MatchRequest,
};

const MIN_PASSWORD_BYTES: usize = 32;
const MAX_TITLE_CHARS: usize = 1024;
const MAX_RESULTS: usize = 100;
const CATEGORY_MOVIE: u32 = 2000;
const CATEGORY_TV: u32 = 5000;

fn password() -> Option<String> {
    env::var("MATCHLAB_TORZNAB_PASSWORD")
        .ok()
        .filter(|value| value.len() >= MIN_PASSWORD_BYTES)
}

fn db_path() -> PathBuf {
    env::var("MATCHLAB_TORZNAB_DB")
        .unwrap_or_else(|_| "/data/torznab.sqlite3".into())
        .into()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}

fn password_matches(provided: Option<&str>, expected: &str) -> bool {
    provided.is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
}

/// A v1 infohash in hex, lowercased. Anything else is rejected.
fn normalize_infohash(raw: &str) -> Option<String> {
    let hash = raw.trim();
    (hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(dir);
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS torrents(
             info_hash TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             sid_start TEXT,
             sid_end TEXT,
             asid_start TEXT,
             asid_end TEXT,
             imdb_id TEXT,
             added_at INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS torrents_imdb ON torrents(imdb_id, added_at);
         CREATE INDEX IF NOT EXISTS torrents_added ON torrents(added_at);",
    )?;
    Ok(conn)
}

#[derive(Debug, Clone, PartialEq)]
struct Row {
    info_hash: String,
    title: String,
    sid_start: Option<String>,
    sid_end: Option<String>,
    asid_start: Option<String>,
    asid_end: Option<String>,
    added_at: i64,
}

fn exists(conn: &Connection, hash: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT 1 FROM torrents WHERE info_hash=?1", [hash], |_| Ok(()))
        .optional()
        .map(|row| row.is_some())
}

/// Inserts the row unless the infohash is already stored. Returns whether it was stored.
fn insert(conn: &Connection, row: &Row) -> rusqlite::Result<bool> {
    let imdb = row
        .sid_start
        .as_deref()
        .or(row.sid_end.as_deref())
        .map(|sid| sid.split(':').next().unwrap_or(sid).to_owned());
    conn.execute(
        "INSERT OR IGNORE INTO torrents
         (info_hash,title,sid_start,sid_end,asid_start,asid_end,imdb_id,added_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            row.info_hash, row.title, row.sid_start, row.sid_end,
            row.asid_start, row.asid_end, imdb, row.added_at
        ],
    )
    .map(|changed| changed == 1)
}

#[derive(Debug, Deserialize)]
pub(crate) struct Submission {
    title: String,
    infohash: String,
    /// The partner asserts this is the torrent's own name, not a folder or file inside it.
    #[serde(default)]
    original: bool,
}

fn submit_error(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({"stored": false, "error": error}))).into_response()
}

/// POST /torznab/submit with `Authorization: Bearer <MATCHLAB_TORZNAB_PASSWORD>`.
pub(crate) async fn submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Submission>,
) -> Response {
    let Some(expected) = password() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if !password_matches(provided, &expected) {
        return submit_error(StatusCode::UNAUTHORIZED, "invalid password");
    }
    if !req.original {
        return submit_error(StatusCode::UNPROCESSABLE_ENTITY, "only original torrents are accepted");
    }
    let Some(hash) = normalize_infohash(&req.infohash) else {
        return submit_error(StatusCode::UNPROCESSABLE_ENTITY, "infohash must be 40 hex characters");
    };
    let title = req.title.trim().to_owned();
    if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS {
        return submit_error(StatusCode::UNPROCESSABLE_ENTITY, "title is empty or too long");
    }

    let path = db_path();
    let lookup = {
        let (path, hash) = (path.clone(), hash.clone());
        tokio::task::spawn_blocking(move || open(&path).and_then(|conn| exists(&conn, &hash))).await
    };
    match lookup {
        Ok(Ok(true)) => {
            return (StatusCode::OK, Json(json!({"stored": false, "reason": "exists"}))).into_response()
        }
        Ok(Ok(false)) => {}
        Ok(Err(error)) => return submit_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
        Err(error) => return submit_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }

    if !matching_available(&state) {
        let (status, body) = indexing_response();
        return (status, body).into_response();
    }
    let request = MatchRequest { title: title.clone(), year: None, series: None };
    let matched = match run_match(state, request, MatchPolicy::PublicApi).await {
        Ok(Ok(diagnostic)) => public_match_response(diagnostic.selected),
        Ok(Err(error)) => return submit_error(StatusCode::BAD_REQUEST, &error),
        Err(error) => return submit_error(StatusCode::INTERNAL_SERVER_ERROR, &error),
    };
    let field = |name: &str| matched[name].as_str().map(str::to_owned);
    let row = Row {
        info_hash: hash,
        title,
        sid_start: field("sid_start"),
        sid_end: field("sid_end"),
        asid_start: field("asid_start"),
        asid_end: field("asid_end"),
        added_at: chrono::Utc::now().timestamp(),
    };
    let stored = tokio::task::spawn_blocking(move || open(&path).and_then(|conn| insert(&conn, &row))).await;
    match stored {
        Ok(Ok(stored)) => {
            let mut body = matched;
            body["stored"] = json!(stored);
            if !stored {
                // Another request stored the same infohash in the meantime.
                body["reason"] = json!("exists");
            }
            (StatusCode::OK, Json(body)).into_response()
        }
        Ok(Err(error)) => submit_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
        Err(error) => submit_error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ApiQuery {
    t: Option<String>,
    apikey: Option<String>,
    q: Option<String>,
    imdbid: Option<String>,
    season: Option<String>,
    ep: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

/// (imdb, season, episode) from "tt1:2:3" or a bare "tt1".
fn parse_sid(sid: &str) -> Option<(&str, Option<(i64, i64)>)> {
    let mut parts = sid.split(':');
    let imdb = parts.next()?;
    match (parts.next(), parts.next()) {
        (Some(season), Some(episode)) => Some((imdb, Some((season.parse().ok()?, episode.parse().ok()?)))),
        _ => Some((imdb, None)),
    }
}

fn is_series(row: &Row) -> bool {
    [&row.sid_start, &row.sid_end]
        .into_iter()
        .flatten()
        .any(|sid| matches!(parse_sid(sid), Some((_, Some(_)))))
}

/// Whether a stored range covers the requested season and episode. A row
/// without coordinates (a whole-show pack or a movie) covers every request.
fn covers(row: &Row, season: Option<i64>, episode: Option<i64>) -> bool {
    let start = row.sid_start.as_deref().and_then(parse_sid).and_then(|(_, c)| c);
    let end = row.sid_end.as_deref().and_then(parse_sid).and_then(|(_, c)| c);
    let (start, end) = match (start, end) {
        (None, None) => return true,
        (Some(s), None) => (s, (s.0, i64::MAX)),
        (None, Some(e)) => ((e.0, 1), e),
        (Some(s), Some(e)) => (s, e),
    };
    match (season, episode) {
        (None, _) => true,
        (Some(season), None) => (start.0..=end.0).contains(&season),
        (Some(season), Some(episode)) => (start..=end).contains(&(season, episode)),
    }
}

fn search(conn: &Connection, query: &ApiQuery, kind: &str) -> Result<Vec<Row>, String> {
    let limit = query.limit.unwrap_or(MAX_RESULTS).clamp(1, MAX_RESULTS);
    let offset = query.offset.unwrap_or(0);
    let imdb = query
        .imdbid
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| if id.starts_with("tt") { id.to_owned() } else { format!("tt{id}") });
    let number = |value: &Option<String>| value.as_deref().and_then(|v| v.trim().parse::<i64>().ok());
    let (season, episode) = (number(&query.season), number(&query.ep));
    let text = query.q.as_deref().map(str::trim).filter(|q| !q.is_empty());

    let map_row = |r: &rusqlite::Row<'_>| {
        Ok(Row {
            info_hash: r.get(0)?,
            title: r.get(1)?,
            sid_start: r.get(2)?,
            sid_end: r.get(3)?,
            asid_start: r.get(4)?,
            asid_end: r.get(5)?,
            added_at: r.get(6)?,
        })
    };
    const COLUMNS: &str = "info_hash,title,sid_start,sid_end,asid_start,asid_end,added_at";
    // shortcut: filters season/episode and kind in Rust over at most 5000 rows per IMDb id; move to SQL columns if one id ever holds more.
    let rows: Vec<Row> = if let Some(imdb) = &imdb {
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM torrents WHERE imdb_id=?1 ORDER BY added_at DESC LIMIT 5000"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt.query_map([imdb], map_row).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    } else if let Some(text) = text {
        let pattern = format!(
            "%{}%",
            text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
        );
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM torrents WHERE title LIKE ?1 ESCAPE '\\'
                 ORDER BY added_at DESC LIMIT 5000"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt.query_map([pattern], map_row).map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
    } else {
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM torrents WHERE imdb_id IS NOT NULL
                 ORDER BY added_at DESC LIMIT ?1 OFFSET ?2"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![limit as i64, offset as i64], map_row)
            .map_err(|e| e.to_string())?;
        return rows.collect::<Result<_, _>>().map_err(|e| e.to_string());
    };
    Ok(rows
        .into_iter()
        .filter(|row| row.sid_start.is_some() || row.sid_end.is_some())
        .filter(|row| match kind {
            "movie" => !is_series(row),
            "tvsearch" => covers(row, season, episode),
            _ => true,
        })
        .skip(offset)
        .take(limit)
        .collect())
}

fn xml(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/xml; charset=utf-8")], body).into_response()
}

fn error_xml(status: StatusCode, code: u32, description: &str) -> Response {
    xml(
        status,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"{code}\" description=\"{}\"/>",
            escape(description)
        ),
    )
}

fn caps_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<caps>\
<server title=\"MatchLab\"/>\
<limits max=\"{MAX_RESULTS}\" default=\"{MAX_RESULTS}\"/>\
<searching>\
<search available=\"yes\" supportedParams=\"q,imdbid\"/>\
<tv-search available=\"yes\" supportedParams=\"q,imdbid,season,ep\"/>\
<movie-search available=\"yes\" supportedParams=\"q,imdbid\"/>\
</searching>\
<categories>\
<category id=\"{CATEGORY_MOVIE}\" name=\"Movies\"/>\
<category id=\"{CATEGORY_TV}\" name=\"TV\"/>\
</categories></caps>"
    )
}

/// Percent-encodes everything except RFC 3986 unreserved characters.
fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn rss_xml(rows: &[Row]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\"><channel><title>MatchLab</title>",
    );
    for row in rows {
        let magnet = format!("magnet:?xt=urn:btih:{}&dn={}", row.info_hash, percent_encode(&row.title));
        let category = if is_series(row) { CATEGORY_TV } else { CATEGORY_MOVIE };
        let imdb = row.sid_start.as_deref().or(row.sid_end.as_deref()).and_then(parse_sid).map(|(id, _)| id);
        let date = chrono::DateTime::from_timestamp(row.added_at, 0).unwrap_or_default().to_rfc2822();
        out.push_str(&format!(
            "<item><title>{title}</title><guid>{hash}</guid><link>{magnet}</link>\
<pubDate>{date}</pubDate><category>{category}</category>\
<enclosure url=\"{magnet}\" length=\"0\" type=\"application/x-bittorrent\"/>\
<torznab:attr name=\"category\" value=\"{category}\"/>\
<torznab:attr name=\"infohash\" value=\"{hash}\"/>\
<torznab:attr name=\"magneturl\" value=\"{magnet}\"/>",
            title = escape(&row.title),
            hash = row.info_hash,
            magnet = escape(&magnet),
        ));
        if let Some(imdb) = imdb {
            out.push_str(&format!(
                "<torznab:attr name=\"imdb\" value=\"{}\"/>",
                escape(imdb.trim_start_matches("tt"))
            ));
        }
        out.push_str("</item>");
    }
    out.push_str("</channel></rss>");
    out
}

/// GET /torznab/api?t=caps|search|movie|tvsearch&apikey=...
pub(crate) async fn api(Query(query): Query<ApiQuery>) -> Response {
    let Some(expected) = password() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let kind = query.t.clone().unwrap_or_default();
    if kind == "caps" {
        return xml(StatusCode::OK, caps_xml());
    }
    // Torznab clients send the key only as ?apikey=, so it is accepted here.
    if !password_matches(query.apikey.as_deref(), &expected) {
        return error_xml(StatusCode::UNAUTHORIZED, 100, "Incorrect user credentials");
    }
    if !matches!(kind.as_str(), "search" | "movie" | "tvsearch") {
        return error_xml(StatusCode::BAD_REQUEST, 202, "No such function");
    }
    let path = db_path();
    let result = tokio::task::spawn_blocking(move || {
        let conn = open(&path).map_err(|e| e.to_string())?;
        search(&conn, &query, &kind)
    })
    .await;
    match result {
        Ok(Ok(rows)) => xml(StatusCode::OK, rss_xml(&rows)),
        Ok(Err(error)) => error_xml(StatusCode::INTERNAL_SERVER_ERROR, 900, &error),
        Err(error) => error_xml(StatusCode::INTERNAL_SERVER_ERROR, 900, &error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(hash: &str, start: Option<&str>, end: Option<&str>, added_at: i64) -> Row {
        Row {
            info_hash: hash.into(),
            title: format!("Title {hash}"),
            sid_start: start.map(Into::into),
            sid_end: end.map(Into::into),
            asid_start: None,
            asid_end: None,
            added_at,
        }
    }

    fn query(t: &str) -> ApiQuery {
        ApiQuery { t: Some(t.into()), ..Default::default() }
    }

    #[test]
    fn infohash_must_be_forty_hex_characters() {
        let hash = "D319DB7ADE9D866F261EBD8D688FE10D03F8FE19";
        assert_eq!(normalize_infohash(hash).as_deref(), Some(hash.to_ascii_lowercase().as_str()));
        assert_eq!(normalize_infohash(&hash[1..]), None);
        assert_eq!(normalize_infohash(&format!("{}g", &hash[1..])), None);
    }

    #[test]
    fn password_comparison_requires_exact_value() {
        assert!(password_matches(Some("secret-secret"), "secret-secret"));
        assert!(!password_matches(Some("secret-Secret"), "secret-secret"));
        assert!(!password_matches(None, "secret-secret"));
    }

    #[test]
    fn an_infohash_is_stored_only_once() {
        let conn = open(Path::new(":memory:")).unwrap();
        let first = row("a", Some("tt1"), Some("tt1"), 1);
        assert!(insert(&conn, &first).unwrap());
        assert!(exists(&conn, "a").unwrap());
        let mut second = row("a", Some("tt2"), Some("tt2"), 2);
        second.title = "Other".into();
        assert!(!insert(&conn, &second).unwrap());
        let (title, imdb): (String, String) = conn
            .query_row("SELECT title,imdb_id FROM torrents WHERE info_hash='a'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((title.as_str(), imdb.as_str()), ("Title a", "tt1"));
    }

    #[test]
    fn ranges_cover_requested_episodes() {
        let episode = row("e", Some("tt9:1:2"), Some("tt9:1:2"), 1);
        let pack = row("p", Some("tt9:1:1"), Some("tt9:2:10"), 1);
        let whole = row("w", Some("tt9"), Some("tt9"), 1);
        assert!(covers(&episode, Some(1), Some(2)));
        assert!(!covers(&episode, Some(1), Some(3)));
        assert!(covers(&pack, Some(2), Some(5)));
        assert!(covers(&pack, Some(1), None));
        assert!(!covers(&pack, Some(3), Some(1)));
        assert!(covers(&whole, Some(5), Some(5)));
    }

    #[test]
    fn search_filters_by_imdb_kind_and_episode() {
        let conn = open(Path::new(":memory:")).unwrap();
        for r in [
            row("m", Some("tt1"), Some("tt1"), 1),
            row("e1", Some("tt2:1:1"), Some("tt2:1:1"), 2),
            row("e2", Some("tt2:1:2"), Some("tt2:1:2"), 3),
            row("u", None, None, 4),
        ] {
            insert(&conn, &r).unwrap();
        }
        let hashes = |rows: Vec<Row>| rows.into_iter().map(|r| r.info_hash).collect::<Vec<_>>();

        let mut q = query("tvsearch");
        q.imdbid = Some("2".into());
        q.season = Some("1".into());
        q.ep = Some("2".into());
        assert_eq!(hashes(search(&conn, &q, "tvsearch").unwrap()), ["e2"]);

        let mut q = query("movie");
        q.imdbid = Some("tt1".into());
        assert_eq!(hashes(search(&conn, &q, "movie").unwrap()), ["m"]);

        // The RSS feed lists matched rows only, newest first.
        assert_eq!(hashes(search(&conn, &query("search"), "search").unwrap()), ["e2", "e1", "m"]);

        let mut q = query("search");
        q.q = Some("title e".into());
        assert_eq!(hashes(search(&conn, &q, "search").unwrap()), ["e2", "e1"]);
    }

    #[test]
    fn rss_escapes_titles_and_carries_torznab_attributes() {
        let mut r = row("d319db7ade9d866f261ebd8d688fe10d03f8fe19", Some("tt29611136"), Some("tt29611136"), 0);
        r.title = "A & B <2026>".into();
        let feed = rss_xml(&[r]);
        assert!(feed.contains("<title>A &amp; B &lt;2026&gt;</title>"));
        assert!(feed.contains("dn=A%20%26%20B%20%3C2026%3E"));
        assert!(feed.contains("name=\"infohash\" value=\"d319db7ade9d866f261ebd8d688fe10d03f8fe19\""));
        assert!(feed.contains("name=\"imdb\" value=\"29611136\""));
        assert!(feed.contains("name=\"category\" value=\"2000\""));
        assert!(caps_xml().contains("tv-search available=\"yes\""));
    }
}
