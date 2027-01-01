//! Titles the regex handlers misread ("Body.Cam.2020", "Open.Season.3.2010").
//! Each one is a complete title that metadata confirms. The title is hidden
//! behind a neutral word while the handlers read the rest of the name.
use crate::{parse_path_component, ParseError};
use serde_json::{Map, Value};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TitleException {
    /// Lower-case ASCII words, as `title_words` splits a release name.
    pub words: Vec<String>,
    pub year: i64,
    pub series: bool,
    /// Also trusted when only a quality tag follows, without year or episode.
    pub bare: bool,
}
type Index = HashMap<String, Vec<TitleException>>;
static ACTIVE: RwLock<Option<Arc<Index>>> = RwLock::new(None);
static REVISION: AtomicU64 = AtomicU64::new(0);
const PLACEHOLDER: &str = "Zqtitlezq";

pub fn title_exception_revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

pub fn install_title_exceptions(mut list: Vec<TitleException>) {
    list.sort_by(|a, b| (&a.words, a.year, a.series).cmp(&(&b.words, b.year, b.series)));
    let revision = if list.is_empty() {
        0
    } else {
        let mut hash = DefaultHasher::new();
        list.hash(&mut hash);
        hash.finish()
    };
    if revision == title_exception_revision() {
        return;
    }
    let mut index = Index::new();
    for item in list {
        if let Some(first) = item.words.first() {
            index.entry(first.clone()).or_default().push(item);
        }
    }
    // The longest title wins: "Open Season 3" before "Open".
    for items in index.values_mut() {
        items.sort_by_key(|item| std::cmp::Reverse(item.words.len()));
    }
    if let Ok(mut active) = ACTIVE.write() {
        *active = (!index.is_empty()).then(|| Arc::new(index));
        REVISION.store(revision, Ordering::Release);
    }
}

/// A word of a release name with the byte offsets where it starts and ends.
type Word = (String, usize, usize);
/// Apostrophes stay inside a word ("Norah's" == "norahs").
fn words_in(raw: &str, limit: usize) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    let mut word = String::new();
    let mut start = group_end(raw);
    let skipped = start;
    for (at, c) in raw[skipped..].char_indices().map(|(at, c)| (at + skipped, c)) {
        if c.is_alphanumeric() {
            if word.is_empty() {
                start = at;
            }
            word.extend(c.to_lowercase());
        } else if !matches!(c, '\'' | '’' | '`') && !word.is_empty() {
            out.push((std::mem::take(&mut word), start, at));
            if out.len() == limit {
                return out;
            }
        }
    }
    if !word.is_empty() {
        out.push((word, start, raw.len()));
    }
    out
}
/// "[SubsPlease] Title - 05": the title starts after the group.
fn group_end(raw: &str) -> usize {
    raw.strip_prefix('[').and_then(|rest| rest.find(']')).map_or(0, |at| at + 2)
}
pub fn title_words(raw: &str) -> Vec<String> {
    words_in(raw, usize::MAX).into_iter().map(|(word, ..)| word).collect()
}

fn digits(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
}
/// What ends the title part of a release name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleBoundary {
    Year(i64),
    Episode,
    Quality,
}
pub fn title_boundary(word: &str) -> Option<TitleBoundary> {
    if word.len() == 4 && let Some(year) = word.parse().ok().filter(|y| (1900..=2099).contains(y)) {
        return Some(TitleBoundary::Year(year));
    }
    if let Some(rest) = word.strip_prefix('s') {
        let (season, episode) = rest.split_once('e').unwrap_or((rest, "1"));
        if digits(season, 3) && digits(episode, 5) {
            return Some(TitleBoundary::Episode);
        }
    }
    if word.split_once('x').is_some_and(|(s, e)| digits(s, 2) && digits(e, 3)) {
        return Some(TitleBoundary::Episode);
    }
    matches!(word, "2160p" | "1080p" | "1080i" | "720p" | "576p" | "480p" | "4k" | "uhd" | "web"
        | "webdl" | "webrip" | "bluray" | "bdrip" | "brrip" | "dvdrip" | "hdtv" | "remux")
        .then_some(TitleBoundary::Quality)
}

impl TitleException {
    /// Where the title is in `raw`, when what follows agrees with metadata.
    fn place(&self, raw: &str, words: &[Word]) -> Option<(usize, usize)> {
        let count = self.words.len();
        if count == 0 || words.len() <= count
            || !self.words.iter().zip(words).all(|(own, (word, ..))| own == word) {
            return None;
        }
        let (start, end) = (words[0].1, words[count - 1].2);
        let (next, at, _) = &words[count];
        let fits = match title_boundary(next) {
            Some(TitleBoundary::Year(year)) => (year - self.year).abs() <= 1,
            Some(TitleBoundary::Episode) => self.series,
            Some(TitleBoundary::Quality) => self.bare,
            // "Title - 05", "Title - 05v2"
            None => self.series && raw[end..*at].trim() == "-"
                && digits(next.split_once('v').map_or(next.as_str(), |(number, _)| number), 4),
        };
        fits.then_some((start, end))
    }
}

/// None when the exception does not apply, or when the handlers could not
/// separate the hidden title from the rest: then the normal parse stands.
pub fn parse_with_title_exception(
    raw: &str,
    exception: &TitleException,
) -> Result<Option<Map<String, Value>>, ParseError> {
    match exception.place(raw, &words_in(raw, exception.words.len() + 1)) {
        Some(place) => parse_hidden(raw, place, false),
        None => Ok(None),
    }
}
fn show_title(value: &mut Value, title: &str) {
    match value {
        Value::String(text) => *text = text.replace(PLACEHOLDER, title),
        Value::Array(items) => items.iter_mut().for_each(|item| show_title(item, title)),
        Value::Object(fields) => fields.values_mut().for_each(|item| show_title(item, title)),
        _ => {}
    }
}
fn parse_hidden(raw: &str, (start, end): (usize, usize), translate: bool) -> Result<Option<Map<String, Value>>, ParseError> {
    let hidden = format!("{}{PLACEHOLDER}{}", &raw[..start], &raw[end..]);
    // Hiding the placeholder itself would never end.
    if hidden == raw {
        return Ok(None);
    }
    let mut parsed = parse_path_component(&hidden, translate)?;
    if parsed.get("title").and_then(Value::as_str) != Some(PLACEHOLDER) {
        return Ok(None);
    }
    // As the release writes it, like every other title.
    let title = raw[start..end].split(['.', '_', ' ']).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ");
    // Side candidates ("anime_local_part_candidate") carry the title too.
    parsed.values_mut().for_each(|value| show_title(value, &title));
    Ok(Some(parsed))
}
pub(crate) fn parse_active(raw: &str, translate: bool) -> Result<Option<Map<String, Value>>, ParseError> {
    let Some(index) = ACTIVE.read().ok().and_then(|guard| guard.clone()) else {
        return Ok(None);
    };
    let Some(items) = words_in(raw, 1).first().and_then(|(word, ..)| index.get(word)) else {
        return Ok(None);
    };
    let longest = items.first().map_or(0, |item| item.words.len());
    let words = words_in(raw, longest + 1);
    match items.iter().find_map(|item| item.place(raw, &words)) {
        Some(place) => parse_hidden(raw, place, translate),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn exception(title: &str, year: i64, series: bool, bare: bool) -> TitleException {
        TitleException { words: title_words(title), year, series, bare }
    }
    #[test]
    fn a_title_that_is_the_placeholder_is_left_alone() {
        let raw = format!("{PLACEHOLDER}.S01E01");
        assert!(parse_hidden(&raw, (0, PLACEHOLDER.len()), false).unwrap().is_none());
    }
    #[test]
    fn applies_only_where_the_words_after_the_title_agree() {
        let film = exception("Open Season 3", 2010, false, false);
        let parsed = parse_with_title_exception("Open.Season.3.2010.1080p.BluRay.x264-GRP", &film).unwrap().unwrap();
        assert_eq!(parsed["title"], "Open Season 3");
        assert_eq!(parsed["year"], 2010);
        assert_eq!(parsed["resolution"], "1080p");
        assert!(parsed.get("seasons").is_none_or(|s| s == &json!([])));
        // Season 3 of a series called "Open" keeps its normal reading.
        for raw in ["Open.Season.3.1080p.WEB.h264-GRP", "Open.Season.3.S03E01.1080p", "Open.Season.3.2016.1080p",
            "Open.Season.3", "Open.Season.3.Extras.2010", "Open.Season.2010.1080p"] {
            assert!(parse_with_title_exception(raw, &film).unwrap().is_none(), "{raw}");
        }
        let series = exception("Web Therapy", 2011, true, true);
        let parsed = parse_with_title_exception("Web.Therapy.S02E03.1080p.WEB.h264-GRP", &series).unwrap().unwrap();
        assert_eq!((&parsed["title"], &parsed["seasons"], &parsed["episodes"]),
            (&json!("Web Therapy"), &json!([2]), &json!([3])));
        assert!(!json!(parsed).to_string().contains(PLACEHOLDER));
        let parsed = parse_with_title_exception("[Group] Web Therapy - 05 [1080p].mkv", &series).unwrap().unwrap();
        assert_eq!((&parsed["title"], &parsed["episodes"]), (&json!("Web Therapy"), &json!([5])));
        assert!(parse_with_title_exception("Web.Therapy.1080p.WEB.h264-GRP", &series).unwrap().is_some());
    }
}
