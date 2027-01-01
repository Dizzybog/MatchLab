use std::borrow::Cow;
use std::cell::{Cell,RefCell};
use std::sync::{Arc,Mutex,RwLock};
use std::collections::{HashMap, HashSet, VecDeque};

use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use chrono::NaiveDate;
use fancy_regex::Regex;
use once_cell::sync::Lazy;
use pcre2::bytes::{Regex as PcreRegex, RegexBuilder as PcreRegexBuilder};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use thiserror::Error;

mod prefilter;
mod title_exception;
pub use title_exception::{install_title_exceptions, parse_with_title_exception, title_boundary,
    title_exception_revision, title_words, TitleBoundary, TitleException};

use prefilter::{Gate, Hits, Prefilter};

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("regex error: {0}")]
    Regex(String),
    #[error("data error: {0}")]
    Data(String),
}

#[derive(Debug, Clone)]
pub struct MatchInfo {
    pub raw_match: String,
    pub match_index: usize,
    /// Stable position in the bundled generated parser catalogue.
    /// Functions have no regex provenance.
    pub source_index: Option<usize>,
}

#[derive(Debug)]
pub struct ParseContext {
    pub result: Map<String, Value>,
    pub working_title: String,
    pub end_of_title: usize,
    pub matched: HashMap<String, MatchInfo>,
}

#[derive(Debug, Clone)]
struct HandlerMatch {
    match_len: usize,
    match_index: usize,
    /// Physical deletion can exclude delimiters used by the lexical match.
    removal_span: Option<(usize,usize)>,
    remove: bool,
    skip_from_title: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct HandlerTable {
    handlers: Vec<HandlerDefRaw>,
}

#[derive(Debug, Clone, Deserialize)]
struct HandlerDefRaw {
    name: String,
    kind: String,
    pattern: Option<String>,
    flags: Option<u32>,
    transform: String,
    #[serde(default)]
    function: Option<String>,
    options: HandlerOptionsRaw,
    #[serde(default)]
    learned_tv_guard: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[allow(non_snake_case)]
struct HandlerOptionsRaw {
    skipIfAlreadyFound: Option<bool>,
    skipFromTitle: Option<bool>,
    skipIfFirst: Option<bool>,
    remove: Option<bool>,
}

#[derive(Debug, Clone, Default)]
struct HandlerOptions {
    skip_if_already_found: bool,
    skip_from_title: bool,
    skip_if_first: bool,
    remove: bool,
}

impl From<HandlerOptionsRaw> for HandlerOptions {
    fn from(v: HandlerOptionsRaw) -> Self {
        Self {
            skip_if_already_found: v.skipIfAlreadyFound.unwrap_or(true),
            skip_from_title: v.skipFromTitle.unwrap_or(false),
            skip_if_first: v.skipIfFirst.unwrap_or(false),
            remove: v.remove.unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone)]
enum TransformSpec {
    None,
    Integer,
    FirstInteger,
    Boolean,
    Lowercase,
    Uppercase,
    Value(String),
    Date(Vec<String>),
    RangeFunc,
    RangeXOfYFunc,
    ArrayInteger,
    UniqConcatValue(String),
    HdrFormat,
    TransformResolution,
}

#[derive(Debug, Clone)]
enum RuntimeHandlerKind {
    Regex(PcreRegex),
    Function(String),
}

#[derive(Debug, Clone)]
struct RuntimeHandler {
    name: String,
    source_index: usize,
    kind: RuntimeHandlerKind,
    transform: TransformSpec,
    options: HandlerOptions,
    gate: Gate,
    guard: MatchGuard,
}

#[derive(Debug, Clone, Copy, Default)]
enum MatchGuard {
    #[default]
    None,
    AmbiguousMetadata,
    SitePrefix,
    UnmarkedSeason,
    AnchoredEpisode,
    LearnedTv,
}

struct ParserEngine {
    handlers: Vec<RuntimeHandler>,
    prefilter: Prefilter,
}

fn learned_tv_ambiguous(title:&str)->bool{
    static RANGES:Lazy<regex::Regex>=Lazy::new(|| regex::Regex::new(
        r"(?i)(?:s[0-9]{1,3}[ ._-]*e[0-9]{1,5}|[0-9]{1,3}x[0-9]{1,5}|season[ ._-]+[0-9]{1,3}[ ._-]+episode[ ._-]+[0-9]{1,5})[ ._-]*(?:-|to|through)[ ._-]*(?:e(?:p(?:isode)?)?[ ._-]*)?[0-9]{1,5}(?:$|[ ._-])"
    ).expect("bounded learned TV pack guard"));
    static MARKERS:Lazy<regex::Regex>=Lazy::new(|| regex::Regex::new(
        r"(?i)(?:^|[ ._-])(?:s[0-9]{1,3}[ ._-]*e[0-9]{1,5}|[0-9]{1,3}x[0-9]{1,5}|season[ ._-]+[0-9]{1,3}[ ._-]+episode[ ._-]+[0-9]{1,5})(?:$|[ ._-])"
    ).expect("bounded learned TV multiple-marker guard"));
    if title.len()>240 || RANGES.is_match(title) {return true;}
    // Patterns include the separating character on both sides. Rescan
    // the shared boundary so S02E07.S03E08 counts as two markers.
    let mut tail=title;
    let mut markers=0usize;
    for _ in 0..3 {
        let Some(m)=MARKERS.find(tail)else{break;};
        markers+=1;
        if markers>1 {return true;}
        let mut advance=m.end();
        if m.as_str().ends_with([' ','.','_','-']) {
            advance=advance.saturating_sub(1);
        }
        if advance==0||advance>=tail.len(){break;}
        tail=&tail[advance..];
    }
    false
}

#[derive(Default)]
struct CompiledRegexCache{
    entries:HashMap<(String,bool),(PcreRegex,u64)>,
    tick:u64,
}
// A single immutable compiled PCRE2 pattern can serve many candidate
// generations. Clone creates thread-local matching scratch while sharing
// compiled code. Keep this separate from the six complete replay engines:
// distinct candidates still reuse hundreds of unchanged native patterns.
static COMPILED_REGEX_CACHE:Lazy<Mutex<CompiledRegexCache>>=
    Lazy::new(||Mutex::new(CompiledRegexCache::default()));
static REGEX_CACHE_HITS:std::sync::atomic::AtomicU64=
    std::sync::atomic::AtomicU64::new(0);
static REGEX_CACHE_BUILDS:std::sync::atomic::AtomicU64=
    std::sync::atomic::AtomicU64::new(0);
fn compile_regex(pattern: &str, ignore_case: bool) -> Result<PcreRegex, ParseError> {
    let key=(pattern.to_owned(),ignore_case);
    if let Ok(mut cache)=COMPILED_REGEX_CACHE.lock(){
        cache.tick=cache.tick.wrapping_add(1);
        let now=cache.tick;
        if let Some((compiled,last_used))=cache.entries.get_mut(&key){
            *last_used=now;
            REGEX_CACHE_HITS.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
            return Ok(compiled.clone());
        }
    }
    let normalized_pattern = normalize_pattern_for_pcre2(pattern);
    let mut builder = PcreRegexBuilder::new();
    builder.utf(true);
    builder.ucp(true);
    builder.caseless(ignore_case);
    builder.jit_if_available(true);
    let compiled=builder.build(&normalized_pattern).map_err(|error| {
        ParseError::Regex(format!("Error compiling regex: {error}; pattern={pattern}"))
    })?;
    REGEX_CACHE_BUILDS.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut cache)=COMPILED_REGEX_CACHE.lock(){
        cache.tick=cache.tick.wrapping_add(1);
        let now=cache.tick;
        // Cache at most 768 patterns: enough for the bundled source handlers
        // plus a bounded number of learned variants, with no unbounded RAM.
        if !cache.entries.contains_key(&key){
            if cache.entries.len()>=768{
                if let Some(oldest)=cache.entries.iter()
                    .min_by_key(|(_,(_,seen))|*seen)
                    .map(|(key,_)|key.clone()){
                    cache.entries.remove(&oldest);
                }
            }
            cache.entries.insert(key,(compiled.clone(),now));
        }
    }
    Ok(compiled)
}

fn normalize_pattern_for_pcre2(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek().copied() == Some('u') {
            chars.next(); // consume 'u'
            let mut hex = String::with_capacity(4);
            for _ in 0..4 {
                if let Some(h) = chars.peek().copied() {
                    if h.is_ascii_hexdigit() {
                        hex.push(h);
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            if hex.len() == 4 {
                out.push_str("\\x{");
                out.push_str(&hex);
                out.push('}');
                continue;
            }
            out.push('\\');
            out.push('u');
            out.push_str(&hex);
            continue;
        }
        out.push(c);
    }
    out.replace(r"\[?\]?", r"(?:\[\]?)?")
        .replace(r"[\])?]?", r"(?:\]|\)|\?)?")
}

fn parse_quoted_arg(expr: &str, prefix: &str, suffix: &str) -> Option<String> {
    if !expr.starts_with(prefix) || !expr.ends_with(suffix) {
        return None;
    }
    let mut raw = expr[prefix.len()..expr.len() - suffix.len()]
        .trim()
        .to_owned();
    if raw.len() >= 2
        && ((raw.starts_with('\'') && raw.ends_with('\''))
            || (raw.starts_with('"') && raw.ends_with('"')))
    {
        raw = raw[1..raw.len() - 1].to_owned();
    }
    Some(raw)
}

fn parse_date_formats(expr: &str) -> Option<Vec<String>> {
    if !expr.starts_with("date(") || !expr.ends_with(')') {
        return None;
    }
    let inner = &expr[5..expr.len() - 1];
    let inner = inner.trim();
    if inner.starts_with('[') && inner.ends_with(']') {
        let inner = &inner[1..inner.len() - 1];
        let mut out = Vec::new();
        for part in inner.split(',') {
            let part = part.trim();
            let unquoted = if (part.starts_with('\'') && part.ends_with('\''))
                || (part.starts_with('"') && part.ends_with('"'))
            {
                part[1..part.len() - 1].to_owned()
            } else {
                part.to_owned()
            };
            if !unquoted.is_empty() {
                out.push(unquoted);
            }
        }
        return Some(out);
    }
    let fmt = parse_quoted_arg(expr, "date(", ")")?;
    Some(vec![fmt])
}

fn parse_transform(expr: &str) -> TransformSpec {
    let expr = expr.trim();
    match expr {
        "none" => TransformSpec::None,
        "integer" => TransformSpec::Integer,
        "first_integer" => TransformSpec::FirstInteger,
        "boolean" => TransformSpec::Boolean,
        "lowercase" => TransformSpec::Lowercase,
        "uppercase" => TransformSpec::Uppercase,
        "range_func" => TransformSpec::RangeFunc,
        "range_x_of_y_func" => TransformSpec::RangeXOfYFunc,
        "array(integer)" => TransformSpec::ArrayInteger,
        "transform_resolution" => TransformSpec::TransformResolution,
        _ => {
            if let Some(v) = parse_quoted_arg(expr, "value(", ")") {
                return TransformSpec::Value(v);
            }
            if let Some(v) = parse_quoted_arg(expr, "uniq_concat(value(", "))") {
                return TransformSpec::UniqConcatValue(v);
            }
            if let Some(v) = parse_date_formats(expr) {
                return TransformSpec::Date(v);
            }
            TransformSpec::None
        }
    }
}

// A tag-only annotation can establish metadata before the usual title
// boundary. A bracket containing prose ("The True Story") cannot.
fn standalone_metadata_tag(title:&str,start:usize,end:usize)->bool {
    let token=title[start..end].trim_matches(|c:char|c.is_whitespace()||c=='.');
    [('[',']'),('(',')'),('【','】'),('（','）')].iter().any(|(open,close)|{
        let Some(at)=title[..start].rfind(*open)else{return false;};
        let body=&title[at+open.len_utf8()..];
        let Some(len)=body.find(*close)else{return false;};
        let body=&body[..len];
        end<=at+open.len_utf8()+len
            &&body.trim_matches(|c:char|c.is_whitespace()||c=='.')
                .eq_ignore_ascii_case(token)
    })
}

fn before_release_identity(
    title:&str,at:usize,end_of_title:usize,matched:&HashMap<String,MatchInfo>,
)->Result<bool,ParseError>{
    if ["year","date","seasons","episodes"].iter().any(|key|
        matched.get(*key).is_some_and(|identity|identity.match_index>1)) {
        return Ok(at<end_of_title);
    }
    // Audio/channel/edition handlers precede coordinate handlers. Inspect
    // explicit syntax without publishing new coordinates or numbering.
    if EXPLICIT_EPISODE_RE.find(title)
        .map_err(|error|ParseError::Regex(error.to_string()))?
        .is_some_and(|marker|at<marker.start()) {
        return Ok(true);
    }
    Ok(DASH_ANIME_EPISODE_RE.captures(title)
        .map_err(|error|ParseError::Regex(error.to_string()))?
        .and_then(|caps|caps.get(1).map(|prefix|at<prefix.end()))
        .unwrap_or(false))
}

fn ambiguous_metadata_word(handler:&RuntimeHandler,text:&str)->bool {
    let word=text.trim_matches(|c:char|c.is_whitespace()||c=='.');
    match handler.name.as_str() {
        "network"=>word.eq_ignore_ascii_case("nick"),
        "audio"=>word.eq_ignore_ascii_case("true"),
        "edition"=>word.eq_ignore_ascii_case("diamond"),
        "channels"=>word.eq_ignore_ascii_case("mono"),
        "languages"=>["mara","mar","pol","se","russian"].iter()
            .any(|candidate|word.eq_ignore_ascii_case(candidate)),
        _=>false,
    }
}

impl ParserEngine {
    fn from_json(json_text: &str) -> Result<Self, ParseError> {
        let table: HandlerTable =
            serde_json::from_str(json_text).map_err(|e| ParseError::Data(e.to_string()))?;
        let mut handlers = Vec::with_capacity(table.handlers.len());
        let mut gate_specs = Vec::with_capacity(table.handlers.len());
        for (source_index,mut raw) in table.handlers.into_iter().enumerate() {
            // Keep the generated upstream snapshot intact; these are deliberate
            // parser corrections applied before compiling both regexes and gates.
            let guard = if raw.learned_tv_guard { MatchGuard::LearnedTv } else {
                match (raw.name.as_str(), raw.pattern.as_deref()) {
                ("hdr", _) | ("bit_depth", Some(r"\bhdr10\b")) => MatchGuard::AmbiguousMetadata,
                ("dubbed", Some(r"\bdual\b(?![ .-]*sub)")) => MatchGuard::AmbiguousMetadata,
                ("site", Some(pattern)) if pattern.contains("com|org|net") => {
                    MatchGuard::SitePrefix
                }
                ("seasons", Some(r"\b(\d{2})[ ._]\d{2}(?:.F)?\.\w{2,4}$")) => {
                    MatchGuard::UnmarkedSeason
                }
                // The upstream catch-all E123 handler can also match the
                // trailing "e100" in The100 or a hash like RE301085.
                // Require a token boundary, except after an Sxx season marker.
                ("episodes", Some(r"E(\d+)\b")) => MatchGuard::AnchoredEpisode,
                _ => MatchGuard::None,
                }
            };
            let is_hdr_format =
                raw.name == "hdr" && raw.pattern.as_deref() == Some(r"\bHDR(?:10)?\b");
            if is_hdr_format {
                raw.pattern = Some(r"\b(?:HDR(?:10)?|HLG)\b".to_owned());
            }
            match (raw.name.as_str(),raw.pattern.as_deref()) {
                ("edition",Some(r"\b\.Diamond\.\b"))=>{
                    // Earlier year removal can leave a doubled dot before
                    // this tag. Match the word without consuming separators.
                    raw.pattern=Some(r"(?<=\.)Diamond(?=\.)".into());
                }
                ("audio",Some(r"\b(True[ .-]?HD|\.True\.)\b"))=>{
                    raw.pattern=Some(r"\bTrue[ .-]?HD\b|(?<=\.)True(?=\.)".into());
                }
                ("bit_depth",Some(r"(?:8|10|12)[-\.]?(?=bit\b)")) => {
                    // Capture only the number, retaining the native $1bit
                    // conversion for both singular and plural release tags.
                    raw.pattern=Some(r"(8|10|12)[-\.]?(?=bits?\b)".into());
                }
                ("channels",Some(r"(?:\b|(?<=MA))7[\.\- ]1(.?ch(annel)?)?\b")) => {
                    raw.pattern=Some(r"(?:\b|(?<=MA)|(?<=TrueHD))7[\.\- ]1(.?ch(annel)?)?\b".into());
                }
                ("audio",Some(r"\bDTS(?!(.?HD.?Ma(ster)?|.X)).?(HD.?HR|HD)?\b")) => {
                    // A group named HDMasterTeam after DTS- is not a
                    // complete DTS-HD MA marker. Keep the group separator.
                    raw.pattern=Some(r"\bDTS(?!(.?HD.?Ma(ster)?|.X)(?:\b|[0-9]))(?:.?(HD.?HR|HD))?\b".into());
                }
                _=>{},
            }
            let options: HandlerOptions = raw.options.into();
            let transform = if is_hdr_format {
                TransformSpec::HdrFormat
            } else {
                parse_transform(&raw.transform)
            };
            let kind = match raw.kind.as_str() {
                "regex" => {
                    let pat = raw
                        .pattern
                        .ok_or_else(|| ParseError::Data("missing pattern".to_owned()))?;
                    let ignore_case = (raw.flags.unwrap_or(0) & 2) != 0;
                    let normalized = normalize_pattern_for_pcre2(&pat);
                    gate_specs.push(prefilter::derive(&normalized));
                    RuntimeHandlerKind::Regex(compile_regex(&pat, ignore_case)?)
                }
                _ => {
                    let function = raw.function.unwrap_or_default();
                    gate_specs.push(Vec::new());
                    RuntimeHandlerKind::Function(function)
                }
            };
            handlers.push(RuntimeHandler {
                name: raw.name,
                source_index,
                kind,
                transform,
                options,
                gate: Gate::default(),
                guard,
            });
        }
        let (prefilter, gates) = Prefilter::build(&gate_specs);
        for (handler, gate) in handlers.iter_mut().zip(gates) {
            handler.gate = gate;
        }
        Ok(Self {
            handlers,
            prefilter,
        })
    }

    fn parse(
        &self,
        raw_title: &str,
        translate_languages: bool,
    ) -> Result<Map<String, Value>, ParseError> {
        Ok(self.parse_context(raw_title, translate_languages)?.result)
    }

    fn parse_context(
        &self,
        raw_title: &str,
        translate_languages: bool,
    ) -> Result<ParseContext, ParseError> {
        self.parse_context_impl::<true>(raw_title, translate_languages)
    }

    fn parse_context_impl<const PREFILTER: bool>(
        &self,
        raw_title: &str,
        translate_languages: bool,
    ) -> Result<ParseContext, ParseError> {
        let mut title = normalize_underscores(raw_title);
        let mut result = Map::new();
        let mut matched: HashMap<String, MatchInfo> = HashMap::new();
        let mut end_of_title = title.len();
        let mut hits = Hits::default();
        if PREFILTER {
            self.prefilter.scan(&title, &mut hits);
        }

        for handler in &self.handlers {
            if PREFILTER && !handler.gate.hit(&hits) {
                continue;
            }
            let maybe_match = match &handler.kind {
                RuntimeHandlerKind::Regex(re) => self.apply_regex_handler(
                    handler,
                    re,
                    &title,
                    end_of_title,
                    &mut result,
                    &mut matched,
                )?,
                RuntimeHandlerKind::Function(func_name) => self.apply_function_handler(
                    handler,
                    func_name,
                    &title,
                    &mut result,
                    &mut matched,
                )?,
            };

            let Some(match_result) = maybe_match else {
                continue;
            };

            let (removal_index,removal_len)=match_result.removal_span
                .unwrap_or((match_result.match_index,match_result.match_len));
            if match_result.remove {
                let start = removal_index.min(title.len());
                let end = (removal_index + removal_len).min(title.len());
                if start <= end && title.is_char_boundary(start) && title.is_char_boundary(end) {
                    let previous_len=title.len();
                    title.replace_range(start..end, "");
                    // Removing an entire prefix or suffix cannot create a
                    // *new* literal match in the remaining text. Keeping
                    // already-set gates is conservative (false positives are
                    // checked by PCRE2), while rescanning an interior deletion
                    // is essential: newly adjacent words may form a literal.
                    if PREFILTER && start>0 && end<previous_len {
                        self.prefilter.scan(&title, &mut hits);
                    }
                }
            }
            if !match_result.skip_from_title
                && match_result.match_index > 1
                && match_result.match_index < end_of_title
            {
                end_of_title = match_result.match_index;
            }
            if match_result.remove
                && match_result.skip_from_title
                && match_result.match_index < end_of_title
            {
                end_of_title = end_of_title.saturating_sub(removal_len);
            }
        }

        result
            .entry("episodes".to_owned())
            .or_insert_with(|| json!([]));
        result
            .entry("seasons".to_owned())
            .or_insert_with(|| json!([]));
        result
            .entry("languages".to_owned())
            .or_insert_with(|| json!([]));

        post_process_result(raw_title, &mut result)?;

        if translate_languages && let Some(Value::Array(langs)) = result.get_mut("languages") {
            let mut translated = Vec::with_capacity(langs.len());
            for lang in langs.iter().filter_map(|v| v.as_str()) {
                if let Some(name) = LANGUAGES_TRANSLATION_TABLE.get(lang) {
                    translated.push(Value::String((*name).to_owned()));
                }
            }
            *langs = translated;
        }

        let end_of_title = end_of_title.min(title.len());
        let title_slice = if title.is_char_boundary(end_of_title) {
            &title[..end_of_title]
        } else {
            &title
        };
        result.insert("title".to_owned(), Value::String(clean_title(title_slice)));
        Ok(ParseContext {
            result,
            working_title: title,
            end_of_title,
            matched,
        })
    }

    fn apply_regex_handler(
        &self,
        handler: &RuntimeHandler,
        regex: &PcreRegex,
        title: &str,
        end_of_title: usize,
        result: &mut Map<String, Value>,
        matched: &mut HashMap<String, MatchInfo>,
    ) -> Result<Option<HandlerMatch>, ParseError> {
        if result.contains_key(&handler.name) && handler.options.skip_if_already_found {
            return Ok(None);
        }

        // PCRE2 pools match data for is_match; captures allocates its capture
        // vector, so only run it for the small set of handlers that match.
        if !regex
            .is_match(title.as_bytes())
            .map_err(|e| ParseError::Regex(e.to_string()))?
        {
            return Ok(None);
        }
        let contextual=matches!(handler.name.as_str(),"network"|"languages")||match &handler.transform {
            TransformSpec::UniqConcatValue(value)=>match handler.name.as_str(){
                "audio"=>value=="TrueHD",
                "channels"=>value=="mono",
                _=>false,
            },
            TransformSpec::Value(value)=>handler.name=="edition"&&value=="Diamond Edition",
            _=>false,
        };
        let captures=if contextual {
            // A rejected title word must not hide a later genuine source
            // tag, e.g. Runs.Through.It.1992.iT.WEB-DL. Search the bounded
            // ambiguous metadata families as well; other handlers retain
            // their original first-capture behavior.
            let mut eligible=None;
            for candidate in regex.captures_iter(title.as_bytes()) {
                let candidate=candidate.map_err(|e|ParseError::Regex(e.to_string()))?;
                let Some(found)=candidate.get(0)else{continue;};
                let text=&title[found.start()..found.end()];
                if handler.name=="languages"
                    &&let Some(content)=release_without_leading_site_banners(title) {
                    let banners=&title[..title.len()-content.len()];
                    if BANNER_DOMAIN_RE.find_iter(banners).any(|domain|
                        domain.start()<=found.start()&&found.end()<=domain.end()) {
                        continue;
                    }
                }
                if ambiguous_metadata_word(handler,text) {
                    let previous=title[..found.start()]
                        .trim_end_matches(|c:char|!c.is_alphanumeric())
                        .rsplit(|c:char|!c.is_alphanumeric()).next().unwrap_or("");
                    let title_phrase=found.start()<end_of_title
                        &&((text.eq_ignore_ascii_case("russian")
                        &&previous.eq_ignore_ascii_case("in"))
                        ||(text.eq_ignore_ascii_case("mar")
                            &&previous.eq_ignore_ascii_case("del")));
                    if (title_phrase||before_release_identity(
                        title,found.start(),end_of_title,matched)?)
                        &&!standalone_metadata_tag(title,found.start(),found.end()) {
                        continue;
                    }
                }
                if handler.name!="network" {
                    eligible=Some(candidate);
                    break;
                }
                let title_word_it=text.eq_ignore_ascii_case("it")&&found.start()<end_of_title;
                // Season/episode removal may have moved a valid source tag
                // left of the date's saved offset; an earlier title boundary
                // still establishes that the tag is release metadata.
                let before_date=matched.get("date")
                    .is_some_and(|date|found.start()<date.match_index.min(end_of_title));
                if title_word_it||before_date {
                    let prefix=&title[..found.start()];
                    let bracketed=[('[',']'),('(',')'),('【','】'),('（','）')]
                        .iter().any(|(open,close)|
                            prefix.rfind(*open)
                                .is_some_and(|start|!prefix[start..].contains(*close))
                                &&title[found.end()..].trim_start().starts_with(*close));
                    if !bracketed{continue;}
                }
                eligible=Some(candidate);
                break;
            }
            eligible
        }else{
            regex.captures(title.as_bytes())
                .map_err(|e|ParseError::Regex(e.to_string()))?
        };
        let Some(captures) = captures else {
            return Ok(None);
        };
        let Some(m0) = captures.get(0) else {
            return Ok(None);
        };
        // PCRE2 UTF mode returns offsets on UTF-8 boundaries. Borrow captures;
        // only episode/group context needs to retain an owned match.
        let raw_match = &title[m0.start()..m0.end()];
        // Removing a terminal production year can make the last word of
        // a hyphenated title look like a trailing release group. Genuine
        // groups after the year or technical boundary remain eligible.
        if handler.name=="group"&&matched.get("year").is_some_and(|year|
                year.match_index>1&&m0.start()<year.match_index.min(end_of_title))
            &&raw_match.starts_with('-')
            &&!raw_match.contains(['[',']'])
            &&title[m0.end()..].trim().is_empty() {
            return Ok(None);
        }
        // A terminal .ts is a transport-stream extension, not a low-quality
        // TeleSync marker. The early trash/quality handlers run before the
        // extension handler, so both must leave this suffix untouched.
        // The same regex can consume HD.ts as one apparent HDTS marker;
        // leave HD available for the later HDTV handler in that case.
        if matches!(handler.name.as_str(),"quality"|"trash")
            && ((raw_match.eq_ignore_ascii_case("ts")&&title[..m0.start()].ends_with('.'))
                ||raw_match.as_bytes().get(raw_match.len().saturating_sub(3)..)
                    .is_some_and(|suffix|suffix.eq_ignore_ascii_case(b".ts")))
            && title[m0.end()..].trim().is_empty()
        {
            return Ok(None);
        }
        // Mixed-case Opus is valid audio release metadata only after the
        // already recognized title/technical boundary. A film or series
        // literally named "Opus" must not turn into an audio-only release.
        if handler.name=="audio"
            && raw_match.eq_ignore_ascii_case("opus")
            && m0.start() < end_of_title {
            return Ok(None);
        }
        let clean_match = captures
            .get(1)
            .map(|m| &title[m.start()..m.end()])
            .unwrap_or(raw_match);

        if handler.name == "year" {
            if is_numeric_title(title.get(..end_of_title).unwrap_or(title)) {
                return Ok(None);
            }
            // Keep legacy attached title/year forms, but digits inside a
            // separately marked -[TEAM1980] / -[TEAM_1980] release group
            // are not production-year evidence. Numeric-only year brackets
            // and unrelated brackets without the group prefix stay eligible.
            let (year_start,year_end)=captures.get(1)
                .map(|m|(m.start(),m.end())).unwrap_or((m0.start(),m0.end()));
            let prefix=&title[..year_start];
            let named_group=prefix.rfind('[').is_some_and(|open|{
                if !title[..open].trim_end().ends_with('-')
                    ||prefix[open..].contains(']') {
                    return false;
                }
                let Some(close)=title[open+1..].find(']')
                    .map(|offset|open+1+offset)else{return false;};
                let body=&title[open+1..close];
                year_end<=close&&!body.contains('[')
                    &&body.bytes().any(|byte|byte.is_ascii_alphabetic())
            });
            if named_group {
                return Ok(None);
            }
        }

        match handler.guard {
            MatchGuard::AmbiguousMetadata => {
                let bracketed = title[..m0.start()]
                    .rfind('[')
                    .is_some_and(|open| !title[open..m0.start()].contains(']'));
                if !bracketed {
                    let has_identity = ["year", "seasons", "episodes"]
                        .iter()
                        .any(|key| matched.contains_key(*key));
                    let episode_marker = if has_identity {
                        None
                    } else {
                        EXPLICIT_EPISODE_RE
                            .find(title)
                            .map_err(|e| ParseError::Regex(e.to_string()))?
                    };
                    let before_identity = (has_identity && m0.start() < end_of_title)
                        || episode_marker.is_some_and(|m| m0.start() < m.start());
                    let has_technical = ["resolution", "quality", "codec"]
                        .iter()
                        .any(|key| matched.contains_key(*key));
                    if before_identity
                        || (!has_identity && !has_technical && episode_marker.is_none())
                    {
                        return Ok(None);
                    }
                }
            }
            MatchGuard::SitePrefix => {
                let explicit_www = raw_match
                    .get(..3)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www"));
                let standalone_domain = !matched.contains_key("year") && raw_match == title.trim();
                let prefix=&title[..m0.start()];
                let bracketed=[('[',']'),('【','】')].iter().any(|(open,close)|
                    prefix.rfind(*open).is_some_and(|start|!prefix[start..].contains(*close))
                        &&title[m0.end()..].starts_with(*close));
                let separated=prefix.trim_end().ends_with(" -")
                    ||prefix.ends_with(".-.")||prefix.ends_with("_-_");
                if !explicit_www
                    && !standalone_domain
                    && (m0.start() == 0 || raw_match.contains(char::is_whitespace)
                        ||(m0.start()<end_of_title&&!bracketed&&!separated))
                {
                    return Ok(None);
                }
            }
            MatchGuard::LearnedTv => {
                // The original parser handles ranges and season packs first.
                // Never let a learned single-coordinate grammar silently
                // reinterpret a range or several conflicting markers.
                if learned_tv_ambiguous(title) {
                    return Ok(None);
                }
            }
            MatchGuard::UnmarkedSeason => {
                if EXPLICIT_EPISODE_RE
                    .is_match(title)
                    .map_err(|e| ParseError::Regex(e.to_string()))?
                {
                    return Ok(None);
                }
            }
            MatchGuard::AnchoredEpisode => {
                // E01 and S01E01 are valid coordinates. The100, RE301085
                // and 3E121247 are *not* episode tokens: their E is embedded
                // inside an unrelated alphanumeric word/release code.
                let prefix=&title[..m0.start()];
                if prefix.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric){
                    let token=prefix.rsplit(|c:char|!c.is_ascii_alphanumeric())
                        .next().unwrap_or_default();
                    let digits=token.strip_prefix('s').or_else(||token.strip_prefix('S'));
                    if !digits.is_some_and(|d|!d.is_empty()&&d.len()<=3
                        &&d.bytes().all(|b|b.is_ascii_digit())){
                        return Ok(None);
                    }
                }
            }
            MatchGuard::None => {}
        }
        if handler.name == "episodes" && !raw_match.chars().any(char::is_alphabetic) {
            let prefix = title[..m0.start()].trim_end_matches(|c: char| !c.is_alphanumeric());
            if prefix
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .is_some_and(|word| {
                    word.eq_ignore_ascii_case("movie") || word.eq_ignore_ascii_case("film")
                })
            {
                return Ok(None);
            }
        }
        let existing = result.get(&handler.name);
        let transformed = transform_value(&handler.transform, clean_match, existing)?;
        let Some(mut transformed) = transformed else {
            return Ok(None);
        };
        if let Value::String(s) = &mut transformed {
            *s = s.trim().to_owned();
        }

        let mut is_before_title = false;
        if title.starts_with('[')
            && let Some(caps) = BEFORE_TITLE_MATCH_REGEX
                .captures(title)
                .map_err(|e| ParseError::Regex(e.to_string()))?
            && let Some(g1) = caps.get(1)
        {
            is_before_title = g1.as_str().contains(raw_match);
        }

        let mut has_other_match = false;
        let mut all_before_others = true;
        for (key, info) in matched.iter() {
            if key == &handler.name {
                continue;
            }
            has_other_match = true;
            if m0.start() >= info.match_index {
                all_before_others = false;
                break;
            }
        }
        // 3D HOU is an explicit stereoscopic layout, including releases
        // without a production year. A bare title word "3D" keeps the
        // upstream first-token ambiguity guard.
        let explicit_3d_layout=handler.name=="3d"&&raw_match.eq_ignore_ascii_case("3d")
            &&title[m0.end()..].trim_start_matches([' ','.','_','-'])
                .split(|c:char|!c.is_alphanumeric()).next()
                .is_some_and(|word|word.eq_ignore_ascii_case("hou"))
            &&["quality","resolution"].iter().any(|field|matched.contains_key(*field));
        let is_skip_if_first = handler.options.skip_if_first&&has_other_match
            &&all_before_others&&!explicit_3d_layout;

        if is_skip_if_first {
            return Ok(None);
        }

        matched
            .entry(handler.name.clone())
            .or_insert_with(|| MatchInfo {
                raw_match: if matches!(handler.name.as_str(),"episodes"|"group")
                    ||CAPTURE_ALL_MATCHES.with(Cell::get){
                    raw_match.to_owned()
                }else{String::new()},
                match_index: m0.start(),
                source_index: Some(handler.source_index),
            });
        result.insert(handler.name.clone(), transformed);
        // Date grammars consume surrounding delimiters to validate token
        // boundaries. Removing those delimiters can join Show + HDTV and
        // hide the following metadata from later word-boundary handlers.
        let removal=if handler.name=="date"&&handler.options.remove {
            captures.get(1).map(|date|(date.start(),date.end()-date.start()))
        }else{None};
        Ok(Some(HandlerMatch {
            match_len:raw_match.len(),
            match_index:m0.start(),
            removal_span:removal,
            remove: handler.options.remove,
            skip_from_title: is_before_title || handler.options.skip_from_title,
        }))
    }

    fn apply_function_handler(
        &self,
        _handler: &RuntimeHandler,
        function_name: &str,
        title: &str,
        result: &mut Map<String, Value>,
        matched: &mut HashMap<String, MatchInfo>,
    ) -> Result<Option<HandlerMatch>, ParseError> {
        match function_name {
            "is_adult_content" => {
                let already_adult = result
                    .get("adult")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if already_adult {
                    return Ok(None);
                }
                let is_adult = if title.is_ascii() {
                    ADULT_KEYWORDS.is_match(title)
                } else {
                    ADULT_KEYWORDS.is_match(&title.to_lowercase())
                };
                if is_adult {
                    result.insert("adult".to_owned(), Value::Bool(true));
                }
                Ok(None)
            }
            "handle_bit_depth" => {
                if let Some(Value::String(s)) = result.get_mut("bit_depth") {
                    *s = s.replace([' ', '-'], "");
                }
                Ok(None)
            }
            "handle_space_in_codec" => {
                if let Some(Value::String(s)) = result.get_mut("codec") {
                    *s = s.replace([' ', '.', '-'], "");
                }
                Ok(None)
            }
            "handle_volumes" => {
                let start_index = matched.get("year").map(|m| m.match_index).unwrap_or(0);
                let slice = title.get(start_index..).unwrap_or(title);
                if let Some(caps) = HANDLE_VOLUMES_RE
                    .captures(slice)
                    .map_err(|e| ParseError::Regex(e.to_string()))?
                    && let Some(m0) = caps.get(0)
                {
                    let v = caps
                        .get(1)
                        .and_then(|m| m.as_str().parse::<i64>().ok())
                        .unwrap_or(0);
                    matched.insert(
                        "volumes".to_owned(),
                        MatchInfo {
                            raw_match: m0.as_str().to_owned(),
                            match_index: start_index + m0.start(),
                            source_index: None,
                        },
                    );
                    result.insert(
                        "volumes".to_owned(),
                        Value::Array(vec![Value::Number(v.into())]),
                    );
                    return Ok(Some(HandlerMatch {
                        match_len: m0.end() - m0.start(),
                        match_index: start_index + m0.start(),
                        removal_span:None,
                        remove: true,
                        skip_from_title: false,
                    }));
                }
                Ok(None)
            }
            "handle_episodes" => {
                if result.contains_key("episodes") {
                    return Ok(None);
                }

                let mut start_indexes = Vec::new();
                if let Some(m) = matched.get("year")
                    && m.match_index != 0
                {
                    start_indexes.push(m.match_index);
                }
                if let Some(m) = matched.get("seasons")
                    && m.match_index != 0
                {
                    start_indexes.push(m.match_index);
                }
                let mut end_indexes = Vec::new();
                for key in ["resolution", "quality", "codec", "audio", "container"] {
                    if let Some(m) = matched.get(key)
                        && m.match_index != 0
                    {
                        end_indexes.push(m.match_index);
                    }
                }
                let start_index = start_indexes.into_iter().min().unwrap_or(0);
                let end_index = end_indexes
                    .into_iter()
                    .chain(std::iter::once(title.len()))
                    .min()
                    .unwrap_or(title.len());
                let beginning_title = title.get(..end_index).unwrap_or(title);
                if is_numeric_title(beginning_title) {
                    return Ok(None);
                }
                let middle_title = title.get(start_index..end_index).unwrap_or(beginning_title);

                let beginning_caps = HANDLE_EPISODES_BEGINNING_RE
                    .captures(beginning_title)
                    .map_err(|e| ParseError::Regex(e.to_string()))?;
                let (caps, from_beginning) = if let Some(c) = beginning_caps {
                    (c, true)
                } else if let Some(c) = HANDLE_EPISODES_MIDDLE_RE
                    .captures(middle_title)
                    .map_err(|e| ParseError::Regex(e.to_string()))?
                {
                    (c, false)
                } else {
                    return Ok(None);
                };

                if let Some(g1) = caps.get(1) {
                    let m0 = caps.get(0);
                    if from_beginning && let Some(m0) = m0 {
                        let match_start = m0.start();
                        let prefix = if match_start <= beginning_title.len() {
                            &beginning_title[..match_start]
                        } else {
                            beginning_title
                        };
                        let prefix_norm = prefix
                            .trim_end_matches(|c: char| !c.is_alphanumeric())
                            .to_lowercase();
                        if prefix_norm.ends_with("movie") || prefix_norm.ends_with("film") {
                            return Ok(None);
                        }
                    }

                    let episode_numbers: Vec<Value> = DIGITS_RE
                        .find_iter(g1.as_str())
                        .filter_map(Result::ok)
                        .filter_map(|m| m.as_str().parse::<i64>().ok())
                        .filter(|n| !matches!(n, 480 | 720 | 1080))
                        .map(|n| Value::Number(n.into()))
                        .collect();
                    if !episode_numbers.is_empty() {
                        result.insert("episodes".to_owned(), Value::Array(episode_numbers));
                        if let Some(m0) = m0 {
                            let idx = title.find(m0.as_str()).unwrap_or(0);
                            return Ok(Some(HandlerMatch {
                                match_len: m0.end() - m0.start(),
                                match_index: idx,
                                removal_span:None,
                                remove: false,
                                skip_from_title: false,
                            }));
                        }
                    }
                }
                Ok(None)
            }
            "handle_anime_eps" => {
                if !ANIME_SPECIAL_RE
                    .is_match(title)
                    .map_err(|e| ParseError::Regex(e.to_string()))?
                {
                    return Ok(None);
                }
                if result.contains_key("episodes") {
                    return Ok(None);
                }
                if let Some(m) = ANIME_EP_RE
                    .find(title)
                    .map_err(|e| ParseError::Regex(e.to_string()))?
                    && let Ok(n) = m.as_str().parse::<i64>()
                {
                    // A film collection ordinal belongs to the full movie
                    // name, not to the parent anime's episode numbering.
                    let prefix=title[..m.start()]
                        .trim_end_matches(|c:char|!c.is_alphanumeric());
                    if prefix.rsplit(|c:char|!c.is_alphanumeric()).next()
                        .is_some_and(|word|word.eq_ignore_ascii_case("movie")
                            ||word.eq_ignore_ascii_case("film")) {
                        return Ok(None);
                    }
                    result.insert(
                        "episodes".to_owned(),
                        Value::Array(vec![Value::Number(n.into())]),
                    );
                    return Ok(Some(HandlerMatch {
                        match_len: m.end() - m.start(),
                        match_index: m.start(),
                        removal_span:None,
                        remove: false,
                        skip_from_title: false,
                    }));
                }
                Ok(None)
            }
            "infer_language_based_on_naming" => {
                let has_pt_or_es = result
                    .get("languages")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|lang| lang == "pt" || lang == "es")
                    })
                    .unwrap_or(false);
                if !has_pt_or_es {
                    let mut should_add = false;
                    if let Some(ep_match) = matched.get("episodes") {
                        should_add = INFER_PT_EP_RE
                            .is_match(&ep_match.raw_match)
                            .map_err(|e| ParseError::Regex(e.to_string()))?;
                    }
                    if !should_add {
                        should_add = INFER_PT_TITLE_RE
                            .is_match(title)
                            .map_err(|e| ParseError::Regex(e.to_string()))?;
                    }
                    if should_add {
                        let mut langs: Vec<Value> = result
                            .get("languages")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        langs.push(Value::String("pt".to_owned()));
                        result.insert("languages".to_owned(), Value::Array(langs));
                    }
                }
                Ok(None)
            }
            "handle_group" => {
                if let Some(group_match) = matched.get("group")
                    && group_match.raw_match.starts_with('[')
                    && group_match.raw_match.ends_with(']')
                {
                    let end_index = group_match.match_index + group_match.raw_match.len();
                    let overlap = matched
                        .iter()
                        .any(|(k, m)| k != "group" && m.match_index < end_index);
                    if overlap {
                        result.remove("group");
                    }
                }
                Ok(None)
            }
            "handle_group_exclusion" => {
                let remove = matches!(
                    result.get("group").and_then(Value::as_str),
                    Some("-") | Some("")
                );
                if remove {
                    result.remove("group");
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

fn transform_value(
    spec: &TransformSpec,
    input: &str,
    existing: Option<&Value>,
) -> Result<Option<Value>, ParseError> {
    let v = match spec {
        TransformSpec::None => Some(Value::String(input.to_owned())),
        TransformSpec::Integer => integer_transform(input).map(|n| Value::Number(n.into())),
        TransformSpec::FirstInteger => {
            first_integer_transform(input).map(|n| Value::Number(n.into()))
        }
        TransformSpec::Boolean => Some(Value::Bool(true)),
        TransformSpec::Lowercase => Some(Value::String(input.to_lowercase())),
        TransformSpec::Uppercase => Some(Value::String(input.to_uppercase())),
        TransformSpec::Value(val) => {
            if val.contains("$1") {
                Some(Value::String(val.replace("$1", input)))
            } else {
                Some(Value::String(val.clone()))
            }
        }
        TransformSpec::RangeFunc => expand_number_range(input).map(|numbers| json!(numbers)),
        TransformSpec::RangeXOfYFunc => range_x_of_y_func(input).map(Value::Array),
        TransformSpec::ArrayInteger => {
            let item = integer_transform(input)
                .map(|n| Value::Number(n.into()))
                .unwrap_or(Value::Null);
            Some(Value::Array(vec![item]))
        }
        TransformSpec::UniqConcatValue(_) | TransformSpec::HdrFormat => {
            let v = match spec {
                TransformSpec::UniqConcatValue(value) => value.as_str(),
                _ if input.eq_ignore_ascii_case("HDR10") => "HDR10",
                _ if input.eq_ignore_ascii_case("HLG") => "HLG",
                _ => "HDR",
            };
            let mut existing_vec = existing
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let exists = existing_vec.iter().any(|e| e.as_str() == Some(v));
            if !exists {
                existing_vec.push(Value::String(v.to_owned()));
            }
            Some(Value::Array(existing_vec))
        }
        TransformSpec::TransformResolution => Some(Value::String(transform_resolution(input))),
        TransformSpec::Date(formats) => parse_date_with_formats(input, formats).map(Value::String),
    };
    Ok(v)
}

fn integer_transform(input: &str) -> Option<i64> {
    let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i64>().ok()
}

fn first_integer_transform(input: &str) -> Option<i64> {
    DIGITS_RE
        .find(input)
        .ok()
        .flatten()
        .and_then(|m| m.as_str().parse::<i64>().ok())
}

const MAX_EXPANDED_RANGE_ITEMS: i64 = 10_000;

fn is_numeric_title(title: &str) -> bool {
    let bare = title.trim_matches(|c: char| c.is_whitespace() || c == '.');
    // Keep a standalone four-digit identity; a leading zero is episode evidence.
    bare.len() == 4 && !bare.starts_with('0') && bare.bytes().all(|byte| byte.is_ascii_digit())
}

/// Expand marked numeric ranges and preserve explicit lists, with a bounded result.
pub fn expand_number_range(input: &str) -> Option<Vec<i64>> {
    let mut matches = DIGITS_RE.find_iter(input);
    let first = matches.next()?.ok()?;
    let mut previous = first.as_str().parse::<i64>().ok()?;
    let mut previous_end = first.end();
    let mut numbers = vec![previous];
    let mut unmarked_list = false;
    for next in matches {
        let next = next.ok()?;
        let number = next.as_str().parse::<i64>().ok()?;
        let separator = &input[previous_end..next.start()];
        let is_range = separator.contains(['-', '~', ':', 'à'])
            || separator.split(|c: char| !c.is_alphabetic()).any(|word| {
                ["a", "ao", "to"]
                    .iter()
                    .any(|marker| word.eq_ignore_ascii_case(marker))
            });
        if is_range {
            let length = number.checked_sub(previous)?;
            if length <= 0 || length > MAX_EXPANDED_RANGE_ITEMS - numbers.len() as i64 {
                return None;
            }
            numbers.extend(previous + 1..=number);
        } else {
            let is_list = separator.contains(['&', '+', ',', '/'])
                || ["s", "e", "ep", "x", "х", "and"].iter().any(|marker| {
                    separator
                        .trim_matches([' ', '.'])
                        .eq_ignore_ascii_case(marker)
                });
            let unmarked = separator.chars().all(|c| c.is_whitespace() || c == '.');
            if (!is_list && !unmarked) || numbers.len() >= MAX_EXPANDED_RANGE_ITEMS as usize {
                return None;
            }
            unmarked_list |= unmarked;
            numbers.push(number);
        }
        previous = number;
        previous_end = next.end();
    }
    // Two unmarked numbers can be a season/episode pair ("Season 11 01").
    // Preserve only unambiguous contiguous lists with at least three entries.
    if unmarked_list
        && (numbers.len() < 3
            || !numbers
                .windows(2)
                .all(|pair| pair[0].checked_add(1) == Some(pair[1])))
    {
        return None;
    }
    if numbers.len() > 1 {
        let mut seen = HashSet::with_capacity(numbers.len());
        numbers.retain(|n| seen.insert(*n));
    }
    Some(numbers)
}

fn site_tld_lang_code(tld: &str) -> Option<&'static str> {
    match tld {
        "nl" => Some("nl"),
        "fi" => Some("fi"),
        "se" => Some("sv"),
        "tel" => Some("te"),
        _ => None,
    }
}

fn post_process_result(raw_title: &str, result: &mut Map<String, Value>) -> Result<(), ParseError> {
    if let Some(Value::String(q)) = result.get("quality")
        && q == "REMUX"
        && BLURAY_HINT_RE
            .is_match(raw_title)
            .map_err(|e| ParseError::Regex(e.to_string()))?
    {
        result.insert(
            "quality".to_owned(),
            Value::String("BluRay REMUX".to_owned()),
        );
    }

    if MOVIE_EP_PREFIX_RE
        .is_match(raw_title)
        .map_err(|e| ParseError::Regex(e.to_string()))?
    {
        result.insert("episodes".to_owned(), Value::Array(vec![]));
    }

    let mut langs: Vec<String> = result
        .get("languages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if langs.is_empty() {
        return Ok(());
    }

    if let Some(site) = result.get("site").and_then(Value::as_str) {
        let tld_raw = site
            .rsplit(['.', ' '])
            .next()
            .unwrap_or_default()
            .to_lowercase();
        let tld: String = tld_raw
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .collect();
        if let Some(code) = site_tld_lang_code(&tld) {
            langs.retain(|l| l != code);
        }
    }

    // If `site` is not extracted, domain TLDs can still produce false language positives.
    for cap in RAW_SITE_TLD_RE
        .captures_iter(raw_title)
        .filter_map(Result::ok)
    {
        let Some(m) = cap.get(1) else { continue };
        let tld = m.as_str().to_lowercase();
        if let Some(code) = site_tld_lang_code(&tld) {
            langs.retain(|l| l != code);
        }
    }

    if langs.iter().any(|l| l == "de") {
        let has_de_hint = GERMAN_HINT_RE
            .is_match(raw_title)
            .map_err(|e| ParseError::Regex(e.to_string()))?;
        let has_de_code = DE_CODE_RE
            .is_match(raw_title)
            .map_err(|e| ParseError::Regex(e.to_string()))?;
        let code_count = UPPER_LANG_CODE_RE
            .find_iter(raw_title)
            .filter_map(Result::ok)
            .count();
        let keep_from_code_list = has_de_code && code_count >= 3;
        if !has_de_hint && !keep_from_code_list {
            langs.retain(|l| l != "de");
        }
    }

    if SCI_FI_RE
        .is_match(raw_title)
        .map_err(|e| ParseError::Regex(e.to_string()))?
    {
        langs.retain(|l| l != "fi");
    }

    // preserve insertion order while deduping
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for lang in langs {
        if seen.insert(lang.clone()) {
            deduped.push(Value::String(lang));
        }
    }
    result.insert("languages".to_owned(), Value::Array(deduped));
    Ok(())
}

fn range_x_of_y_func(input: &str) -> Option<Vec<Value>> {
    let numbers: Vec<i64> = DIGITS_RE
        .find_iter(input)
        .filter_map(Result::ok)
        .filter_map(|m| m.as_str().parse::<i64>().ok())
        .collect();
    if numbers.len() != 1 {
        return None;
    }
    if !(1..=MAX_EXPANDED_RANGE_ITEMS).contains(&numbers[0]) {
        return None;
    }
    Some((1..=numbers[0]).map(|n| Value::Number(n.into())).collect())
}

fn transform_resolution(input: &str) -> String {
    let lower = input.to_lowercase();
    if lower.contains("2160") || lower.contains("4k") {
        "2160p".to_owned()
    } else if lower.contains("1440") || lower.contains("2k") {
        "1440p".to_owned()
    } else if lower.contains("1080") {
        "1080p".to_owned()
    } else if lower.contains("720") {
        "720p".to_owned()
    } else if lower.contains("480") {
        "480p".to_owned()
    } else if lower.contains("360") {
        "360p".to_owned()
    } else {
        "240p".to_owned()
    }
}

fn parse_date_with_formats(input: &str, formats: &[String]) -> Option<String> {
    // Underscores are word characters in regex, but date separators in
    // release names (e.g. 2026_11_10). Normalize before parsing.
    let cleaned=input.replace('_', " ");
    let sanitized = NON_WORD_RE.replace_all(&cleaned, " ").trim().to_owned();
    if sanitized.is_empty() {
        return None;
    }
    let normalized = convert_months(&sanitized);
    for fmt in formats {
        if let Some(date) = parse_date(&normalized, fmt) {
            return Some(date.format("%Y-%m-%d").to_string());
        }
    }
    None
}

fn parse_date(input: &str, fmt: &str) -> Option<NaiveDate> {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    match fmt {
        "YYYYMMDD" => {
            let digits: String = input.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() != 8 {
                return None;
            }
            let y = digits[0..4].parse::<i32>().ok()?;
            let m = digits[4..6].parse::<u32>().ok()?;
            let d = digits[6..8].parse::<u32>().ok()?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "YYYY MM DD" => {
            if tokens.len() < 3 {
                return None;
            }
            let y = tokens[0].parse::<i32>().ok()?;
            let m = tokens[1].parse::<u32>().ok()?;
            let d = tokens[2].parse::<u32>().ok()?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "MM DD YYYY" => {
            if tokens.len() < 3 { return None; }
            let m = tokens[0].parse::<u32>().ok()?;
            let d = tokens[1].parse::<u32>().ok()?;
            let y = tokens[2].parse::<i32>().ok()?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "MMM DD YYYY" => {
            if tokens.len() < 3 { return None; }
            let m = month_to_num(tokens[0])?;
            let d = parse_day(tokens[1])?;
            let y = tokens[2].parse::<i32>().ok()?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "YYYY MMM DD" => {
            if tokens.len() < 3 { return None; }
            let y = tokens[0].parse::<i32>().ok()?;
            let m = month_to_num(tokens[1])?;
            let d = parse_day(tokens[2])?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "DD MM YYYY" => {
            if tokens.len() < 3 {
                return None;
            }
            let d = tokens[0].parse::<u32>().ok()?;
            let m = tokens[1].parse::<u32>().ok()?;
            let y = tokens[2].parse::<i32>().ok()?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "MM DD YY" => {
            if tokens.len() < 3 {
                return None;
            }
            let m = tokens[0].parse::<u32>().ok()?;
            let d = tokens[1].parse::<u32>().ok()?;
            let y = parse_year_2(tokens[2])?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "YY MM DD" => {
            if tokens.len() < 3 {
                return None;
            }
            let y = parse_year_2(tokens[0])?;
            let m = tokens[1].parse::<u32>().ok()?;
            let d = tokens[2].parse::<u32>().ok()?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "DD MM YY" => {
            if tokens.len() < 3 {
                return None;
            }
            let d = tokens[0].parse::<u32>().ok()?;
            let m = tokens[1].parse::<u32>().ok()?;
            let y = parse_year_2(tokens[2])?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "DD MMM YY" => {
            if tokens.len() < 3 {
                return None;
            }
            let d = parse_day(tokens[0])?;
            let m = month_to_num(tokens[1])?;
            let y = parse_year_2(tokens[2])?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        "DD MMM YYYY" | "Do MMM YYYY" | "Do MMMM YYYY" => {
            if tokens.len() < 3 {
                return None;
            }
            let d = parse_day(tokens[0])?;
            let m = month_to_num(tokens[1])?;
            let y = tokens[2].parse::<i32>().ok()?;
            NaiveDate::from_ymd_opt(y, m, d)
        }
        _ => None,
    }
}

fn parse_day(token: &str) -> Option<u32> {
    let cleaned = token.trim_end_matches(['s', 't', 'n', 'd', 'r', 'h']);
    cleaned.parse::<u32>().ok()
}

fn parse_year_2(token: &str) -> Option<i32> {
    let y = token.parse::<i32>().ok()?;
    if y < 100 {
        Some(if y <= 69 { 2000 + y } else { 1900 + y })
    } else {
        Some(y)
    }
}

fn month_to_num(token: &str) -> Option<u32> {
    let t = token.to_lowercase();
    if t.starts_with("jan") {
        Some(1)
    } else if t.starts_with("feb") {
        Some(2)
    } else if t.starts_with("mar") {
        Some(3)
    } else if t.starts_with("apr") {
        Some(4)
    } else if t.starts_with("may") {
        Some(5)
    } else if t.starts_with("jun") {
        Some(6)
    } else if t.starts_with("jul") {
        Some(7)
    } else if t.starts_with("aug") {
        Some(8)
    } else if t.starts_with("sep") {
        Some(9)
    } else if t.starts_with("oct") {
        Some(10)
    } else if t.starts_with("nov") {
        Some(11)
    } else if t.starts_with("dec") {
        Some(12)
    } else {
        None
    }
}

fn convert_months(input: &str) -> String {
    let mut out = input.to_owned();
    for (re, replacement) in MONTH_REGEXES.iter() {
        out = re.replace_all(&out, *replacement).to_string();
    }
    out
}

fn replace_all_in_place(text: &mut String, regex: &Regex, replacement: &str) {
    if let Cow::Owned(replaced) = regex.replace_all(text, replacement) {
        *text = replaced;
    }
}

fn replace_in_place(text: &mut String, regex: &Regex, replacement: &str) {
    if let Cow::Owned(replaced) = regex.replace(text, replacement) {
        *text = replaced;
    }
}

fn normalize_underscores(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut in_run = false;
    for character in input.chars() {
        if character == '_' {
            if !in_run {
                output.push(' ');
                in_run = true;
            }
        } else {
            output.push(character);
            in_run = false;
        }
    }
    output
}

fn clean_title(raw_title: &str) -> String {
    clean_title_impl::<true>(raw_title)
}

fn clean_title_impl<const GUARDED: bool>(raw_title: &str) -> String {
    let mut cleaned = raw_title.replace('_', " ");
    if !GUARDED || contains_ascii_fold(&cleaned, "movie") {
        replace_all_in_place(&mut cleaned, &MOVIE_REGEX, "");
    }
    if !GUARDED || !starts_ascii_word(&cleaned) || last_byte_in(&cleaned, b" -:/\\[|{(#$&^") {
        replace_all_in_place(&mut cleaned, &NOT_ALLOWED_SYMBOLS_AT_START_AND_END, "");
    }
    if !GUARDED || cleaned.ends_with(')') {
        replace_all_in_place(&mut cleaned, &RUSSIAN_CAST_REGEX, "");
    }
    if !GUARDED || cleaned.starts_with(['[', '【', '★']) {
        replace_in_place(&mut cleaned, &STAR_REGEX_1, "$1");
    }
    if !GUARDED || cleaned.ends_with([']', '】', '★']) {
        replace_in_place(&mut cleaned, &STAR_REGEX_2, "$1");
    }
    if !GUARDED || (!cleaned.is_ascii() && cleaned.contains(['/', '|'])) {
        replace_all_in_place(&mut cleaned, &ALT_TITLES_REGEX, "");
    }
    if !GUARDED
        || cleaned.ends_with(']')
        || (!starts_ascii_word(&cleaned) && !cleaned.starts_with('#'))
    {
        replace_all_in_place(
            &mut cleaned,
            &REMAINING_NOT_ALLOWED_SYMBOLS_AT_START_AND_END,
            "",
        );
    }
    if !GUARDED || cleaned.contains(['(', '[', '{']) {
        replace_all_in_place(&mut cleaned, &EMPTY_BRACKETS_REGEX, "");
    }
    if !GUARDED
        || cleaned
            .as_bytes()
            .get(cleaned.len().saturating_sub(3)..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b"mp3"))
    {
        replace_all_in_place(&mut cleaned, &MP3_REGEX, "");
    }
    if !GUARDED || cleaned.contains(['(', '[', '{']) {
        replace_all_in_place(&mut cleaned, &PARANTHESES_WITHOUT_CONTENT, "");
    }
    if !GUARDED || cleaned.contains(['-', '+', '_', '{', '}', '[', ']']) {
        replace_all_in_place(&mut cleaned, &SPECIAL_CHAR_SPACING, "");
    }

    for (open, close) in [("{", "}"), ("[", "]"), ("(", ")")] {
        if cleaned.matches(open).count() != cleaned.matches(close).count() {
            cleaned = cleaned.replace(open, "").replace(close, "");
        }
    }

    if !cleaned.contains(' ') && cleaned.contains('.') {
        cleaned = cleaned.replace('.', " ");
    }

    cleaned = normalize_mixed_script_title(cleaned);
    if !has_latin(&cleaned)
        && raw_title.contains('/')
        && has_latin(raw_title)
        && has_non_english(raw_title)
    {
        let recovered = recover_latin_from_slash(raw_title);
        if !recovered.is_empty() {
            cleaned = recovered;
        }
    }

    if !GUARDED || last_byte_in(&cleaned, b" -:./\\") {
        replace_all_in_place(&mut cleaned, &REDUNDANT_SYMBOLS_AT_END, "");
    }
    if !GUARDED || has_collapsible_whitespace(&cleaned) {
        replace_all_in_place(&mut cleaned, &SPACING_REGEX, " ");
    }
    cleaned.trim().to_owned()
}

fn starts_ascii_word(input: &str) -> bool {
    input
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn last_byte_in(input: &str, bytes: &[u8]) -> bool {
    input
        .as_bytes()
        .last()
        .is_some_and(|last| bytes.contains(last))
}

fn contains_ascii_fold(input: &str, needle: &str) -> bool {
    input
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

fn has_collapsible_whitespace(input: &str) -> bool {
    // The guarded shortcut must cover the same Unicode whitespace as
    // SPACING_REGEX. Keep the ordinary ASCII byte scan for release names.
    if !input.is_ascii()
        && input.chars().any(|c|!c.is_ascii()&&c.is_whitespace()) {
        return true;
    }
    let mut previous_was_whitespace = false;
    for byte in input.bytes() {
        let whitespace = byte.is_ascii_whitespace() || byte == 0x0b;
        if whitespace && (previous_was_whitespace || byte != b' ') {
            return true;
        }
        previous_was_whitespace = whitespace;
    }
    false
}

fn normalize_mixed_script_title(mut title: String) -> String {
    if !has_latin(&title) || !has_non_english(&title) {
        return title;
    }

    // Prefer the Latin alternative when title is in the form "Non-Latin (Latin)".
    if let Some(caps) = LATIN_IN_PARENS_RE.captures(&title).ok().flatten()
        && let Some(inside) = caps.get(1).map(|m| m.as_str())
        && has_latin(inside)
        && !has_non_english(inside)
    {
        let before = title.split('(').next().unwrap_or_default();
        if has_non_english(before) && !has_latin(before) {
            title = inside.to_owned();
        }
    }

    // For mixed slash titles like "Русский / English", keep Latin segments.
    // ".hack//Roots" is one title, not two alternatives.
    if title.contains('/') && !title.contains("//") {
        let latin_parts: Vec<String> = title
            .split('/')
            .map(str::trim)
            .filter(|p| has_latin(p))
            .map(ToOwned::to_owned)
            .collect();
        if !latin_parts.is_empty() {
            title = latin_parts.join(" / ");
        } else if let Some(last) = title.split('/').map(str::trim).rfind(|p| !p.is_empty()) {
            title = last.to_owned();
        }
    }

    // Drop parenthetical metadata that still contains non-English text after selecting Latin title parts.
    title = strip_non_english_parens(&title);

    // Strip leading non-Latin prefix when title later contains Latin.
    if let Some((idx, _)) = title.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        let prefix = &title[..idx];
        if has_non_english(prefix)
            && !has_latin(prefix)
            && prefix.chars().last().is_some_and(|c| !c.is_alphanumeric())
        {
            title = title[idx..]
                .trim_start_matches(|c: char| c.is_whitespace() || "-_[](){}./".contains(c))
                .to_owned();
        }
    }

    if !title.contains(' ') && title.contains('.') {
        title = title.replace('.', " ");
    }
    title
}

fn has_latin(s: &str) -> bool {
    let mut run = 0usize;
    for c in s.chars() {
        if c.is_ascii_alphabetic() {
            run += 1;
            if run >= 2 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn is_non_english_char(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0xff66..=0xff9f | 0x0400..=0x04ff | 0x0600..=0x06ff | 0x0750..=0x077f | 0x0c80..=0x0cff | 0x0d00..=0x0d7f | 0x0e00..=0x0e7f)
}

fn has_non_english(s: &str) -> bool {
    s.chars().any(is_non_english_char)
}

fn recover_latin_from_slash(raw: &str) -> String {
    let after_first = raw
        .split_once('/')
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
    if after_first.is_empty() || !has_latin(after_first) {
        return String::new();
    }

    let mut candidate = strip_non_english_parens(after_first);
    candidate = PARENS_RE.replace_all(&candidate, "").to_string();
    let latin_parts: Vec<String> = candidate
        .split('/')
        .map(str::trim)
        .filter(|p| has_latin(p))
        .map(|p| {
            p.trim_matches(|c: char| "-_[](){}., ".contains(c))
                .to_owned()
        })
        .filter(|p| !p.is_empty())
        .collect();

    if latin_parts.is_empty() {
        return String::new();
    }

    let joined = latin_parts.join(" / ");
    let joined = if !joined.contains(' ') && joined.contains('.') {
        joined.replace('.', " ")
    } else {
        joined
    };
    SPACING_REGEX.replace_all(&joined, " ").trim().to_owned()
}

fn strip_non_english_parens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &input[i..];
        if let Some(open_rel) = rest.find('(') {
            let open = i + open_rel;
            out.push_str(&input[i..open]);
            if let Some(close_rel) = input[open..].find(')') {
                let close = open + close_rel;
                let inner = &input[open + 1..close];
                if !(has_non_english(inner) && has_latin(input)) {
                    out.push_str(&input[open..=close]);
                }
                i = close + 1;
            } else {
                out.push_str(&input[open..]);
                break;
            }
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
}

/// Whether `raw` labels exactly `episode` ("E2004", "Ep 264", "E02004").
/// One static pattern; the number is compared instead of compiled in.
fn labelled_episode(raw:&str,episode:i64)->Result<bool,ParseError>{
    static LABELLED:Lazy<Regex>=Lazy::new(||Regex::new(
        r"(?i)(?:^|[^a-z0-9])(?:e|ep|episode|cap|серия)[ ._#-]*0*([0-9]+)(?=$|[^0-9])")
        .expect("valid labelled episode"));
    for found in LABELLED.captures_iter(raw){
        let found=found.map_err(|e|ParseError::Regex(e.to_string()))?;
        if found.get(1).and_then(|n|n.as_str().parse::<i64>().ok())==Some(episode){
            return Ok(true);
        }
    }
    Ok(false)
}

/// Technical numbers of a dated release are not coordinates. Each rule
/// requires the exact parsed value and its unlabelled source token, so an
/// explicit `E2004` / `S16E09` / `16x09` is never touched.
fn drop_technical_number_coordinates(
    raw:&str,result:&mut Map<String,Value>,
)->Result<(),ParseError>{
    static FILE_SIZE:Lazy<regex::Regex>=Lazy::new(||regex::Regex::new(
        r"[\[(]([0-9]{1,2})\.([0-9]{1,3})[\])]").expect("valid bracketed size"));
    static ASPECT:Lazy<regex::Regex>=Lazy::new(||regex::Regex::new(
        r"(?i)(?:^|[^0-9a-z])16x9(?:$|[^0-9a-z])").expect("valid aspect ratio"));
    let ints=|value:Option<&Value>|value.and_then(Value::as_array)
        .map(|items|items.iter().filter_map(Value::as_i64).collect::<Vec<_>>())
        .unwrap_or_default();
    let seasons=ints(result.get("seasons"));
    let episodes=ints(result.get("episodes"));
    let has_year=result.get("year").and_then(Value::as_i64).is_some();
    let range=result.contains_key("episode_start");
    let mut clear_season=false;
    let mut clear_episode=false;
    if let ([season],[episode])=(seasons.as_slice(),episodes.as_slice()) {
        // "[16x9]" is the picture format, "[1.46]" a file size in GB.
        let aspect=(*season,*episode)==(16,9) && ASPECT.is_match(raw);
        let file_size=!aspect && has_year && !range
            && !EXPLICIT_EPISODE_SHAPE_RE.is_match(raw)
                .map_err(|e|ParseError::Regex(e.to_string()))?
            && FILE_SIZE.captures_iter(raw).any(|caps|
                caps[1].parse::<i64>().ok()==Some(*season)
                    && caps[2].parse::<i64>().ok()==Some(*episode));
        if aspect || file_size {
            clear_season=true;
            clear_episode=true;
        }
    }
    if seasons.is_empty() && has_year && !range
        && let [episode]=episodes.as_slice()
        && ((1900..=2100).contains(episode) || matches!(*episode,264|265))
    {
        // A second year or a bare codec number next to the production
        // year. A labelled episode ("E2004", "Ep 264") stays.
        if !labelled_episode(raw,*episode)? {clear_episode=true;}
    }
    if clear_season {result.insert("seasons".into(),json!([]));}
    if clear_episode {
        result.insert("episodes".into(),json!([]));
        result.remove("anime_episode_candidate");
    }
    Ok(())
}

/// Explicit absolute anime episode range, e.g. E768-E1064 or EP768-EP1064.
/// Keep the endpoints rather than allocating hundreds of episode numbers.
fn absolute_episode_range(raw: &str) -> Option<(i64,i64)> {
    static RANGE: Lazy<Regex> = Lazy::new(|| Regex::new(
        r"(?i)(?:^|[^a-z0-9])(?:e|ep|episode)[ ._-]*([0-9]{1,5})[ ]*[-–][ ]*(?:e|ep|episode)?[ ._-]*([0-9]{1,5})(?:$|[^a-z0-9])"
    ).expect("valid absolute episode range regex"));
    let caps=RANGE.captures(raw).ok()??;
    let start=caps.get(1)?.as_str().parse::<i64>().ok()?;
    let end=caps.get(2)?.as_str().parse::<i64>().ok()?;
    if start==0||end<start||end-start>9999{return None;}
    Some((start,end))
}

/// A plain 01-12 can also be part of a title, a season, a volume or a year.
/// Expose only a candidate to the metadata matcher; it becomes an absolute
/// anime episode interval only after an exact AniDB-linked title is verified.
/// Never expand the whole interval into an episodes array.
const MAX_NEW_EPISODE_RANGE: i64 = 1_000;
static UNMARKED_ANIME_RANGE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(
    r"(?i)(?:^|[\s._(\[-])([0-9]{1,5})\s*[-~–—～]\s*([0-9]{1,5})(?=$|[^a-z0-9])"
).expect("valid unmarked anime range regex"));

static SEASON_EPISODE_RANGE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(
    r"(?i)(?:^|[^a-z0-9])s([0-9]{1,3})[ ._-]*e([0-9]{1,4})\s*[-~–—～]\s*(?:s([0-9]{1,3})[ ._-]*)?e?([0-9]{1,4})(?=$|[^a-z0-9])"
).expect("valid explicit season episode range regex"));

fn explicit_season_episode_range(raw: &str) -> Result<Option<(i64,i64,i64)>,ParseError> {
    for candidate in SEASON_EPISODE_RANGE_RE.captures_iter(raw) {
        let caps=candidate.map_err(|e|ParseError::Regex(e.to_string()))?;
        let nums=[1,2,4].map(|i|caps.get(i).and_then(|m|m.as_str().parse::<i64>().ok()));
        let (Some(season),Some(start),Some(end))=(nums[0],nums[1],nums[2]) else{continue;};
        let next_season=caps.get(3).and_then(|m|m.as_str().parse::<i64>().ok());
        if next_season.is_some_and(|s|s!=season){continue;}
        if (1..=120).contains(&season) && start>0 && end>=start
            && end-start < MAX_NEW_EPISODE_RANGE {
            return Ok(Some((season,start,end)));
        }
    }
    Ok(None)
}

/// Return a conservative interpretation of a numeric anime batch in a raw
/// release title. No metadata is available here, so this is intentionally not
/// written into the canonical episode_start/end fields.
fn unmarked_anime_episode_candidate(
    raw:&str,translate_languages:bool,
)->Result<Option<Value>,ParseError>{
    // Resume right after a rejected first number, not after the whole
    // rejected pair: "Part 2 - 01 ~ 12" must still find "01 ~ 12".
    let mut position=0usize;
    while position<raw.len()
        && let Some(caps)=UNMARKED_ANIME_RANGE_RE.captures_from_pos(raw,position)
            .map_err(|e|ParseError::Regex(e.to_string()))?
    {
        position=caps.get(1).map_or(raw.len(),|token|token.end());
        let (Some(start_token),Some(end_token))=(caps.get(1),caps.get(2))else{continue;};
        let (Ok(start),Ok(end))=(start_token.as_str().parse::<i64>(),
            end_token.as_str().parse::<i64>()) else{continue;};
        // A degenerate batch such as "(24-24)" names one episode. Keep it
        // as an unverified candidate instead of leaving it in the title.
        if start==0 || end<start || end-start>=MAX_NEW_EPISODE_RANGE {continue;}
        // Only an enclosed "(24-24)" / "[24-24]" is a one-episode batch; a
        // bare "13 - 13" is a numbered title followed by its episode.
        if start==end {
            let enclosed=raw[..start_token.start()].ends_with(['(','['])
                && raw[end_token.end()..].starts_with([')',']']);
            if !enclosed {continue;}
        }
        // Release years and technical dimensions are not anime episodes.
        if (1900..=2100).contains(&start)|| (1900..=2100).contains(&end)
            || [480,720,1080,1440,2160,4320].contains(&start)
            || [480,720,1080,1440,2160,4320].contains(&end) {continue;}
        let prefix=raw[..caps.get(0).expect("range match").start()]
            .trim_end_matches(|c:char|c.is_whitespace()||matches!(c,'.'|'_'|'-'|'('|'['));
        if prefix.is_empty(){continue;}
        let final_word=prefix.split(|c:char|!c.is_ascii_alphanumeric())
            .rfind(|w|!w.is_empty()).unwrap_or_default();
        if ["season","seasons","saison","sezon","staffel","vol","volume",
            "volumes","part","parts","cour","disc","disk","cd","chapter","chapters",
            "chap"].iter().any(|word|final_word.eq_ignore_ascii_case(word)){
            continue;
        }
        // Require the candidate to stand at the end or precede ordinary
        // release metadata, not prose belonging to the anime title.
        let suffix=raw[end_token.end()..].trim_start_matches(|c:char|
            c.is_whitespace()||matches!(c,')'|']'|'.'|'_'|'-'));
        let suffix_lower=suffix.to_ascii_lowercase();
        // "Title - 0575-0746 - Arc name" continues with a dash-separated
        // subtitle; the numbers are still the batch, not a title.
        let dash_subtitle=raw[end_token.end()..].starts_with(" - ")
            && suffix.chars().next().is_some_and(char::is_alphabetic);
        if !suffix.is_empty()
            && !suffix.starts_with('[') && !suffix.starts_with('(')
            && !["batch","complete","pack","collection","ova","special","1080p",
                "720p","2160p","480p","web","bd","bdrip","bluray","mkv","mp4",
                "dvd","hdtv","tvrip","sdtv","vostfr"]
                .iter().any(|tag|suffix_lower.starts_with(tag))
            && !dash_subtitle
            && !suffix.starts_with('+') {continue;}
        // "Title S2 [13-24]" is an *absolute* anime episode pack with
        // season context, not season 2 episodes 13..24. Strip the explicit
        // short season marker before verifying the show's AniDB alias.
        let clean_prefix=prefix.trim_end_matches(|c:char|
            c.is_whitespace()||matches!(c,'['|'('|'_'|'-'|'.'));
        let season_match=PACK_SEASON_SUFFIX_RE.captures(clean_prefix)
            .map_err(|e|ParseError::Regex(e.to_string()))?;
        let season_hint=season_match.as_ref().and_then(|caps|caps.get(1))
            .and_then(|m|m.as_str().parse::<i64>().ok());
        let title_prefix=season_match.as_ref()
            .and_then(|caps|caps.get(0))
            .map(|marker|clean_prefix[..marker.start()].trim())
            .filter(|title|!title.is_empty()).unwrap_or(clean_prefix);
        let candidate_title=engine_parse(title_prefix,translate_languages)?
            .get("title").and_then(Value::as_str).unwrap_or(title_prefix).trim().to_owned();
        if candidate_title.is_empty(){continue;}
        return Ok(Some(json!({
            "title":candidate_title, "start":start, "end":end,
            "numbering":"absolute","verified":false,"season_hint":season_hint
        })));
    }
    Ok(None)
}

// Bracketed fansub releases sometimes write "<series> <season> - <episode>":
// "[Erai-raws] Jihanki 3 - 08 [1080p]". The shape alone is ambiguous.
// Only publish a candidate; the server must verify an exact anime identity
// and a real episode in the advertised season before promotion.
// Ordinary "01-07" and "26 - 50" anime batches remain unchanged.
static FANSUB_SEASON_DASH_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^\[[^]\r\n]{2,64}\][ ._]+(.+?)[ ._]+([1-9]|1[0-2])[ ]+-[ ]+(0[1-9]|[1-9][0-9])(?=$|[ ._\[(])(?![ ]*[~～–-][ ]*[0-9])"
    ).expect("valid fansub season-dash-episode regex")
});
fn fansub_season_dash_episode_candidate(
    raw: &str, translate_languages: bool,
) -> Result<Option<Value>, ParseError> {
    let Some(caps) = FANSUB_SEASON_DASH_EPISODE_RE.captures(raw)
        .map_err(|e| ParseError::Regex(e.to_string()))? else { return Ok(None) };
    let (Some(name), Some(season), Some(episode)) =
        (caps.get(1), caps.get(2), caps.get(3)) else { return Ok(None) };
    let (Ok(season), Ok(episode)) =
        (season.as_str().parse::<i64>(), episode.as_str().parse::<i64>())
    else { return Ok(None) };
    if !(1..=12).contains(&season) || !(1..=99).contains(&episode) {
        return Ok(None);
    }
    let name = name.as_str().trim();
    if name.chars().filter(|ch| ch.is_alphabetic()).count() < 4 {
        return Ok(None);
    }
    // The bracketed release group and trailing "N - EE" coordinates
    // delimit the entire series title. Running the generic title parser
    // again here can misclassify a legitimate trailing "-kun" as a release
    // group and silently strip it (Jibaku Shounen Hanako-kun 2 - 12).
    // Keep the complete bounded prefix for the exact AniDB alias lookup.
    // Metadata matching, not this parser hint, remains authoritative.
    let _ = translate_languages;
    let title=name.to_owned();
    Ok(Some(json!({"title":title,"season":season,"episode":episode,
        "verified":false})))
}

// Some common release conventions are more specific than the generic upstream
// handlers. Apply these corrections to the leaf *after* normal parsing so we
// never change the handler table or the fast regex prefilter.
static SEASON_WORD_COORDS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[ ._-])(?:seasons?|staffel|saison|seizoen|temporada|sezon|seson)[ ._-]+(\d{1,2})\b")
        .expect("valid explicit season word regex")
});
static EXPLICIT_SEASON_LABEL_RE:Lazy<regex::Regex>=Lazy::new(||regex::Regex::new(
    r"(?i)(?:^|[^[:alnum:]])(?:[st][0-9]{1,3}|[0-9]{1,2}[ ._-]*сезон(?:а|ы|ов)?)(?:$|[^[:alnum:]])"
).expect("bounded standalone season label"));
static SEASON_WORD_IN_TITLE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)[ ._-]+(?:seasons?|staffel|saison|seizoen|temporada|sezon|seson)(?:[ ._-]*\d{1,2})?")
        .expect("valid season word cleanup regex")
});
static X_COORDS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[ ._-])([1-9]|[1-3]\d|40)[xх](\d{1,3}(?:[xх]\d{1,3})*)(?=$|[^a-z0-9])")
        .expect("valid x notation regex")
});
static X_COORDS_IN_TITLE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)[ ._-]+\d{1,2}[xх]\d{1,3}(?:[xх]\d{1,3})*$")
        .expect("valid x notation title suffix regex")
});
static S_E_COORDS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[ ._-])s(0?[1-9]\d{0,2})[ ._-]*e(\d{1,4})(?=$|[^0-9])")
        .expect("valid explicit SxxExxx regex")
});
// Spanish CAP shorthand: Cap.103 -> S01E03; Cap.1004 -> S10E04.
// The final two digits are the episode; the preceding 1-2 digits are the
// season. Keep separate from "capítulo 1004": that may mean absolute ep. 1004.
static SPANISH_CAP_COORDS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])cap[ ._-]*([1-9][0-9]?)([0-9]{2})(?=$|[^a-z0-9])")
        .expect("valid Spanish CAP season/episode marker")
});

fn patch_missing_coordinates(raw: &str, translate_languages: bool, result: &mut Map<String, Value>) -> Result<(), ParseError> {
    // A word-based season number is different from an anime *episode* named
    // "Final Season - 05". Only accept the spaced-dash spelling when "Season"
    // is itself a separate release marker ("Show - Season - 04").
    if let Some(caps) = SEASON_WORD_COORDS_RE
        .captures(raw).map_err(|e| ParseError::Regex(e.to_string()))?
    {
        let matched = caps.get(0).expect("season match");
        let marker = matched.as_str().to_ascii_lowercase();
        let before = raw[..matched.start()].trim_end();
        let spaced_dash = marker.contains("season - ") || marker.contains("season -.");
        if !spaced_dash || before.ends_with('-') {
            if let Some(season) = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok())
                && (1..=99).contains(&season)
            {
                if result.get("seasons").and_then(Value::as_array).is_some_and(Vec::is_empty) {
                    result.insert("seasons".into(), json!([season]));
                }
                // Upstream sometimes classifies the season number as an episode.
                // Preserve an independent explicit episode such as S02E04.
                if spaced_dash && before.ends_with('-')
                    && !EXPLICIT_EPISODE_RE.is_match(raw).unwrap_or(false)
                    && result.get("episodes") == Some(&json!([season]))
                {
                    result.insert("episodes".into(), json!([]));
                }
                if let Some(Value::String(title)) = result.get_mut("title") {
                    let cleaned = SEASON_WORD_IN_TITLE_RE.replace_all(title, " ");
                    let cleaned = cleaned.trim_matches(&[' ', '-', '.', '_'][..]);
                    if !cleaned.is_empty() {
                        *title = cleaned.to_owned();
                    }
                }
            }
        }
    }

    // Uppercase Spanish 1X124 and chained 22X17X18 often bypass the upstream
    // case-sensitive season handler. A 4-digit width such as 1920x1080 must
    // never be interpreted as season/episode notation.
    if let Some(caps) = X_COORDS_RE
        .captures(raw).map_err(|e| ParseError::Regex(e.to_string()))?
    {
        let matched = caps.get(0).expect("x notation match");
        if raw[..matched.start()].chars().filter(|c| c.is_alphabetic()).count() >= 3 {
            let season = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok());
            let episodes: Vec<i64> = caps.get(2).into_iter()
                .flat_map(|m| m.as_str().split(|c| matches!(c, 'x' | 'X' | 'х' | 'Х')))
                .filter_map(|s| s.parse::<i64>().ok())
                .collect();
            if let Some(season) = season
                && !episodes.is_empty() && episodes.len() <= 16
                && episodes.iter().all(|&n| (1..=999).contains(&n))
            {
                if result.get("seasons").and_then(Value::as_array).is_some_and(Vec::is_empty) {
                    result.insert("seasons".into(), json!([season]));
                }
                // Explicit x-notation is more reliable than a number in the
                // show's name (for example "911 Nashville 1X5").
                result.insert("episodes".into(), json!(episodes));
                if let Some(Value::String(title)) = result.get_mut("title") {
                    let cleaned = X_COORDS_IN_TITLE_RE.replace(title, "");
                    let cleaned = cleaned.trim_matches(&[' ', '-', '.', '_'][..]);
                    if !cleaned.is_empty() {
                        *title = cleaned.to_owned();
                    }
                }
            }
        }
    }

    // Defensively restore a missing season in unambiguous S51E12 notation;
    // existing ranges and more specific parsed episode lists are untouched.
    if let Some(caps) = S_E_COORDS_RE
        .captures(raw).map_err(|e| ParseError::Regex(e.to_string()))?
    {
        let season = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok());
        let episode = caps.get(2).and_then(|m| m.as_str().parse::<i64>().ok());
        if let (Some(season), Some(episode)) = (season, episode)
            && (1..=120).contains(&season) && (1..=9999).contains(&episode)
        {
            if result.get("seasons").and_then(Value::as_array).is_some_and(Vec::is_empty) {
                result.insert("seasons".into(), json!([season]));
            }
            if result.get("episodes").and_then(Value::as_array).is_some_and(Vec::is_empty) {
                result.insert("episodes".into(), json!([episode]));
            }
        }
    }
    // Spanish CAP.NNN or CAP.NNNN packs a one- or two-digit season and
    // a two-digit episode. A stronger SxxExx/1x03/EP03 coordinate wins;
    // "capítulo" is excluded because it can mean an absolute episode.
    if contains_ascii_fold(raw, "cap")
        && let Some(caps) = SPANISH_CAP_COORDS_RE
            .captures(raw).map_err(|e| ParseError::Regex(e.to_string()))?
        && !EXPLICIT_EPISODE_RE.is_match(raw)
            .map_err(|e| ParseError::Regex(e.to_string()))?
        && !X_COORDS_RE.is_match(raw)
            .map_err(|e| ParseError::Regex(e.to_string()))?
        && !result.contains_key("episode_start")
    {
        let season = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok());
        let episode = caps.get(2).and_then(|m| m.as_str().parse::<i64>().ok());
        if let (Some(season), Some(episode)) = (season, episode)
            && (1..=99).contains(&season) && (1..=99).contains(&episode)
            // A spelled-out "Temporada 10" must agree with Cap.1004.
            && SEASON_WORD_COORDS_RE.captures(raw)
                .map_err(|e| ParseError::Regex(e.to_string()))?
                .and_then(|caps| caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()))
                .is_none_or(|explicit| explicit == season)
        {
            result.insert("seasons".into(), json!([season]));
            result.insert("episodes".into(), json!([episode]));
            if let Some(marker) = caps.get(0) {
                set_title_from_release_prefix(raw, marker.start(), translate_languages, result)?;
            }
        }
    }
    Ok(())
}

// Explicit CJK episode marker, e.g. "[第41集]". It can denote an
// absolute series episode while the file supplies S02E41. Preserve it as a
// *candidate*, never as a verified season/episode coordinate: only the matcher
// can resolve it through a trusted AniDB/TVDB crosswalk.
// Explicit Japanese/Chinese/Korean episode words are *absolute* episode
// hints, not an instruction to rewrite a season/episode coordinate. The
// database matcher can only convert them through a verified anime crosswalk.
static EAST_ASIAN_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?:第\s*([0-9０-９]{1,5})\s*[集話话]|제\s*([0-9０-９]{1,5})\s*[화회])")
        .expect("valid East Asian episode marker")
});

// Normalize ASCII/fullwidth decimal ordinals, allowing 第04話 but
// refusing all-zero and oversized episode markers.
fn parse_release_ordinal(token: &str) -> Option<i64> {
    let mut number = 0i64;
    for c in token.chars() {
        let digit = if c.is_ascii_digit() {
            (c as u32) - ('0' as u32)
        } else if ('０'..='９').contains(&c) {
            (c as u32) - ('０' as u32)
        } else {
            return None;
        };
        number = number.checked_mul(10)?.checked_add(i64::from(digit))?;
    }
    (1..=99_999).contains(&number).then_some(number)
}
fn marked_absolute_episode_candidate(raw: &str) -> Result<Option<i64>, ParseError> {
    let Some(caps) = EAST_ASIAN_EPISODE_RE
        .captures(raw).map_err(|e| ParseError::Regex(e.to_string()))? else {
        return Ok(None);
    };
    Ok(caps.get(1).or_else(|| caps.get(2))
        .and_then(|value| parse_release_ordinal(value.as_str())))
}

// Rakun-style fansub episode markers are explicit only in a release context.
// A bare "Room #5" or "Movie #05" must remain a title, not a TV episode.
static FAN_SUB_HASH_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[\s._-])#([0-9]{1,4})(?:v[1-9][0-9]?)?(?=$|[^a-z0-9])")
        .expect("valid fansub hash episode marker")
});

fn fansub_hash_episode(raw: &str, result: &Map<String, Value>)
    -> Result<Option<(i64, usize)>, ParseError>
{
    if S_E_COORDS_RE.is_match(raw).map_err(|e| ParseError::Regex(e.to_string()))?
        || SEASON_EPISODE_RANGE_RE.is_match(raw).map_err(|e| ParseError::Regex(e.to_string()))?
    {
        return Ok(None);
    }
    for caps in FAN_SUB_HASH_EPISODE_RE.captures_iter(raw) {
        let caps = caps.map_err(|e| ParseError::Regex(e.to_string()))?;
        let (Some(marker), Some(number)) = (caps.get(0), caps.get(1)) else {
            continue;
        };
        let Some(episode) = number.as_str().parse::<i64>().ok() else {
            continue;
        };
        if !(1..=9999).contains(&episode) {
            continue;
        }
        let prefix = raw[..marker.start()].trim_end();
        let last_word = prefix.split(|c: char| !c.is_alphabetic())
            .rfind(|word| !word.is_empty()).unwrap_or_default();
        if ["movie", "film", "part", "volume", "vol", "chapter", "season"]
            .iter().any(|word| last_word.eq_ignore_ascii_case(word))
        {
            continue;
        }
        let looks_like_fansub = raw.trim_start().starts_with(['[', '【'])
            || prefix.ends_with('-');
        let has_title = result.get("title").and_then(Value::as_str)
            .is_some_and(|title| title.chars().filter(|c| c.is_alphabetic()).count() >= 3);
        if looks_like_fansub && has_title {
            return Ok(Some((episode, marker.start())));
        }
    }
    Ok(None)
}

// A labelled release range is stronger than an unmarked "01-12" candidate.
// Preserve the two endpoints without allocating a possibly huge episode list.
// A season marker, when present, determines season-relative numbering.
static LABELED_EPISODE_RANGE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:^|[^a-z0-9])(?:e(?:p(?:s|isodes?)?)?|epis[oó]dios?)\s*[.:#_-]?\s*([0-9]{1,4})\s*[-~–—～&]\s*(?:e(?:p(?:s|isodes?)?)?|epis[oó]dios?)?\s*[.:#_-]?\s*([0-9]{1,4})(?=$|[^a-z0-9])"
    ).expect("valid labelled episode range")
});

fn labeled_episode_range(raw: &str) -> Result<Option<(i64, i64, usize)>, ParseError> {
    for caps in LABELED_EPISODE_RANGE_RE.captures_iter(raw) {
        let caps = caps.map_err(|e| ParseError::Regex(e.to_string()))?;
        let (Some(marker), Some(first), Some(last)) =
            (caps.get(0), caps.get(1), caps.get(2)) else { continue; };
        let (Ok(start), Ok(end)) = (first.as_str().parse::<i64>(),
            last.as_str().parse::<i64>()) else { continue; };
        if start > 0 && end >= start && end - start < MAX_NEW_EPISODE_RANGE {
            return Ok(Some((start, end, marker.start())));
        }
    }
    Ok(None)
}

fn set_title_from_release_prefix(
    raw: &str, marker_start: usize, translate_languages: bool,
    result: &mut Map<String, Value>
) -> Result<(), ParseError> {
    let prefix = raw[..marker_start]
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-'));
    // Coordinate overlays reparse the original prefix after the initial
    // banner cleanup. Do not let that second parse restore publisher words
    // as the title (notably before a written CJK season marker).
    let prefix=release_without_leading_site_banners(prefix).unwrap_or(prefix);
    if prefix.is_empty() {
        return Ok(());
    }
    let clean = engine_parse(prefix, translate_languages)?;
    if let Some(title) = clean.get("title").and_then(Value::as_str)
        && title.chars().filter(|c| c.is_alphabetic()).count() >= 3
    {
        result.insert("title".into(), json!(title));
    }
    Ok(())
}


// Rakun's explicit final-episode convention is informative only when the
// normal release handler did not already resolve an episode. The title prefix
// is parsed with the same native Rust engine, never with an alternate parser.
static ANIME_FINAL_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[ ._])-[ ._]+([0-9]{1,4})[ ._-]+END(?:$|[ ._\[(])")
        .expect("valid anime final episode marker")
});

fn patch_anime_final_episode(
    raw: &str,
    translate_languages: bool,
    result: &mut Map<String, Value>,
) -> Result<(), ParseError> {
    if result.get("episodes").and_then(Value::as_array).is_some_and(|eps| !eps.is_empty())
        || result.contains_key("episode_start")
    {
        return Ok(());
    }
    let Some(caps) = ANIME_FINAL_EPISODE_RE
        .captures(raw).map_err(|e| ParseError::Regex(e.to_string()))?
    else { return Ok(()); };
    let Some(matched) = caps.get(0) else { return Ok(()); };
    let Some(number) = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()) else {
        return Ok(());
    };
    if !(1..=9999).contains(&number) { return Ok(()); }
    let prefix = raw[..matched.start()].trim();
    // A trailing "13 END" without any show/release context is ambiguous.
    if !prefix.starts_with('[')
        || prefix.chars().filter(|c| c.is_alphabetic()).count() < 3
    {
        return Ok(());
    }
    result.insert("episodes".into(), json!([number]));
    set_title_from_release_prefix(raw, matched.start(), translate_languages, result)?;
    Ok(())
}

// Episode titles are descriptive optional metadata, never a source for
// IMDb/AniDB coordinates. This routine covers explicit TV x/season/episode
// and anime dash markers, while keeping the primary parsed show title intact.
// AIOStreams uses handler offsets in a mutable working string; MatchLab
// deliberately uses the already-validated numeric coordinates instead.
static EPISODE_TITLE_ANCHOR_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:^|[ ._\(\[\-])(?:s[0-9]{1,4}[ ._-]*e([0-9]{1,4})(?:[+&][ ._-]*e?[0-9]{1,4}|[-~][0-9]{1,4})*|[0-9]{1,4}[xх]([0-9]{1,4})|(?:episod(?:e|io)|ep)[ ._-]*([0-9]{1,4})|([0-9]{1,4})[ ._-]*of[ ._-]*[0-9]{1,4}|-[ ._-]*([0-9]{1,4})[ ._-]*-)"
    ).expect("valid episode title anchor")
});

fn episode_title_is_metadata(token: &str) -> bool {
    let word = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '+')
        .to_ascii_lowercase();
    let first = word.split('-').next().unwrap_or_default();
    if [
        "web", "webdl", "webrip", "webhd", "bluray", "blurayrip",
        "bd", "bdrip", "brrip", "hdtv", "pdtv", "dvdrip", "dvd",
        "remux", "bdr", "hevc", "avc", "x264", "x265", "xvid",
        "h264", "h265", "h266", "av1", "aac", "ac3", "eac3",
        "dd", "ddp", "dts", "flac", "truehd", "atmos", "hdr",
        "hdr10", "hdr10+", "dolby", "dv", "uhd", "fhd", "4k",
        "8k", "multi", "dual", "nordic", "repack", "proper",
        "rerip", "uncut", "sub", "subs", "subbed", "dubbed",
        "subtitle", "subtitles", "preair", "pre-air", "complete",
        "incomplete", "remastered", "regraded", "upscaled",
        "uncensored", "unrated", "synced", "extended", "imax",
        "amzn", "nf", "netflix", "dsnp", "hulu", "atvp", "f1tv",
        "max", "jpn", "jap", "eng", "ger", "deu", "ita", "fre",
        "fra", "spa", "esp", "por", "nor", "swe", "dan", "fin",
        "rus", "kor", "chi", "pol", "dut", "nld", "srt", "ass",
        "vtt", "ssa", "mp4", "m4v", "mkv", "avi", "m2ts", "ts", "nfo",
        "legendado", "legendada", "dublado", "dublada",
        "doblado", "doblada", "vostfr", "vosta", "multisubs",
        "msubs", "rife", "track", "tracks",
    ].contains(&first) {
        return true;
    }
    if let Some(res) = word.strip_suffix('p').or_else(|| word.strip_suffix('i'))
        && res.parse::<u32>().is_ok_and(|n| (240..=4320).contains(&n))
    {
        return true;
    }
    if word.starts_with("ddp") && word[3..].chars().all(|c| c.is_ascii_digit() || c == '.') {
        return true;
    }
    if (word.starts_with("aac") || word.starts_with("dd") || word.starts_with("dts"))
        && word.chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }
    if let Some(version) = word.strip_prefix("rs").or_else(|| word.strip_prefix('v'))
        && !version.is_empty()
        && version.len() <= 2
        && version.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if word.ends_with("fps") && word[..word.len()-3].chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    false
}

fn episode_title_language_word(token: &str) -> bool {
    [
        "english", "french", "français", "francais", "german",
        "deutsch", "spanish", "español", "espanol", "castellano",
        "italian", "italiano", "portuguese", "português", "portugues",
        "brazilian", "dutch", "nederlands", "japanese", "chinese",
        "korean", "swedish", "svenska", "norwegian", "norsk",
        "danish", "dansk", "finnish", "suomi", "russian",
        "polish", "polski", "czech", "turkish", "arabic",
        "hebrew", "hindi", "tamil", "telugu", "thai",
    ].contains(&token.to_lowercase().as_str())
}

fn extract_release_episode_title(
    raw: &str,
    result: &Map<String, Value>,
) -> Result<Option<String>, ParseError> {
    let Some(expected) = result.get("episodes").and_then(Value::as_array)
        .and_then(|eps| eps.first()).and_then(Value::as_i64)
        .or_else(|| result.get("episode_start").and_then(Value::as_i64))
    else { return Ok(None); };

    for caps in EPISODE_TITLE_ANCHOR_RE.captures_iter(raw) {
        let caps = caps.map_err(|e| ParseError::Regex(e.to_string()))?;
        let Some(marker) = caps.get(0) else { continue; };
        let number = (1..=5).find_map(|i| caps.get(i))
            .and_then(|m| m.as_str().parse::<i64>().ok());
        if number != Some(expected) { continue; }
        if raw[..marker.start()].chars().filter(|c| c.is_alphanumeric()).count() < 2 {
            continue;
        }
        let tail = &raw[marker.end()..];
        let stripped = tail.trim_start_matches(|c: char|
            matches!(c, ' ' | '.' | '_' | '-' | '–' | ']' | ')'));
        if stripped.len() == tail.len() || stripped.is_empty()
            || stripped.starts_with(['[', '(', '{'])
        {
            continue;
        }
        // Brackets, nested paths and sidecar markers terminate the title.
        let end = stripped.find(|c: char|
            matches!(c, '[' | '(' | ')' | '{' | '}' | '/' | '\\'))
            .unwrap_or(stripped.len());
        let text = stripped[..end].replace(['.', '_'], " ");
        let mut words: Vec<&str> = Vec::new();
        for token in text.split_whitespace() {
            let trimmed = token.trim_matches(|c: char|
                !c.is_alphanumeric() && !matches!(c, '\'' | '!' | ',' | '&' | '-'));
            if trimmed.is_empty() {
                if !words.is_empty() { break; }
                continue;
            }
            if episode_title_is_metadata(trimmed) { break; }
            // A new episode coordinate never belongs to the preceding title.
            if trimmed.to_ascii_lowercase().starts_with("s0")
                && trimmed.to_ascii_lowercase().contains('e')
            {
                break;
            }
            words.push(trimmed);
            if words.len() > 12 { break; }
        }
        if words.is_empty() || words.len() > 12 { continue; }
        let first = words[0].trim_matches(|c: char| !c.is_alphanumeric());
        if episode_title_language_word(first)
            && (words.len() <= 2
                || words.get(1).is_some_and(|w| episode_title_is_metadata(w))
                || words.get(1).is_some_and(|w|
                    !w.chars().any(|c| c.is_lowercase())))
        {
            continue;
        }
        if words.len() == 1 && (first.chars().count() < 3
            || !first.chars().any(|c| c.is_lowercase())) {
            continue;
        }
        // Standalone codec/channel fragments are often numeric after a dot.
        if !words.iter().any(|w| w.chars().any(|c| c.is_alphabetic())) { continue; }
        let title = words.join(" ").trim_end_matches('-').trim().to_owned();
        if !title.is_empty() { return Ok(Some(title)); }
    }
    Ok(None)
}


// Torrentio-inspired fixes: normalize only unambiguous Unicode confusables
// in technical release coordinates, leaving film/anime title text untouched.
static CYRILLIC_EPISODE_E_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(s[0-9]{1,3})[Ее](?=[0-9])")
        .expect("valid Cyrillic E release coordinate")
});
static CYRILLIC_RESOLUTION_P_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(480|576|720|1080|2160)[рР]")
        .expect("valid Cyrillic p resolution marker")
});
/// Season and episode words the generated handlers do not know as a pair.
/// "Season", "Temporada" and "Saison" have their own handlers.
macro_rules! foreign_season { () => {
    "(?:se|staffel|stagione|seizoen|sezon|s[äa]song|sesong|sæson|kausi|сезон)"
}}
macro_rules! foreign_episode { () => {
    "(?:folgen?|episod(?:e|es|io|i)|puntat[ae]|afl(?:evering(?:en)?)?|odcin(?:ek|ki)|avsnitt|afsnit|jakso|b[öo]l[üu]m|серия|серии)"
}}
/// "Staffel 2 Folge 3", "2. Staffel Folge 3", "2. Sezon 3. Bölüm".
static FOREIGN_SEASON_EPISODE_RE: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(concat!(
    r"(?i)(^|[ ._\-(\[])(?:", foreign_season!(), r"[ ._:-]*([0-9]{1,2})|([0-9]{1,2})[ ._-]*", foreign_season!(),
    r")[ ._:,/|-]+(?:", foreign_episode!(), r"[ ._:-]*([0-9]{1,4})|([0-9]{1,4})[ ._-]*", foreign_episode!(),
    r")($|[^[:alnum:]])"
)).expect("valid foreign season and episode words"));
/// "Dark Staffel 2" without an episode; a pack such as "Staffel 1-3" keeps its own text.
static FOREIGN_SEASON_RE: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(
    r"(?i)([ ._\-(\[])(?:staffel|stagione|seizoen|s[äa]song|sesong|sæson|kausi)[ ._-]*([0-9]{1,2})($|[ ._]*[^0-9 ._&+~–-]|[ ._]*$)"
).expect("valid foreign season word"));
/// "Pt 2" / "Pt. II". Upper-case "PT" is the Portuguese language tag, and
/// "Pt 5.1" is a number of audio channels.
static PART_ABBREVIATION_RE: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(
    r"([ ._])[Pp]t[ ._]{0,2}([1-9]|I{1,3}|IV|V)($|[^[:alnum:].]|\.(?:[^0-9]|[0-9]{2}|$))"
).expect("valid part abbreviation"));
/// Spellings the generated handlers misread, each with its usual form.
static RELEASE_SPELLINGS: Lazy<Vec<(regex::Regex, &str)>> = Lazy::new(|| [
    // "1×02"
    (r"([0-9])×([0-9])", "${1}x${2}"),
    // "AC3 5.1x2" is two audio tracks, not S01E02.
    (r"([0-9]\.[0-9])x[0-9]\b", "${1}"),
    // "S 01"
    (r"([ ._])S ([0-9]{2})\b", "${1}S${2}"),
    // "S01 To S03"
    (r"(?i)\b(S[0-9]{1,2}) to (S[0-9]{1,2})\b", "${1}-${2}"),
    // "S01.1080.x264": a resolution without its p
    (r"(?i)([ ._](?:480|720|1080|2160))([ ._](?:x26|h[ .]?26|web|blu|hdtv))", "${1}p${2}"),
    // "2nd Season 05", "Season 2 01-12"
    (r"(?i)([ ._])(?:([1-9])(?:st|nd|rd|th)[ ._]season|season[ ._]([0-9]{1,2}))[ ._]+([0-9]{2}|[0-9]{1,3}-[0-9]{2,3})(v[0-9])?([ ._]*(?:$|[\[(]|\.?(?:mkv|mp4|avi)\b|(?:480|540|720|1080|2160)p))",
        "${1}S${2}${3}E${4}${5}${6}"),
    // "S01 EP(01-08)", "Season 05 Ep(01-10)"
    (r"(?i)\b(?:s|season[ ._])([0-9]{1,2})[ ._-]+eps?[ ._]*\(([0-9]{1,3})[ ]?-[ ]?([0-9]{1,3})\)", "S${1}E${2}-${3}"),
    // "S2E1-4 of 10", "Серии: 5 из 20"
    (r"(?i)(\bS[0-9]{1,2}E[0-9]{1,3}(?:-E?[0-9]{1,3})?|сери[ия][: ]+[0-9]{1,3}(?:-[0-9]{1,3})?)[ ._]+(?:of|из)[ ._]+(?:[0-9]{1,3}|xx)\b", "${1}"),
    // Spanish "Tem.1 [Cap.102]"
    (r"(?i)([ ._-])tem\.[ ]?([0-9]{1,2})\b", "${1}Temporada ${2}"),
    // "[第05话]", "[857集]", "[12END]", "[01-24完]"
    // ("[第62集]" stays: the Chinese path rules read that marker themselves.)
    (r"(?i)[\[【](?:第?([0-9]{1,4}(?:-[0-9]{1,4})?)[ ]?(?:[話话完]|end|fin)|([0-9]{1,4}(?:-[0-9]{1,4})?)集)[\]】]", "[${1}${2}]"),
    // "★10月新番★": the month a show started
    (r"★?[0-9]{1,2}月新番★?", ""),
    // "(Alain Cavalier, 1967)"
    (r"\([^()0-9]{3,40}(?:, | - | / )((?:19|20)[0-9]{2})\)", "(${1})"),
    // One pair of brackets around the whole name
    (r"^\[ ([^\[\]]+) \]$", "${1}"),
].into_iter().map(|(pattern, with)|
    (regex::Regex::new(pattern).expect("valid release spelling"), with)).collect());
fn normalize_release_words(raw: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(raw);
    for (pattern, replacement) in RELEASE_SPELLINGS.iter().map(|(pattern, with)| (pattern, *with)).chain([
        (&*FOREIGN_SEASON_EPISODE_RE, "${1}S${2}${3}E${4}${5}${6}"),
        (&*FOREIGN_SEASON_RE, "${1}S${2}${3}"),
        (&*PART_ABBREVIATION_RE, "${1}Part${1}${2}${3}"),
    ]) {
        if let Cow::Owned(changed) = pattern.replace(&text, replacement) {
            text = Cow::Owned(changed);
        }
    }
    text
}

/// "DDP5.1", "TrueHD 7.1", "DTS-HD.MA.5.1": the number after the point is
/// a subwoofer channel, not absolute episode 1.
static AUDIO_CHANNEL_PREFIX_RE: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(
    r"(?i)(?:^|[^a-z0-9])(?:dd[p+]?a?|e?-?ac-?3|(?:he-?)?aac|dts(?:[ ._-]?(?:hd|es|x))?(?:[ ._-]?(?:hra|ma))?|true-?hd|flac|opus|l?pcm|atmos)[ ._-]*[1-9]$"
).expect("valid audio channel prefix"));

fn normalize_release_confusables(raw: &str) -> Cow<'_, str> {
    let episode = if raw.contains(['Е', 'е']) {
        CYRILLIC_EPISODE_E_RE.replace_all(raw, "${1}E")
    } else {
        Cow::Borrowed(raw)
    };
    if episode.contains(['р', 'Р']) {
        Cow::Owned(CYRILLIC_RESOLUTION_P_RE
            .replace_all(&episode, "${1}p").into_owned())
    } else {
        episode
    }
}

// Explicit written seasons are not absolute episodes. Preserve independent
// East Asian episode hints for metadata-verified AniDB/TVDB resolution.
static EAST_ASIAN_SEASON_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"第[ \t]*([0-9０-９]{1,2}|[一二三四五六七八九十]{1,3})[ \t]*季")
        .expect("valid CJK season ordinal")
});
static RUSSIAN_SEASON_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:^|[ ._-])([1-9][0-9]?)[ ._-]*сезон(?:а|е)?[ ._-]+([1-9][0-9]{0,3})[ ._-]*(?:серия|серии|сер)\b"
    ).expect("valid Russian season/episode")
});
fn cjk_season_digit(s: &str) -> Option<i64> {
    match s {
        "" => Some(0),
        "一" => Some(1), "二" => Some(2), "三" => Some(3),
        "四" => Some(4), "五" => Some(5), "六" => Some(6),
        "七" => Some(7), "八" => Some(8), "九" => Some(9),
        _ => None,
    }
}
fn cjk_season_number(token: &str) -> Option<i64> {
    if token.chars().all(|c| c.is_ascii_digit() || ('０'..='９').contains(&c)) {
        let mut number = 0i64;
        for c in token.chars() {
            let digit = if c.is_ascii_digit() {
                (c as u32) - ('0' as u32)
            } else {
                (c as u32) - ('０' as u32)
            };
            number = number * 10 + i64::from(digit);
        }
        return (1..=99).contains(&number).then_some(number);
    }
    if let Some((tens,ones)) = token.split_once('十') {
        let a = if tens.is_empty() { 1 } else { cjk_season_digit(tens)? };
        let b = cjk_season_digit(ones)?;
        let number = a * 10 + b;
        return (1..=99).contains(&number).then_some(number);
    }
    let value = cjk_season_digit(token)?;
    (1..=99).contains(&value).then_some(value)
}
fn patch_multilingual_coordinates(
    raw: &str, translate_languages: bool, result: &mut Map<String, Value>,
) -> Result<(), ParseError> {
    if raw.contains('季')
        && let Some(caps) = EAST_ASIAN_SEASON_RE.captures(raw)
            .map_err(|e| ParseError::Regex(e.to_string()))?
        && let Some(value) = caps.get(1).and_then(|m| cjk_season_number(m.as_str()))
        && result.get("seasons").and_then(Value::as_array).is_none_or(Vec::is_empty)
    {
        result.insert("seasons".into(), json!([value]));
        if let Some(marker) = caps.get(0)
            && result.get("title").and_then(Value::as_str)
                .is_some_and(|title| title.contains('第'))
        {
            set_title_from_release_prefix(raw, marker.start(), translate_languages, result)?;
        }
    }
    // "第二季 第3集": an episode directly after its season belongs to it.
    static CJK_SEASON_EPISODE_RE: Lazy<regex::Regex> = Lazy::new(|| regex::Regex::new(
        "季[ ._]*第[ ]*([0-9]{1,4})[ ]*[集話话]").expect("valid CJK season and episode"));
    if let Some(caps) = CJK_SEASON_EPISODE_RE.captures(raw)
        && let Ok(episode) = caps[1].parse::<i64>()
        && result.get("episodes").and_then(Value::as_array).is_none_or(Vec::is_empty)
    {
        result.insert("episodes".into(), json!([episode]));
    }
    if raw.contains("сезон") || raw.contains("Сезон") {
        for caps in RUSSIAN_SEASON_EPISODE_RE.captures_iter(raw) {
            let caps = caps.map_err(|e| ParseError::Regex(e.to_string()))?;
            let (Some(season),Some(episode)) = (
                caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()),
                caps.get(2).and_then(|m| m.as_str().parse::<i64>().ok()),
            ) else { continue };
            if !(1..=99).contains(&season) || !(1..=9999).contains(&episode) {
                continue;
            }
            if result.get("seasons").and_then(Value::as_array).is_none_or(Vec::is_empty) {
                result.insert("seasons".into(), json!([season]));
            }
            if result.get("episodes").and_then(Value::as_array).is_none_or(Vec::is_empty) {
                result.insert("episodes".into(), json!([episode]));
            }
            if let Some(marker) = caps.get(0)
                && result.get("title").and_then(Value::as_str)
                    .is_some_and(|title| title.contains("сезон") || title.contains("Сезон"))
            {
                set_title_from_release_prefix(raw, marker.start(), translate_languages, result)?;
            }
            break;
        }
    }
    Ok(())
}

// 12.5 may be an extra anime recap, not episode 12 itself. Keep the
// integer coordinate and expose a descriptive flag, never synthesize ASIDs.
static MARKED_HALF_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:^|[^a-z0-9])(?:s[0-9]{1,3}[ ._-]*e|ep(?:isode)?[ ._-]*|e)(0*[1-9][0-9]{0,3})\.5(?:v[1-9][0-9]?)?(?=$|[ ._\]\)\[(])"
    ).expect("valid marked half episode")
});
static FANSUB_HALF_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:^|[ ._\[(\-])([0-9]{1,4})\.5(?:v[1-9][0-9]?)?(?=$|[ ._\]\)\[(])"
    ).expect("valid fansub half episode")
});
static EXPLICIT_EPISODE_SHAPE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[^a-z0-9])s[0-9]{1,3}[ ._-]*e[0-9]{1,4}|(?:^|[^a-z0-9])[0-9]{1,2}[xх][0-9]{1,4}")
        .expect("valid explicit episode guard")
});
fn half_episode_tail_is_release_metadata(raw: &str) -> bool {
    let suffix = raw.trim_start_matches(|c: char|
        matches!(c, ' ' | '.' | '_' | '-' | '\t'));
    if suffix.is_empty() || suffix.starts_with(['[', '(', '{']) {
        return true;
    }
    let first = suffix.split(|c: char| !c.is_ascii_alphanumeric())
        .next().unwrap_or_default().to_ascii_lowercase();
    // If a .5 is followed by a prose episode title ("5 Ways", "5-Year
    // Storm", "5.00 P.M."), it is not a fractional coordinate.
    [
        "mkv","mp4","avi","ts","m2ts","webm","wmv","flv","1080p",
        "720p","2160p","480p","576p","4k","hevc","avc","x264",
        "x265","h264","h265","av1","bdrip","bluray","webrip",
        "webdl","web","vostfr","vosta","english","subfrench",
        "subbed","dubbed","subs","multi","dual","flac","aac",
        "opus","dts","ddp","hdr","dv","bd","remux","proper",
    ].contains(&first.as_str())
}

fn patch_half_episode(raw: &str, translate_languages: bool, result: &mut Map<String, Value>) -> Result<(), ParseError> {
    if !raw.contains(".5") { return Ok(()); }
    let current = result.get("episodes").and_then(Value::as_array)
        .and_then(|eps| (eps.len() == 1).then(|| eps[0].as_i64()).flatten());
    for caps in MARKED_HALF_EPISODE_RE.captures_iter(raw) {
        let caps = caps.map_err(|e| ParseError::Regex(e.to_string()))?;
        let Some(number) = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()) else {
            continue;
        };
        if current.is_some_and(|existing| existing != number)
            && EXPLICIT_EPISODE_SHAPE_RE.is_match(raw)
                .map_err(|e| ParseError::Regex(e.to_string()))?
        {
            continue;
        }
        let Some(marker) = caps.get(0) else { continue };
        if !half_episode_tail_is_release_metadata(&raw[marker.end()..]) {
            continue;
        }
        if current.is_none() && result.get("episodes").and_then(Value::as_array)
            .is_some_and(|eps| !eps.is_empty())
        {
            continue;
        }
        if current != Some(number) { result.insert("episodes".into(), json!([number])); }
        result.insert("half_episode".into(), json!(true));
        return Ok(());
    }
    // Unmarked N.5 is ambiguous: accept only fansub [Group] contexts with
    // a previously resolved matching integer episode and no SxxExx marker.
    if !raw.trim_start().starts_with('[')
        || EXPLICIT_EPISODE_SHAPE_RE.is_match(raw)
            .map_err(|e| ParseError::Regex(e.to_string()))?
    {
        return Ok(());
    }
    for caps in FANSUB_HALF_EPISODE_RE.captures_iter(raw) {
        let caps = caps.map_err(|e| ParseError::Regex(e.to_string()))?;
        let (Some(found),Some(number)) = (
            caps.get(1),
            caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()),
        ) else { continue };
        // A bare bracketed anime fractional episode may have been parsed
        // incorrectly as season=09, episode=5. "[09.5]" is one token.
        let bracketed = found.start() > 0
            && raw.as_bytes()[found.start() - 1] == b'['
            && caps.get(0).is_some_and(|m|
                raw.get(m.end()..).is_some_and(|s| s.starts_with(']')));
        if number == 0 || (current.is_some_and(|episode| episode != number) && !bracketed) {
            continue;
        }
        let before = &raw[..found.start()];
        let unparsed = current.is_none();
        if unparsed {
            // A bracketed fansub release's explicit "Title - 12.5v2"
            // can supply the missing integer coordinate. A bare "2.5"
            // inside the title ("2.5 Dimensional Seduction") cannot.
            if result.get("episodes").and_then(Value::as_array)
                .is_some_and(|eps| !eps.is_empty())
                || !before.trim_end().ends_with('-')
                || before.chars().filter(|c| c.is_alphabetic()).count() < 3
            {
                continue;
            }
        }
        let last_word = before
            .split(|c: char| !c.is_alphanumeric())
            .rfind(|word| !word.is_empty()).unwrap_or_default();
        if ["imdb","rating","version","v","audio","size","season",
            "sezon","volume","vol","part","chapter","codec","ddp",
            "aac","dts","hdr","bluray","web","webdl","1080p","720p","2160p"]
            .iter().any(|word| last_word.eq_ignore_ascii_case(word))
        {
            continue;
        }
        if unparsed {
            result.insert("episodes".into(), json!([number]));
            if !bracketed {
                set_title_from_release_prefix(
                    raw, found.start(), translate_languages, result,
                )?;
            }
        } else if current != Some(number) && bracketed {
            result.insert("episodes".into(), json!([number]));
        }
        if bracketed && result.get("seasons") == Some(&json!([number]))
            && !raw.to_ascii_lowercase().contains("season")
            && !EXPLICIT_EPISODE_SHAPE_RE.is_match(raw)
                .map_err(|e| ParseError::Regex(e.to_string()))?
        {
            result.insert("seasons".into(), json!([]));
        }
        result.insert("half_episode".into(), json!(true));
        return Ok(());
    }
    Ok(())
}


// A trailing number without a dash ("Stone Ocean 27") is ambiguous: it
// may belong to a film/series title. Never add canonical episodes here.
// Instead, expose an *unverified* candidate to the metadata matcher, which
// accepts it only after an exact, unambiguous anime title association.
static BARE_ANIME_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(.+?)[ ._]+(0*[1-9][0-9]{0,4})(?:\.(?:mkv|mp4|avi|m4v|webm|ts|m2ts))?$"
    ).expect("valid bare final anime episode pattern")
});
// A fansub leaf often has an absolute episode followed by its episode title
// or release metadata: "Bleach - 295 - Title" / "Bleach - 215 (BD)".
// It is only a candidate until a unique AniDB-linked title is verified.
static DASH_ANIME_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^(.+?)[ ._]+-[ ._]+(0*[1-9][0-9]{0,4})(?=$|[ ._\[(])")
        .expect("valid dash anime episode pattern")
});
// Fansub leaves also write the episode without a dash, directly before the
// first technical tag: "[Group] Title 12 [CRC].mkv", "Title_07_(HD.720p)",
// "Title!-05.mp4". Sequel numbers are unpadded single digits ("Title 2"),
// so require two to four digits, and never a number followed by a year.
// Dotted scene names ("show.0202.720p") and dated releases are excluded.
static TAGGED_ANIME_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        // Space/underscore separated: two to four digits. Glued with a
        // hyphen: exactly two, so product codes ("ABCD-985") are excluded.
        r"(?i)^(.+?)(?:[ _]+(0[0-9]{1,3}|[1-9][0-9]{1,3})|(?<=[\p{Ll}!?])-(0[0-9]|[1-9][0-9]))(?:v[0-9])?",
        r"(?=[ ._]*[\[(](?!(?:19|20)[0-9]{2}[)\]])",
        r"|[ ._]+(?:(?:480|540|576|720|1080|2160)p|vostfr|vosta|hd|sd|bd|web|dvd|raw)(?:$|[^a-z0-9])",
        r"|[ ._]*(?:[ .](?:mkv|mp4|avi|m4v|webm|ts))?$)"
    )).expect("valid tagged anime episode pattern")
});
static PACK_SEASON_SUFFIX_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:^|[ ._-])s0?([1-9][0-9]?)[ ._-]*$")
        .expect("valid anime pack season suffix")
});
// A local S2/P2 marker is not itself an IMDb season. The matcher may
// reinterpret it only after a unique AniDB *part* alias and its crosswalk
// prove a corresponding global season / episode. Keep original coordinates.
static LOCAL_ANIME_PART_MARKER_RE:Lazy<regex::Regex>=Lazy::new(||{
    regex::Regex::new(
        r"(?i)(?:^|[ ._-])(?P<kind>[sp])0*(?P<n>[1-9][0-9]?)(?:e(?P<ep>[0-9]{1,4})|$|[ ._\[(])"
    ).expect("valid bounded anime S/P marker")
});
fn local_anime_part_candidate(raw:&str)->Option<Value>{
    // Cheap linear prefilter: most release names contain an S or P but
    // almost none contain an immediately numbered S/P marker.
    if !raw.as_bytes().windows(2).any(|pair|
        matches!(pair[0],b's'|b'S'|b'p'|b'P') && pair[1].is_ascii_digit()) {
        return None;
    }
    for caps in LOCAL_ANIME_PART_MARKER_RE.captures_iter(raw){
        let prefix=raw.get(..caps.get(0)?.start())?
            .trim_end_matches(|c:char|c.is_whitespace()||matches!(c,'.'|'_'|'-'));
        let title=if prefix.starts_with('['){
            prefix.split_once(']')?.1.trim()
        }else{prefix};
        // Reject bare/technical folder titles before the matcher pays for an
        // exact alias lookup; never concatenate unrelated path components.
        if title.chars().filter(|c|c.is_alphabetic()).count()<7
            || title.contains(['/', '\\']) {
            continue;
        }
        let title=clean_title(title);
        if title.is_empty(){continue;}
        let local=caps.name("n")?.as_str().parse::<i64>().ok()?;
        let marker=caps.name("kind")?.as_str().to_ascii_uppercase();
        let episode=caps.name("ep").and_then(|m|m.as_str().parse::<i64>().ok());
        return Some(json!({"title":title,"local":local,
            "marker":marker,"episode":episode,"verified":false}));
    }
    None
}

// East Asian fansub names put every field in its own bracket:
// "[Group][Title][14][1080p]". The generic handlers already read the number
// as the episode; mark it as a fansub absolute candidate so the matcher can
// verify it like "[Group] Title - 14".
static BRACKETED_ANIME_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(?:[\[【][^\]】\r\n]{1,64}[\]】])[^\[\]]{0,24}\[[^\[\]\r\n]{2,96}\]\[(0?[1-9]|[1-9][0-9]{1,3})(?:v[0-9])?\](?:\[|$)")
        .expect("valid bracketed anime episode pattern")
});
fn bracketed_anime_episode_candidate(raw:&str,result:&Map<String,Value>)->Option<Value>{
    if result.get("seasons").and_then(Value::as_array).is_some_and(|a|!a.is_empty())
        || result.contains_key("episode_start"){return None;}
    let episodes=result.get("episodes").and_then(Value::as_array)?;
    let [only]=episodes.as_slice() else{return None};
    let episode=only.as_i64()?;
    let caps=BRACKETED_ANIME_EPISODE_RE.captures(raw).ok()??;
    if caps.get(1)?.as_str().parse::<i64>().ok()!=Some(episode){return None;}
    let title=result.get("title").and_then(Value::as_str)?.trim();
    if title.chars().filter(|c|c.is_alphabetic()).count()<4{return None;}
    Some(json!({"title":title,"episode":episode,"numbering":"absolute",
        "verified":false,"bracketed":true}))
}

fn unmarked_single_anime_episode_candidate(
    raw: &str, result: &Map<String, Value>, translate_languages: bool,
) -> Result<Option<Value>, ParseError> {
    if result.get("seasons").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
        || result.get("episodes").and_then(Value::as_array).is_some_and(|a| a.len() > 1)
        || result.contains_key("episode_start")
        || EXPLICIT_EPISODE_SHAPE_RE.is_match(raw)
            .map_err(|e| ParseError::Regex(e.to_string()))?
    {
        return Ok(None);
    }
    // A generic handler may already have guessed the bare episode. Retain
    // the verified-absolute hint so a parent "Season 14" cannot turn
    // "Bleach - 295" into invalid season-relative episode 295.
    let mut tagged=false;
    let caps = if let Some(caps) = DASH_ANIME_EPISODE_RE.captures(raw)
        .map_err(|e| ParseError::Regex(e.to_string()))? {
        caps
    } else if let Some(caps) = BARE_ANIME_EPISODE_RE.captures(raw)
        .map_err(|e| ParseError::Regex(e.to_string()))? {
        caps
    } else if result.get("episodes").and_then(Value::as_array)
        .is_none_or(|episodes|episodes.is_empty())
        && result.get("year").is_none()
        && result.get("date").is_none()
        && let Some(caps) = TAGGED_ANIME_EPISODE_RE.captures(raw)
            .map_err(|e| ParseError::Regex(e.to_string()))? {
        tagged=true;
        caps
    } else { return Ok(None); };
    let (Some(prefix),Some(number)) = (caps.get(1), caps.get(2).or(caps.get(3))) else {
        return Ok(None);
    };
    let Some(episode) = number.as_str().parse::<i64>().ok() else {
        return Ok(None);
    };
    if (1900..=2100).contains(&episode) || [480,576,720,1080,1440,2160,4320].contains(&episode) {
        return Ok(None);
    }
    let name = prefix.as_str().trim_end_matches([' ', '.', '_', '-']);
    if name.is_empty() || name.chars().filter(|c| c.is_alphabetic()).count() < 4
        || (episode <= 2 && AUDIO_CHANNEL_PREFIX_RE.is_match(name))
        || name.split_whitespace().next_back().is_some_and(|w|
            ["season","seasons","vol","volume","part","parts","chapter",
             "chap","disc","disk","cd","film","movie","year","episode",
             "ep","special","ova","oav","oad","ona"].iter()
                .any(|token|w.eq_ignore_ascii_case(token)))
    {
        return Ok(None);
    }
    // There is no additional regex scan or metadata lookup for ordinary
    // names; parse the prefix only after a cheap trailing-number candidate.
    let mut title = engine_parse(name,translate_languages)?
        .get("title").and_then(Value::as_str).unwrap_or(name).trim().to_owned();
    // The generic title stops at " - ". Keep a named arc/part that follows
    // it ("Title - Arc 20 [tags]"): the matcher needs the exact AniDB alias.
    let spaced=name.replace('_'," ");
    let unbracketed=spaced.rsplit(']').next().unwrap_or(&spaced).trim();
    if tagged
        && let Some(rest)=unbracketed.strip_prefix(title.as_str())
        && let Some(part)=rest.strip_prefix(" - ")
        && part.chars().filter(|c|c.is_alphabetic()).count()>=3
        && !part.contains(['[','(','/'])
    {
        title=unbracketed.to_owned();
    }
    if title.chars().filter(|c| c.is_alphabetic()).count() < 4 {
        return Ok(None);
    }
    Ok(Some(json!({"title":title,"episode":episode,
        "numbering":"absolute","verified":false})))
}

// Bracketed fansub names can contain named anime arcs/parts separated by
// " - ". A generic release-group or episode handler may truncate that suffix
// while extracting the final " - 02". Recover the complete release title
// from the bounded original prefix, without changing coordinate semantics:
// bare anime ordinals still require metadata verification by the matcher.
fn preserve_fansub_part_title(
    raw: &str,
    result: &mut Map<String, Value>,
) -> Result<(), ParseError> {
    if !raw.starts_with('[')
        || !raw.contains(" - ")
        || result.contains_key("episode_start")
        || result.get("seasons").and_then(Value::as_array)
            .is_some_and(|seasons| !seasons.is_empty())
    {
        return Ok(());
    }
    let Some(caps) = DASH_ANIME_EPISODE_RE.captures(raw)
        .map_err(|e| ParseError::Regex(e.to_string()))?
    else {
        return Ok(());
    };
    let (Some(prefix), Some(episode)) = (caps.get(1), caps.get(2)) else {
        return Ok(());
    };
    let Some((group, release_name)) = prefix.as_str()
        .strip_prefix('[')
        .and_then(|text| text.split_once(']'))
    else {
        return Ok(());
    };
    if group.trim().len() < 2 {
        return Ok(());
    }
    let release_name = release_name.trim_matches(|c: char|
        c.is_whitespace() || matches!(c, '.' | '_'));
    let Some((base, part)) = release_name.rsplit_once(" - ") else {
        return Ok(());
    };
    // The part must be text, not another number, an episode range, or an
    // SxxExx/season marker. This keeps ordinary packs and TV coordinates on
    // their existing parsing path.
    if base.chars().filter(|c| c.is_alphabetic()).count() < 4
        || part.chars().filter(|c| c.is_alphabetic()).count() < 3
        || part.contains(['[', ']', '/', '\\'])
        || EXPLICIT_EPISODE_SHAPE_RE.is_match(release_name)
            .map_err(|e| ParseError::Regex(e.to_string()))?
    {
        return Ok(());
    }
    let Some(number) = episode.as_str().parse::<i64>().ok() else {
        return Ok(());
    };
    if result.get("episodes").and_then(Value::as_array)
        .is_some_and(|episodes| !episodes.is_empty()
            && (episodes.len() != 1 || episodes[0].as_i64() != Some(number)))
    {
        return Ok(());
    }
    let title = clean_title(release_name);
    if title.is_empty() {
        return Ok(());
    }
    result.insert("title".into(), json!(title));
    // The unverified absolute-episode candidate must name the same complete
    // anime part as the public title, or strict AniDB identity checks would
    // still search for the wrong series.
    if let Some(Value::Object(hint)) = result.get_mut("anime_episode_candidate")
        && hint.get("episode").and_then(Value::as_i64) == Some(number)
    {
        hint.insert("title".into(), json!(title));
    }
    Ok(())
}

// The upstream parser mutates its working title as handlers run. Some
// episode/season markers can consume the trailing file suffix before the
// native extension handler executes. Recover only known suffixes from the
// original path component, using the EXACT bundled extension handler as the
// authority instead of maintaining an independent allowlist.
static SOURCE_EXTENSION_RE:Lazy<regex::Regex>=Lazy::new(||{
    let catalogue:Value=serde_json::from_str(HANDLERS_JSON)
        .expect("bundled parser handlers JSON");
    let pattern=catalogue["handlers"].as_array()
        .expect("bundled handler array").iter()
        .find(|entry|entry["name"]=="extension" &&entry["kind"]=="regex")
        .and_then(|entry|entry["pattern"].as_str())
        .expect("native extension handler pattern");
    regex::RegexBuilder::new(pattern).case_insensitive(true).build()
        .expect("native extension matcher is Rust-regex compatible")
});

// Subtitle-release tags occurring after an explicit SxxEyy are never
// part of the series title. Some upstream group/codec removals can leave a
// partially truncated release suffix in "title"; recover the title prefix
// from the explicit coordinate, without modifying episode_title or the
// separately parsed release metadata.
static TITLE_TAIL_SUBTITLE_TAG_RE:Lazy<regex::Regex>=Lazy::new(||{
    regex::Regex::new(r"(?i)(?:^|[._ -])(?:fastsub|vostfr|vosta|softsub|hardsub)(?:$|[._ -])")
        .expect("valid subtitle release marker")
});

// TheTVDB/Kodi catalogue individual extras as season 0. NCOP/NCED are
// creditless anime opening/ending extras, not ordinary season episodes.
// Recognize release
// *markers*, not loose substrings in titles: "Special Ops" and "Special
// Edition" are not evidence of a special episode. A bare ONA is a delivery
// format and may denote an entire regular series, so require "ONA Special".
static SPECIAL_RELEASE_MARKER_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(
        r"(?i)(?:^|[ ._\[(-])(?P<tag>ova|oav|oad|omake|ncop|nced|specials?|bonus[ ._-]+(?:episode|ep)|extra[ ._-]+(?:episode|ep|special)|unaired(?:[ ._-]+(?:episode|ep|pilot))?|pilot[ ._-]+episode|webisode|picture[ ._-]+drama|recap[ ._-]+special|behind[ ._-]+the[ ._-]+scenes|one[ ._-]+shot|ona[ ._-]+special|sp[ ._-]*[0-9]{1,3})(?:$|[ ._\])(-])|\[(?P<bracket_sp>sp)\]"
    ).expect("valid special episode release markers")
});
static SPECIAL_BATCH_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(
        r"(?i)(?:^|[ ._\[(-])(?:e(?:p(?:isode)?)?[ ._-]*)?[0-9]{1,4}[ ._-]*(?:-|~|to)[ ._-]*(?:e(?:p(?:isode)?)?[ ._-]*)?[0-9]{1,4}(?:$|[ ._\])(-])"
    ).expect("valid special episode batch guard")
});
static SPECIAL_PACK_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(r"(?i)(?:^|[ ._\[(-])(?:complete|batch|collection|season[ ._-]*[0-9]{1,3})(?:$|[ ._\])(-])")
        .expect("valid standalone OVA pack guard")
});

/// Returns the release keyword and its byte offset. Parsing a keyword does
/// not manufacture a TVDB special episode number or an AniDB crosswalk.
fn standalone_special_marker(raw:&str, result:&Map<String,Value>) -> Option<(String,usize)> {
    if result.get("seasons").and_then(Value::as_array).is_some_and(|seasons|
        seasons.iter().any(|season|season.as_i64().is_some_and(|s|s>0))) {
        // Explicit S01E02/Season 1 outranks a vague extra/OVA annotation.
        return None;
    }
    if result.get("episode_count").and_then(Value::as_i64).is_some_and(|n|n>1)
        || result.contains_key("anime_episode_range_candidate")
    {
        // "Episodes 01-12 + OVA" describes a collection, not one special.
        return None;
    }
    // The overwhelmingly common non-special release takes one regex pass,
    // without paying for a second range/pack scan.
    for captures in SPECIAL_RELEASE_MARKER_RE.captures_iter(raw) {
        let marker=captures.name("tag").or_else(||captures.name("bracket_sp"))?;
        let kind=marker.as_str().to_ascii_lowercase();
        if SPECIAL_BATCH_RE.is_match(raw) {return None;}
        if SPECIAL_PACK_RE.is_match(raw) &&
            matches!(kind.as_str(),"ova"|"oav"|"oad") {
            continue;
        }
        if kind=="special" {
            let before=raw[..marker.start()].trim_matches(|c:char|
                matches!(c,' '|'.'|'_'|'-'|'['|'('|')'));
            let after=raw[marker.end()..].trim_start_matches(|c:char|
                matches!(c,' '|'.'|'_'|'-'|']'|')'|'('|'['));
            // A generic English adjective in a work's name must not become
            // season zero. "Show Special", "Show Special E01" and technical
            // suffixes are release labels; "Special Ops" is not.
            let next=after.split(|c:char|!c.is_ascii_alphanumeric())
                .next().unwrap_or_default().to_ascii_lowercase();
            // A movie literally named "The Special" normally has its
            // production year immediately after the title. Do not interpret
            // that year as a numbered TV special: Show.Special.E03 remains
            // a special, while The.Special.2020.HDRip remains a film title.
            if result.get("year").and_then(Value::as_i64)
                .is_some_and(|year|next.parse::<i64>().ok()==Some(year))
                && result.get("episodes").and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
            {
                continue;
            }
            let technical=next.is_empty() || next.bytes().next()
                .is_some_and(|first|first.is_ascii_digit())
                || next.starts_with('e') && next[1..].bytes().next()
                    .is_some_and(|first|first.is_ascii_digit())
                || matches!(next.as_str(),
                    "episode"|"ep"|"web"|"webdl"|"webrip"|"bluray"|"bdrip"|
                    "hdtv"|"mkv"|"avi"|"mp4"|"hevc"|"x264"|"x265"|
                    "dubbed"|"subbed"|"multi"|"bd"|"dvd"|"remux");
            if (!before.chars().any(char::is_alphabetic) && !after.is_empty())
                || !technical {
                continue;
            }
        }
        return Some((kind,marker.start()));
    }
    None
}

// Different episode leaves in a torrent commonly share the same ancestor
// components. Cache each independent component briefly so siblings do not
// re-run the full native regex catalogue for their shared folder names.
// A new handler patch generation invalidates cached component parses.
static PATH_COMPONENT_CACHE:std::sync::OnceLock<Mutex<HashMap<
    (String,bool),(u64,std::time::Instant,Arc<Map<String,Value>>)
>>>=std::sync::OnceLock::new();
fn cached_path_component(raw:&str,translate_languages:bool)
    ->Result<Map<String,Value>,ParseError>{
    let revision=||handler_patch_revision()^title_exception_revision();
    let generation=revision();
    let key=(raw.to_owned(),translate_languages);
    let cache=PATH_COMPONENT_CACHE.get_or_init(||Mutex::new(HashMap::new()));
    // Copy only the Arc under the global cache lock, not the nested JSON
    // map. The regex generation is rechecked *after* releasing the lock.
    let cached=cache.try_lock().ok().and_then(|guard|{
        guard.get(&key)
            .filter(|(saved,at,_)|
                *saved==generation
                &&at.elapsed()<std::time::Duration::from_secs(30))
            .map(|(_,_,value)|Arc::clone(value))
    });
    if let Some(value)=cached {
        if revision()==generation{return Ok((*value).clone());}
    }
    let result=parse_path_component(raw,translate_languages)?;
    let cache_copy=Arc::new(result.clone());
    if revision()==generation {
        if let Ok(mut guard)=cache.try_lock(){
            const MAX_COMPONENTS:usize=2048;
            if guard.len()>=MAX_COMPONENTS{
                guard.retain(|_,(rev,at,_)|
                    *rev==generation&&at.elapsed()<std::time::Duration::from_secs(30));
            }
            if guard.len()>=MAX_COMPONENTS{
                if let Some(oldest)=guard.iter().min_by_key(|(_,(_,at,_))|*at)
                    .map(|(key,_)|key.clone()){guard.remove(&oldest);}
            }
            guard.insert(key,(generation,std::time::Instant::now(),cache_copy));
        }
    }
    Ok(result)
}

// Publisher/download banners can occur before a show's actual title,
// or be the entire media filename. Only complete leading bracket blocks
// containing a URL are stripped; fansub groups and legitimate Chinese
// titles are not advertisements. Retain the original input for metadata.
static BANNER_DOMAIN_RE:Lazy<regex::Regex>=Lazy::new(||regex::Regex::new(
    r"(?i)(?:^|[^a-z0-9_-])(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+(?:com|org|net|ms|tv|mx|co|party|vip|nu|pics|cc|pl|cz|nz|my|im|ws|ph|eu|pw|be|vc|red|info|lol|pe|xyz|re|site|to|biz|onl|vg|ps|me|io)(?:$|[^a-z0-9_-])"
).expect("bounded publisher domain grammar"));
fn release_without_leading_site_banners(raw:&str)->Option<&str>{
    let mut remaining=raw.trim_start();
    let mut removed=false;
    loop {
        // Separators may join several advertisements. Skip them only
        // after verifying that the next block is another complete banner.
        let candidate=if removed {
            remaining.trim_start_matches(|c:char|c.is_whitespace()||matches!(c,'.'|'_'|'-'))
        }else{remaining};
        let (open,close)=if candidate.starts_with('【'){('【','】')}
            else if candidate.starts_with('['){('[',']')}
            else {break};
        let Some(rest)=candidate.strip_prefix(open) else {break};
        let Some(end)=rest.find(close) else {break};
        let content=&rest[..end];
        if !contains_ascii_fold(content,"www.")
            && !contains_ascii_fold(content,"https://")
            && !contains_ascii_fold(content,"http://")
            && !(content.contains('.')&&BANNER_DOMAIN_RE.is_match(content))
        {break;}
        remaining=rest[end+close.len_utf8()..].trim_start();
        removed=true;
    }
    removed.then_some(remaining)
}

/// "[51 of 74]" / "(3 из 12)": on a torrent title it is a pack of episodes
/// 1-51 out of 74 (the parse-torrent-title rule), but a single video file is
/// episode 51 of 74. Only a component with a video extension whose parsed
/// episodes are exactly 1..=X from that marker is narrowed to X.
static X_OF_Y_RE:Lazy<regex::Regex>=Lazy::new(||{
    regex::Regex::new(r"(?i)[\[(][\s_]*(\d{1,4})[\s_]+(?:of|из|iz)[\s_]+(\d{1,4})[\s_]*[\])]")
        .expect("valid regex")
});
const VIDEO_FILE_EXTENSIONS:&[&str]=&[
    "mkv","mp4","m4v","avi","mov","wmv","webm","ts","m2ts","mpg","mpeg","flv","ogm","divx","rmvb","3gp",
];

fn single_file_x_of_y_episode(raw:&str,result:&mut Map<String,Value>){
    let video_file=result.get("extension").and_then(Value::as_str)
        .is_some_and(|ext|VIDEO_FILE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()));
    if !video_file{return;}
    let Some(caps)=X_OF_Y_RE.captures(raw) else{return};
    let (Some(episode),Some(total))=(
        caps.get(1).and_then(|m|m.as_str().parse::<i64>().ok()),
        caps.get(2).and_then(|m|m.as_str().parse::<i64>().ok()))
    else{return};
    if episode<1 || episode>total{return;}
    let expanded=result.get("episodes").and_then(Value::as_array).is_some_and(|episodes|
        episodes.len()==episode as usize
            && episodes.iter().enumerate().all(|(i,value)|value.as_i64()==Some(i as i64+1)));
    if expanded{
        result.insert("episodes".into(),json!([episode]));
    }
}

// Parse each directory entry independently. The path-level merge below
// never concatenates release names (which could confuse episode coordinates).
fn parse_path_component(raw: &str, translate_languages: bool) -> Result<Map<String,Value>,ParseError> {
    // Learning and replay must see the handlers' own reading.
    if !CANONICAL_ONLY.with(Cell::get) && !CAPTURE_ALL_MATCHES.with(Cell::get)
        && REPLAY_ENGINE.with(|slot|slot.borrow().is_none())
        && let Some(parsed)=title_exception::parse_active(raw,translate_languages)?
    {
        return Ok(parsed);
    }
    let original_raw = raw;
    let normalized = normalize_release_confusables(raw);
    let release = normalized.as_ref();
    // Identify a collection's YYYY-YYYY range before running any episode
    // handler. Otherwise year extraction may leave "-1983" behind as E1983.
    let protected_years=collection_year_span_with_offset(release)
        .filter(|(_,_,start,_)|release[..*start].chars().any(char::is_alphabetic));
    let masked=protected_years.map(|(_,_,start,end)|{
        let mut clean=String::with_capacity(release.len());
        clean.push_str(&release[..start]);
        clean.extend(std::iter::repeat_n(' ',end-start));
        clean.push_str(&release[end..]);
        clean
    });
    let raw=masked.as_deref().unwrap_or(release);
    let mut result=engine_parse(raw,translate_languages)?;
    if let Some(content)=release_without_leading_site_banners(raw){
        // Recover the title from the actual release. Publisher words can
        // also establish a fake boundary that turns It into iTunes; recheck
        // only that ambiguous network value. Other original metadata stays.
        let clean=engine_parse(content,translate_languages)?;
        if result.get("network").and_then(Value::as_str)==Some("iTunes"){
            if let Some(network)=clean.get("network"){
                result.insert("network".into(),network.clone());
            }else{
                result.remove("network");
            }
        }
        let title=clean.get("title").and_then(Value::as_str)
            .filter(|title|!generic_path_title(title)
                && clean.get("extension").and_then(Value::as_str)
                    .is_none_or(|ext|!title.eq_ignore_ascii_case(ext))
                && clean.get("container").and_then(Value::as_str)
                    .is_none_or(|container|!title.eq_ignore_ascii_case(container)));
        if let Some(title)=title{
            result.insert("title".into(),json!(title));
        }else{
            result.remove("title");
        }
    }
    // "(DivX ITA) Dark S02E03": a leading tag hid the title behind it.
    if result.get("title").and_then(Value::as_str).is_none_or(str::is_empty)
        && let Some((_,content))=raw.trim_start().strip_prefix('(')
            .and_then(|rest|rest.split_once(')'))
        && let Some(title)=engine_parse(content,translate_languages)?.remove("title")
    {
        result.insert("title".into(),title);
    }
    if !result.contains_key("extension") && raw.contains('.')
        && let Some(caps)=SOURCE_EXTENSION_RE.captures(raw)
        && let Some(extension)=caps.get(1)
    {
        result.insert("extension".into(),json!(extension.as_str().to_ascii_lowercase()));
    }
    single_file_x_of_y_episode(raw,&mut result);
    // The generic handler engine can miss non-ASCII release resolutions
    // even after normalization. Preserve the explicit numeric marker.
    if original_raw.contains(['р', 'Р'])
        && result.get("resolution").is_none()
    {
        for caps in CYRILLIC_RESOLUTION_P_RE.captures_iter(original_raw) {
            let caps = caps.map_err(|e| ParseError::Regex(e.to_string()))?;
            if let Some(height) = caps.get(1) {
                result.insert("resolution".into(), json!(format!("{}p", height.as_str())));
                break;
            }
        }
    }
    if let Some(episode)=marked_absolute_episode_candidate(raw)? {
        result.insert("absolute_episode_candidate".into(), json!(episode));
    }
    if let Some((start,end))=absolute_episode_range(raw){
        result.insert("episode_start".into(),json!(start));
        result.insert("episode_end".into(),json!(end));
        result.insert("episode_count".into(),json!(end-start+1));
        result.insert("episode_range_numbering".into(),json!("absolute"));
    }
    patch_missing_coordinates(raw,translate_languages,&mut result)?;
    patch_anime_final_episode(raw,translate_languages,&mut result)?;
    patch_multilingual_coordinates(raw,translate_languages,&mut result)?;
    if let Some((season,start,end))=explicit_season_episode_range(raw)?{
        result.insert("seasons".into(),json!([season]));
        result.insert("episodes".into(),json!([start]));
        result.insert("episode_start".into(),json!(start));
        result.insert("episode_end".into(),json!(end));
        result.insert("episode_count".into(),json!(end-start+1));
        result.insert("episode_range_numbering".into(),json!("season"));
    } else if !result.contains_key("episode_start") {
        if let Some((start, end, marker_start)) = labeled_episode_range(raw)? {
            // "Episodio 93~94" / "Ep01~Ep07" has explicit episode syntax.
            // A plain 01-07 still uses metadata-verified anime candidates.
            let has_season = result.get("seasons").and_then(Value::as_array)
                .is_some_and(|seasons| !seasons.is_empty());
            result.insert("episodes".into(), json!([start]));
            result.insert("episode_start".into(), json!(start));
            result.insert("episode_end".into(), json!(end));
            result.insert("episode_count".into(), json!(end - start + 1));
            result.insert("episode_range_numbering".into(),
                json!(if has_season { "season" } else { "absolute" }));
            set_title_from_release_prefix(raw, marker_start, translate_languages, &mut result)?;
        } else if let Some(candidate)=fansub_season_dash_episode_candidate(raw,translate_languages)? {
            // "3 - 08" in this release form is not an absolute batch.
            result.insert("anime_season_episode_candidate".into(),candidate);
        } else if !S_E_COORDS_RE.is_match(raw).map_err(|e|ParseError::Regex(e.to_string()))?
            // "S02E03.Unit.10-100": the marked episode wins over a loose range.
            && let Some(candidate)=unmarked_anime_episode_candidate(raw,translate_languages)? {
            // A literal S2 before a bracketed anime batch is explicit season
            // metadata, even though 01-12 remains an *unverified absolute*
            // episode range. Do not guess IMDb episodes from this marker.
            // This uses the already validated pack suffix grammar rather
            // than introducing a second broad season-number regex.
            if let Some(season)=candidate.get("season_hint").and_then(Value::as_i64)
                && (1..=99).contains(&season)
                && result.get("seasons").and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            {
                result.insert("seasons".into(),json!([season]));
            }
            // The generic parser may have consumed the final endpoint as a
            // standalone episode. Do not expose a contradictory episode 400
            // while the unverified candidate actually describes 320..400.
            // The prefix alone can lose a title tail that the complete
            // release keeps ("Yu-Gi-Oh!" parsed without its tags is "Yu-Gi").
            let mut candidate=candidate;
            if let Some(full)=result.get("title").and_then(Value::as_str)
                && let Some(short)=candidate.get("title").and_then(Value::as_str)
                && full.len()>short.len() && full.starts_with(short)
                && !full[short.len()..].chars().any(|c|c.is_ascii_digit())
                && !full[short.len()..].contains(['(','['])
            {
                candidate["title"]=json!(full);
            }
            // The generic handlers can leave an unmarked batch inside the
            // title ("Clevatess (24-24)"). Drop only a purely numeric and
            // punctuation remainder after the candidate's own title.
            if let Some(clean)=candidate.get("title").and_then(Value::as_str)
                && let Some(current)=result.get("title").and_then(Value::as_str)
                && current!=clean
                && current.strip_prefix(clean).is_some_and(|rest|
                    rest.trim_start().starts_with(['(','['])
                    && rest.chars().all(|c|c.is_ascii_digit()||c.is_whitespace()
                        ||matches!(c,'('|')'|'['|']'|'-'|'~'|'–'|'—'|'～'|'.'|'_')))
            {
                let clean=clean.to_owned();
                result.insert("title".into(),json!(clean));
            }
            result.insert("anime_episode_range_candidate".into(), candidate);
            result.insert("episodes".into(),json!([]));
        }
    }
    // "#05" is an explicit fansub episode marker, not a CRC tag or a
    // standalone movie/part number. Do not override a parsed SxxExx episode.
    if !result.contains_key("episode_start")
        && let Some((episode, marker_start)) = fansub_hash_episode(raw, &result)?
    {
        let existing = result.get("episodes").and_then(Value::as_array);
        if existing.is_none_or(|values| values.is_empty() ||
            (values.len() == 1 && values[0].as_i64() == Some(episode)))
        {
            result.insert("episodes".into(), json!([episode]));
            set_title_from_release_prefix(raw, marker_start, translate_languages, &mut result)?;
        }
    }
    patch_half_episode(raw, translate_languages, &mut result)?;
    if !result.contains_key("anime_episode_range_candidate") {
        if let Some(mut candidate)=unmarked_single_anime_episode_candidate(
            raw,&result,translate_languages
        )? {
            // The prefix-only parse can read a hyphenated title tail as a
            // release group ("Kaijuu 8-gou", "Shirayuki-hime"). The complete
            // release title keeps it; the matcher needs the exact alias.
            if let Some(full)=result.get("title").and_then(Value::as_str)
                && let Some(short)=candidate.get("title").and_then(Value::as_str)
                && let Some(tail)=full.strip_prefix(short)
                && let Some(word)=tail.strip_prefix('-')
                && !word.is_empty() && word.chars().all(char::is_alphabetic)
            {
                candidate["title"]=json!(full);
            }
            result.insert("anime_episode_candidate".into(),candidate);
        } else if let Some(candidate)=bracketed_anime_episode_candidate(raw,&result) {
            result.insert("anime_episode_candidate".into(),candidate);
        }
    }
    if let Some(candidate)=local_anime_part_candidate(raw){
        result.insert("anime_local_part_candidate".into(),candidate);
    }
    preserve_fansub_part_title(raw, &mut result)?;
    if result.get("title").and_then(Value::as_str)
        .is_some_and(|title|TITLE_TAIL_SUBTITLE_TAG_RE.is_match(title))
        && let Some(caps)=S_E_COORDS_RE.captures(raw)
            .map_err(|e|ParseError::Regex(e.to_string()))?
        && let Some(marker)=caps.get(0)
    {
        set_title_from_release_prefix(raw,marker.start(),translate_languages,&mut result)?;
    }
    if let Some((kind,marker_start))=standalone_special_marker(raw,&result) {
        result.insert("seasons".into(),json!([0]));
        result.insert("special_episode".into(),json!(true));
        result.insert("special_type".into(),json!(kind));
        // The qualifier belongs to the release, not the canonical show name.
        set_title_from_release_prefix(raw,marker_start,translate_languages,&mut result)?;
    }
    if let Some((start,end,offset,_))=protected_years {
        // Only genuine, separately labelled coordinates can override a
        // release collection year span. Loose numeric/audio handlers can
        // still invent episodes from other release tokens (e.g. DTS-ES6.1).
        let has_explicit_episode=EXPLICIT_EPISODE_SHAPE_RE.is_match(release)
            .map_err(|e|ParseError::Regex(e.to_string()))?
            || X_COORDS_RE.is_match(release)
                .map_err(|e|ParseError::Regex(e.to_string()))?
            || SPANISH_CAP_COORDS_RE.is_match(release)
                .map_err(|e|ParseError::Regex(e.to_string()))?
            || LABELED_EPISODE_RANGE_RE.is_match(release)
                .map_err(|e|ParseError::Regex(e.to_string()))?;
        if !has_explicit_episode {
            for field in ["episode_start","episode_end","episode_count",
                "episode_range_numbering","absolute_episode_candidate",
                "anime_episode_candidate","anime_episode_range_candidate"] {
                result.remove(field);
            }
            result.insert("episodes".into(),json!([]));
            // A collection's year endpoints do not invalidate independent
            // S01 / S01-06 / Season 1 labels. Keep native season extraction
            // only when the raw release supplies an explicit season marker.
            let explicit_season=EXPLICIT_SEASON_LABEL_RE.is_match(release)
                ||SEASON_WORD_COORDS_RE.is_match(release)
                    .map_err(|e|ParseError::Regex(e.to_string()))?
                ||EAST_ASIAN_SEASON_RE.is_match(release)
                    .map_err(|e|ParseError::Regex(e.to_string()))?;
            if !explicit_season {
                result.insert("seasons".into(),json!([]));
            }
            // A collection's two endpoint years are not the production
            // year of a single film. Preserve an INDEPENDENT year outside
            // the protected span (e.g. "2001-2012 Remaster.2024").
            if result.get("year").and_then(Value::as_i64)
                .is_some_and(|year|year==i64::from(start)||year==i64::from(end)){
                result.remove("year");
            }
            if !result.contains_key("year") {
                static INDEPENDENT_YEAR:Lazy<regex::Regex>=Lazy::new(||{
                    regex::Regex::new(r"(?:^|[^[:alnum:]])((?:19|20)[0-9]{2})(?:$|[^[:alnum:]])")
                        .expect("valid production year token")
                });
                if let Some(year)=INDEPENDENT_YEAR.captures_iter(raw).find_map(|caps|
                    caps.get(1).and_then(|token|token.as_str().parse::<i64>().ok()))
                {
                    result.insert("year".into(),json!(year));
                }
            }
            result.insert("collection_year_range".into(),json!([start,end]));
            set_title_from_release_prefix(release,offset,translate_languages,&mut result)?;
        }
    }
    drop_technical_number_coordinates(raw,&mut result)?;
    // A repeated numeric work name followed by a broadcast date (20-20)
    // is not bare S20E20 notation. Only remove coordinates equal to that
    // identity number, and keep independently explicit episode markers.
    let numeric_identity=result.get("title").and_then(Value::as_str)
        .and_then(|title|title.split_once('-'))
        .filter(|(left,right)|left==right&&!left.is_empty()&&left.len()<=2
            &&left.bytes().all(|byte|byte.is_ascii_digit()))
        .and_then(|(number,_)|number.parse::<i64>().ok());
    if let Some(number)=numeric_identity
        &&result.get("date").and_then(Value::as_str).is_some()
        &&!EXPLICIT_EPISODE_RE.is_match(raw)
            .map_err(|error|ParseError::Regex(error.to_string()))?
        &&!X_COORDS_RE.is_match(raw)
            .map_err(|error|ParseError::Regex(error.to_string()))?
    {
        for field in ["seasons","episodes"] {
            if field=="seasons"&&EXPLICIT_SEASON_LABEL_RE.is_match(raw){continue;}
            if result.get(field).and_then(Value::as_array)
                .is_some_and(|values|!values.is_empty()
                    &&values.iter().all(|value|value.as_i64()==Some(number))) {
                result.insert(field.into(),json!([]));
            }
        }
    }
    // A digital publishing format can precede a separately parsed final
    // publisher/group annotation. Retain real words and parenthetical
    // titles; remove only the standalone format in this bounded suffix.
    if let (Some(title),Some(group))=(result.get("title").and_then(Value::as_str),
        result.get("group").and_then(Value::as_str))
        &&title.get(title.len().saturating_sub(9)..)
            .is_some_and(|suffix|suffix.eq_ignore_ascii_case("(digital)"))
        &&raw.trim_end().strip_suffix(')').and_then(|tail|tail.rsplit_once('('))
            .is_some_and(|(prefix,publisher)|publisher==group
                &&prefix.trim_end().get(prefix.trim_end().len().saturating_sub(9)..)
                    .is_some_and(|suffix|suffix.eq_ignore_ascii_case("(digital)"))) {
        let title=title[..title.len()-9].trim_end().to_owned();
        if !title.is_empty(){result.insert("title".into(),json!(title));}
    }
    if let Some(episode_title) = extract_release_episode_title(raw, &result)? {
        result.insert("episode_title".into(), json!(episode_title));
    }
    Ok(result)
}

fn meaningful_path_value(v:&Value)->bool{
    match v {
        Value::Null=>false,
        Value::String(s)=>!s.trim().is_empty(),
        Value::Array(a)=>!a.is_empty(),
        Value::Object(o)=>!o.is_empty(),
        _=>true,
    }
}

fn path_has_coordinates(layer:&Map<String,Value>, field:&str)->bool{
    layer.get(field).is_some_and(meaningful_path_value)
}

fn merge_path_metadata(merged:&mut Map<String,Value>, layer:&Map<String,Value>){
    let new_episodes=path_has_coordinates(layer,"episodes")
        ||path_has_coordinates(layer,"episode_start")
        ||path_has_coordinates(layer,"anime_episode_range_candidate")
        ||path_has_coordinates(layer,"anime_season_episode_candidate")
        ||path_has_coordinates(layer,"anime_episode_candidate")
        ||path_has_coordinates(layer,"absolute_episode_candidate");
    let new_season=path_has_coordinates(layer,"seasons");
    // Treat every field independently when walking from root to leaf.
    // A closer explicit season must NOT erase a valid parent episode if it
    // merely repeats that same season. A different season (or a previously
    // unscoped episode) invalidates the inherited episode coordinates.
    let conflicting_season=new_season && merged.get("seasons")!=layer.get("seasons");
    if new_episodes||conflicting_season {
        // A deeper episode overrides a parent batch's range. A parent's
        // East Asian absolute hint is retained ONLY when it agrees with the
        // child coordinate: e.g. 第41集/Show.S02E41 can be crosswalk-resolved,
        // but 第41集/Show.S02E05 cannot claim an absolute episode 41.
        let keep_parent_absolute = merged.get("absolute_episode_candidate")
            .and_then(Value::as_i64).is_some_and(|candidate|
                layer.get("episodes").and_then(Value::as_array)
                    .is_some_and(|eps| eps.len() == 1
                        && eps[0].as_i64() == Some(candidate)));
        for key in ["episode_start","episode_end","episode_count",
            "episode_range_numbering","anime_episode_range_candidate","anime_season_episode_candidate","anime_episode_candidate","episode_title","half_episode"] {
            merged.remove(key);
        }
        if !keep_parent_absolute {
            merged.remove("absolute_episode_candidate");
        }
        merged.remove("episodes");
    }
    if new_season && layer.get("seasons").and_then(Value::as_array)
        .is_some_and(|seasons|seasons.iter().any(|v|v.as_i64().is_some_and(|s|s>0)))
    {
        // An explicit season in the leaf overrides an ancestral Specials/OVA
        // folder. Its stale special metadata must not survive the merge.
        merged.remove("special_episode");
        merged.remove("special_type");
    }
    // An empty value from the generic parser means "not detected", not an
    // instruction to erase metadata that was detected in an ancestor.
    for (key,value) in layer {
        if key!="title"&&meaningful_path_value(value){
            merged.insert(key.clone(),value.clone());
        }
    }
}

/// Shared structural-title guard for the metadata-only parser and IMDb
/// hierarchy walker. A technical directory must not become a show identity.
pub fn generic_path_title(title:&str)->bool{
    let lowercase=title.trim().to_lowercase();
    // A leaf like "S6E1-8 ..." can be reduced by the upstream parser to
    // just "S". It is a coordinate marker, not a stronger title than its
    // descriptive parent directory.
    if matches!(lowercase.as_str(),"s"|"e"){
        return true;
    }
    // A lone episode marker is not a show title. This also allows
    // Show/OVA/E03.mkv to inherit Show while retaining S00E03.
    if ["episode","ep","e"].iter().any(|prefix|
        lowercase.strip_prefix(prefix).is_some_and(|digits|
            !digits.is_empty() && digits.len()<=5 &&
            digits.bytes().all(|byte|byte.is_ascii_digit())))
    {
        return true;
    }
    // "Dark/Season 2": a work named "Season 2" must not replace the show.
    if ["season ","staffel ","saison ","temporada ","stagione "].iter().any(|prefix|
        lowercase.strip_prefix(prefix).is_some_and(|digits|
            !digits.is_empty() && digits.bytes().all(|byte|byte.is_ascii_digit())))
    {
        return true;
    }
    lowercase.is_empty()||[
        "episode","ep","season","seasons","series",
        "shows","tv","tv shows","movies","films","media","videos",
        "downloads","download","archive","library","complete",
        "extras","special","specials","ova","oav","oad","omake","ncop","nced",
        "webisode","webisodes","bonus","bonus episodes","picture drama",
        "recap special","ona special","one shot","sp","subtitles",
        "sample","samples"
    ].contains(&lowercase.as_str())
}

// Slash is a path delimiter, but it is also common in broadcast dates.
// Normalize only calendar-valid slash triples embedded in a named release
// component (Show.2026/11/10); never join ordinary numeric directories
// (Show/Season.2/...) into an invented airdate.
static SLASH_YMD_DATE_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(
        r"(?:19[0-9]{2}|20[0-9]{2}|2100)/(?:0?[1-9]|1[0-2])/(?:0?[1-9]|[12][0-9]|3[01])\b"
    ).expect("valid slash year-first date grammar")
});
static SLASH_DMY_DATE_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(
        r"(?:0?[1-9]|[12][0-9]|3[01])/(?:0?[1-9]|1[0-2])/(?:19[0-9]{2}|20[0-9]{2}|2100)"
    ).expect("valid slash day-first date grammar")
});
fn normalize_slash_date_format<'a>(
    input:&'a str,re:&regex::Regex,format:&str,
)->Cow<'a,str>{
    re.replace_all(input,|caps:&regex::Captures<'_>|{
        let m=caps.get(0).expect("slash regex always has full match");
        let before=input[..m.start()].rsplit(['/', '\\']).next().unwrap_or_default();
        let separated=before.as_bytes().last()
            .is_some_and(|c|matches!(*c,b'.'|b'_'|b'-'|b' '));
        let named=before.chars().any(char::is_alphabetic);
        let trailing=input[m.end()..].chars().next()
            .is_none_or(|c|!c.is_ascii_alphanumeric());
        let normalized=m.as_str().replace('/'," ");
        if separated&&named&&trailing
            &&parse_date_with_formats(&normalized,&[format.to_owned()]).is_some()
        {
            m.as_str().replace('/', ".")
        }else{m.as_str().to_owned()}
    })
}
/// A trailing list of two or more social-media hashtags (`#fyp #anime
/// #showseason3`). Tags are glued keywords, not release fields: a season or
/// language marker inside one must not become a coordinate.
static SOCIAL_HASHTAG_TAIL_RE: Lazy<regex::Regex> = Lazy::new(|| {
    regex::Regex::new(r"(?:^|\s)#\p{L}[^\s#]*(?:\s*#\p{L}[^\s#]*)+\s*$").unwrap()
});

fn strip_social_hashtags(input:&str)->Cow<'_,str>{
    if !input.contains('#') {return Cow::Borrowed(input);}
    match SOCIAL_HASHTAG_TAIL_RE.find(input) {
        Some(tail) if !input[..tail.start()].trim().is_empty()=>
            Cow::Owned(input[..tail.start()].trim_end().to_owned()),
        _=>Cow::Borrowed(input),
    }
}

fn normalize_slash_dates(input:&str)->Cow<'_,str>{
    if !input.contains('/') {return Cow::Borrowed(input);}
    let year=normalize_slash_date_format(input,&SLASH_YMD_DATE_RE,"YYYY MM DD");
    let day=normalize_slash_date_format(&year,&SLASH_DMY_DATE_RE,"DD MM YYYY");
    if day==input {Cow::Borrowed(input)} else{Cow::Owned(day.into_owned())}
}

/// ".hack" in ".hack//Roots": a leading dot and 2–12 ASCII letters.
fn dot_prefixed_title_word(part:&str)->bool{
    let word=part.rsplit(|c:char|c.is_whitespace()||matches!(c,']'|')'|'}'|'】')).next().unwrap_or_default();
    word.strip_prefix('.').is_some_and(|rest|(2..=12).contains(&rest.len())
        &&rest.bytes().all(|b|b.is_ascii_alphabetic()))
}

/// Separate *actual* path levels without splitting URLs or alternate
/// title text inside complete release annotations. An advertising banner
/// such as `【site https://example.org/download】` is one lexical field,
/// never two fake folder names. Keep original component slices zero-copy.
fn split_release_path(raw:&str)->Vec<&str>{
    // Most torrent names are a single file, not a directory hierarchy.
    // Avoid a Unicode char-by-char bracket scan for this common case.
    if !raw.as_bytes().iter().any(|&b|b==b'/'||b==b'\\'){
        return if raw.is_empty()||raw=="."||raw==".."{
            Vec::new()
        }else{vec![raw]};
    }
    // Only complete annotations can hide path separators. A malformed
    // publisher prefix such as "[site/Show/S01E02.mkv" must not swallow
    // every subsequent directory. Retry only malformed inputs, ignoring
    // their unmatched opening positions. Complete nested blocks still
    // protect URLs, and well-formed paths retain a single tokenizer pass.
    let mut brackets=Vec::new();
    let mut unmatched=Vec::new();
    let mut components=Vec::new();
    for _ in 0..2 {
        brackets.clear();
        components.clear();
        let mut ignored=unmatched.iter().peekable();
        let mut start=0;
        let mut title_slash=None;
        for (index,ch) in raw.char_indices(){
            if ignored.peek().copied()==Some(&index){
                ignored.next();
                continue;
            }
            if title_slash==Some(index){continue;}
            // ".hack//Roots", ".hack//SIGN": a dot-prefixed word joined by a
            // double slash is part of the title, not a folder.
            if ch=='/' && raw[index+1..].starts_with('/')
                && dot_prefixed_title_word(&raw[start..index])
                && raw[index+2..].chars().next().is_some_and(char::is_alphanumeric)
            {
                title_slash=Some(index+1);
                continue;
            }
            match ch {
                '['=>brackets.push((index,']')),
                '【'=>brackets.push((index,'】')),
                '('=>brackets.push((index,')')),
                '{'=>brackets.push((index,'}')),
                ']'|'】'|')'|'}'=>{
                    if brackets.last().is_some_and(|(_,close)|*close==ch){brackets.pop();}
                },
                '/'|'\\' if brackets.is_empty()=>{
                    let part=&raw[start..index];
                    if !part.is_empty()&&part!="."&&part!=".."{
                        components.push(part);
                    }
                    start=index+ch.len_utf8();
                },
                _=>{},
            }
        }
        let part=&raw[start..];
        if !part.is_empty()&&part!="."&&part!=".."{
            components.push(part);
        }
        if brackets.is_empty(){break;}
        unmatched.extend(brackets.iter().map(|(index,_)|*index));
    }
    components
}

/// Distinguish a Blu-ray transport-stream file from an ordinary title.
/// Disc layouts use `Film/BDMV/STREAM/00000.m2ts` or `Film/STREAM/0000.m2ts`.
/// A solitary `Stream/0000.m2ts` is ambiguous: it may be the title of
/// the film "Stream", so do not suppress that folder without a parent.
fn bluray_stream_folder_index(components:&[&str])->Option<usize>{
    let leaf=components.last()?.trim();
    let (stem,extension)=leaf.rsplit_once('.')?;
    if !extension.eq_ignore_ascii_case("m2ts")
        ||stem.is_empty()||!stem.bytes().all(|ch|ch.is_ascii_digit())
    {return None;}
    let folder=components.len().checked_sub(2)?;
    (folder>0 && components[folder].trim().eq_ignore_ascii_case("stream"))
        .then_some(folder)
}

/// A verified Blu-ray folder path is independent release evidence when the
/// file itself has a numeric transport-stream filename and no quality/year.
pub fn bluray_movie_stream_path(path:&str)->bool{
    bluray_stream_folder_index(&split_release_path(path)).is_some()
}

/// Find the exact byte span of a collection year window so that both year
/// tokens can be protected from later episode recognition.
fn collection_year_span_with_offset(component:&str)->Option<(i32,i32,usize,usize)>{
    static SPAN:Lazy<regex::Regex>=Lazy::new(||regex::Regex::new(
        r"(?:^|[^0-9])(?P<start>(?:19|20)[0-9]{2})\s*[-–—]\s*(?P<end>(?:19|20)[0-9]{2})(?:$|[^0-9])"
    ).expect("bounded collection year-span grammar"));
    if !component.contains(['-','–','—']){return None;}
    SPAN.captures_iter(component).find_map(|caps|{
        let first=caps.name("start")?;
        let last=caps.name("end")?;
        let start=first.as_str().parse::<i32>().ok()?;
        let end=last.as_str().parse::<i32>().ok()?;
        (start<end).then_some((start,end,first.start(),last.end()))
    })
}
/// Return collection years, not the production year of each child film.
pub fn collection_year_span(component:&str)->Option<(i32,i32)>{
    collection_year_span_with_offset(component)
        .map(|(start,end,_,_)|(start,end))
}

// A directory can name an anime work and its separately named cour/part,
// while the video leaf contains only an ordinal: "Series/Named Part/02.mkv".
// Produce a *candidate*, never a canonical IMDb episode or synthetic title:
// the matcher must confirm the combined name against a unique exact AniDB
// alias and an actual crosswalk entry before promoting these coordinates.
static ANIME_ORDINAL_VIDEO_LEAF_RE:Lazy<regex::Regex>=Lazy::new(||regex::Regex::new(
    r"(?i)^0*([1-9][0-9]{0,3})(?:[ ._]+\[(?:480|576|720|1080|2160)p(?:[ .][^\]\r\n]{1,48})?\])?\.(?:mkv|mp4|avi|m4v|webm)$"
).expect("valid anime ordinal video leaf"));

fn anime_path_part_episode_candidate(layers:&[Value])->Option<Value>{
    if layers.len()<3{return None;}
    let leaf=layers.last()?.get("raw")?.as_str()?;
    let caps=ANIME_ORDINAL_VIDEO_LEAF_RE.captures(leaf)?;
    let episode=caps.get(1)?.as_str().parse::<i64>().ok()?;
    if (1900..=2100).contains(&episode){return None;}
    let base=layers.get(layers.len()-3)?.get("parsed")?
        .get("title")?.as_str()?.trim();
    let part=layers.get(layers.len()-2)?.get("parsed")?
        .get("title")?.as_str()?.trim();
    if generic_path_title(base)||generic_path_title(part)
        ||base.chars().filter(|c|c.is_alphabetic()).count()<4
        ||part.chars().filter(|c|c.is_alphabetic()).count()<3
        ||part.to_ascii_lowercase().starts_with("season ")
        ||part.contains(['/', '\\'])
    {
        return None;
    }
    let title=format!("{base} - {part}");
    Some(json!({"title":title,"episode":episode,
        "numbering":"absolute","verified":false,"path_part":true}))
}

/// Parse a hierarchical torrent path from ancestor to leaf. Any explicit,
/// non-empty metadata value on a deeper level overrides the same field from
/// an ancestor (year, season, episode, quality, resolution, codec, etc.).
/// Title is NOT merged: use the leaf's meaningful series title, otherwise
/// inherit the nearest meaningful parent title.
pub fn parse_title(
    raw_title: &str,
    translate_languages: bool,
) -> Result<Map<String, Value>, ParseError> {
    let untagged=strip_social_hashtags(raw_title);
    let date_normalized=normalize_slash_dates(&untagged);
    // Before the path split: "Сезон: 2 / Серии: 1-8" is one coordinate.
    let worded=normalize_release_words(&date_normalized);
    let raw_title=worded.as_ref();
    let components=split_release_path(raw_title);
    let bluray_stream_folder=bluray_stream_folder_index(&components);
    let mut merged=Map::new();
    let mut fallback_parent_title:Option<String>=None;
    // Preserve title candidates separately. The parser cannot determine if
    // a title is anime; the matcher may use a verified AniDB *part* alias in
    // a subfolder, without changing the ordinary series/movie title.
    let mut parent_title_candidates:Vec<String>=Vec::new();
    // Retain the ORIGINAL component and its independently parsed fields.
    // Matchers can walk leaf-to-root without reparsing, guessing titles,
    // or concatenating unrelated folder names into one IMDb title.
    let mut path_layers=Vec::new();
    let mut leaf_title=String::new();
    let mut leaf_title_generic=false;
    // Offline ML replay and canonical labels must not consume production
    // component-cache results: their active parser engines differ even when
    // the installed live handler revision is unchanged.
    let share_components=components.len()>1
        && !CANONICAL_ONLY.with(Cell::get)
        && REPLAY_ENGINE.with(|slot|slot.borrow().is_none())
        && !CAPTURE_ALL_MATCHES.with(Cell::get);
    for (index,component) in components.iter().enumerate(){
        let is_parent=index+1<components.len();
        // A bare numeric folder is structurally ambiguous. It can be a
        // season directory, a video collection, or a legitimate numeric
        // series name. Let Tantivy verify the title candidate, but do not
        // invent episode/season metadata or pick it as the unverified
        // parser-only fallback. Four-digit year directories remain eligible.
        let bare_number_directory=is_parent && component.trim().len()<=3
            && component.trim().bytes().all(|b|b.is_ascii_digit());
        let mut layer=if share_components{
            cached_path_component(component,translate_languages)?
        }else{
            parse_path_component(component,translate_languages)?
        };
        // In a validated Blu-ray STREAM layout, BDMV and STREAM folders
        // and the numeric .m2ts leaf are structural, not IMDb titles.
        // Never allow fake years/episodes from the filename to leak into
        // the final parse or to influence the bottom-up title matcher.
        // Keep real "Stream" films matchable outside this structure.
        if let Some(folder)=bluray_stream_folder
            && (index>=folder || (index+1==folder
                &&component.trim().eq_ignore_ascii_case("bdmv")))
        {
            for field in ["title","year","seasons","episodes","episode_start",
                "episode_end","episode_count","episode_range_numbering",
                "absolute_episode_candidate","anime_episode_candidate",
                "anime_episode_range_candidate","anime_season_episode_candidate",
                "episode_title"]{
                layer.remove(field);
            }
        }
        // A collection label such as "Harry Potter (2001-2012)" is NOT
        // evidence that every child film was released in 2001 or 2012.
        // The generated year handlers can extract either endpoint. Prevent
        // inheritance of that endpoint, but let any explicit child year win.
        if is_parent && let Some((start,end))=collection_year_span(component){
            if layer.get("year").and_then(Value::as_i64)
                .is_some_and(|year|year==i64::from(start)||year==i64::from(end)){
                layer.remove("year");
            }
            // A Unicode en/em dash in a movie box-set range can otherwise
            // be interpreted by the upstream parser as a huge absolute TV
            // episode. Remove ONLY coordinates equal to the year endpoints
            // in a parent component with no explicit TV season coordinates.
            // Real child SxxExx and separate parent coordinates remain intact.
            let fake_year_episode=layer.get("seasons").and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
                &&layer.get("episodes").and_then(Value::as_array)
                    .is_some_and(|episodes|!episodes.is_empty()
                        &&episodes.iter().all(|value|
                            value.as_i64().is_some_and(|ep|
                                ep==i64::from(start)||ep==i64::from(end))));
            if fake_year_episode{
                for field in ["episodes","episode_start","episode_end",
                    "episode_count","episode_range_numbering",
                    "absolute_episode_candidate","anime_episode_candidate",
                    "anime_episode_range_candidate"]{
                    layer.remove(field);
                }
            }
        }
        if let Some(title)=layer.get("title").and_then(Value::as_str){
            let title=title.trim();
            if !is_parent{
                leaf_title=title.to_owned();
                // Generic handlers can leave only a file-extension token
                // as "title" after stripping an SxxEyy marker. That is a
                // parsed technical field, not a series title. Preserve the
                // nearest parent instead; matching will verify its IMDb ID.
                leaf_title_generic=generic_path_title(title)
                    || layer.get("extension").and_then(Value::as_str)
                        .is_some_and(|ext|title.eq_ignore_ascii_case(ext))
                    || layer.get("container").and_then(Value::as_str)
                        .is_some_and(|container|title.eq_ignore_ascii_case(container));
            }else if !generic_path_title(title){
                if !bare_number_directory {
                    fallback_parent_title=Some(title.to_owned());
                }
                parent_title_candidates.push(title.to_owned());
            }
        }
        if !bare_number_directory {
            merge_path_metadata(&mut merged,&layer);
        }
        // Retain the independently parsed layer without cloning its nested
        // JSON values. All consumers above have finished borrowing it.
        if components.len()>1 {
            path_layers.push(json!({"raw":component,"parsed":layer}));
        }
    }
    // A numeric file leaf is ambiguous even in a named anime folder.
    // Publish only a tentative part+episode candidate for metadata checking.
    if !merged.contains_key("anime_episode_candidate")
        && !merged.contains_key("anime_episode_range_candidate")
        && !merged.contains_key("episode_start")
        && merged.get("seasons").and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        && let Some(candidate)=anime_path_part_episode_candidate(&path_layers)
        && merged.get("episodes").and_then(Value::as_array)
            .is_none_or(|episodes|episodes.is_empty()
                ||(episodes.len()==1
                    && episodes[0].as_i64()==candidate["episode"].as_i64()))
    {
        merged.insert("anime_episode_candidate".into(),candidate);
    }
    let title=if !leaf_title.is_empty()&&!leaf_title_generic{
        leaf_title
    }else{
        fallback_parent_title.unwrap_or(leaf_title)
    };
    if !title.is_empty(){merged.insert("title".into(),Value::String(title));}
    if !parent_title_candidates.is_empty() {
        merged.insert("path_title_candidates".into(),json!(parent_title_candidates));
    }
    if !path_layers.is_empty(){
        merged.insert("path_layers".into(),Value::Array(path_layers));
    }
    // The upstream parser exposes empty season/episode arrays even when
    // nothing was recognized. Keep this established /parse API behavior,
    // but never let an empty layer override populated ancestor metadata.
    merged.entry("seasons").or_insert_with(||json!([]));
    merged.entry("episodes").or_insert_with(||json!([]));
    Ok(merged)
}

pub fn parse_many<'a, I>(
    titles: I,
    translate_languages: bool,
) -> Result<Vec<Map<String, Value>>, ParseError>
where
    I: IntoIterator<Item = &'a str>,
{
    const MIN_TITLES_PER_WORKER: usize = 16;

    let titles: Vec<_> = titles.into_iter().collect();
    let available_workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let worker_count = available_workers.min(titles.len().div_ceil(MIN_TITLES_PER_WORKER));
    if worker_count <= 1 {
        return titles
            .into_iter()
            .map(|title| parse_title(title, translate_languages))
            .collect();
    }

    let chunk_size = titles.len().div_ceil(worker_count);
    let mut output: Vec<Option<Map<String, Value>>> = vec![None; titles.len()];
    std::thread::scope(|scope| {
        let handles: Vec<_> = titles
            .chunks(chunk_size)
            .zip(output.chunks_mut(chunk_size))
            .map(|(input, output)| {
                scope.spawn(move || {
                    for (title, slot) in input.iter().zip(output) {
                        *slot = Some(parse_title(title, translate_languages)?);
                    }
                    Ok::<_, ParseError>(())
                })
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .map_err(|_| ParseError::Data("batch parser worker panicked".to_owned()))??;
        }
        Ok::<_, ParseError>(())
    })?;
    Ok(output
        .into_iter()
        .map(|item| item.expect("successful worker filled every output slot"))
        .collect())
}

static HANDLERS_JSON: &str = include_str!("generated/handlers.json");

thread_local! {
    // Training labels and regression checks must bypass live learned rules.
    static CANONICAL_ONLY: Cell<bool> = const { Cell::new(false) };
    // Background-only candidate replay; never published to public requests.
    static REPLAY_ENGINE: RefCell<Option<Arc<ParserEngine>>> = const { RefCell::new(None) };
    // Retain non-episode raw matches only in the offline learning worker;
    // ordinary API parsing keeps its original low-allocation behavior.
    static CAPTURE_ALL_MATCHES: Cell<bool> = const { Cell::new(false) };
}
static LIVE_ENGINE: Lazy<RwLock<Option<Arc<ParserEngine>>>> =
    Lazy::new(|| RwLock::new(None));
static LIVE_REVISION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[derive(Clone,Debug)]
pub struct HandlerPatch {
    pub index: usize,
    pub original_pattern: String,
    pub replacement_pattern: String,
}

/// A high-priority, native-handler regex correction. The learned pattern
/// cannot choose its output field or transform: both are copied from a
/// bundled Rust-parser handler. Only bounded TV coordinate grammars qualify.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct HandlerCorrection {
    pub source_index: usize,
    pub pattern: String,
    pub is_range: bool,
}

/// All original generated parser handlers, including years, seasons,
/// episodes, technical fields and title rules. This is read only on the
/// learning worker, never during normal request parsing.
static REGEX_CATALOGUE: Lazy<Vec<Value>> = Lazy::new(|| {
    let Ok(doc) = serde_json::from_str::<Value>(HANDLERS_JSON) else {
        return Vec::new();
    };
    doc["handlers"].as_array().into_iter().flatten().enumerate()
        .filter_map(|(index, raw)| {
            let source = raw["pattern"].as_str()?;
            Some(json!({"index":index,"field":raw["name"],
                "pattern":source,"transform":raw["transform"],
                "flags":raw["flags"],"options":raw["options"],
                "kind":raw["kind"],"origin":"generated_handler"}))
        }).collect()
});
pub fn existing_regex_rules() -> Vec<Value> {
    REGEX_CATALOGUE.clone()
}
pub fn handler_patch_revision() -> u64 {
    LIVE_REVISION.load(std::sync::atomic::Ordering::Acquire)
}
fn parse_engine_active() -> Option<Arc<ParserEngine>> {
    if CANONICAL_ONLY.with(Cell::get) { return None; }
    if let Some(candidate)=REPLAY_ENGINE.with(|slot|slot.borrow().clone()){
        return Some(candidate);
    }
    LIVE_ENGINE.read().ok().and_then(|guard|guard.clone())
}
fn engine_parse(raw:&str,translate:bool)->Result<Map<String,Value>,ParseError>{
    if let Some(override_engine)=parse_engine_active(){
        override_engine.parse(raw,translate)
    }else{
        ENGINE.parse(raw,translate)
    }
}
fn engine_parse_context(raw:&str,translate:bool)->Result<ParseContext,ParseError>{
    if let Some(override_engine)=parse_engine_active(){
        override_engine.parse_context(raw,translate)
    }else{
        ENGINE.parse_context(raw,translate)
    }
}
/// Reparse with the original bundled rules regardless of active ML overlays.
/// Never use a previously learned parse result as a training label.
pub fn parse_title_canonical(
    name:&str,translate_languages:bool
)->Result<Map<String,Value>,ParseError>{
    CANONICAL_ONLY.with(|flag|{
        let previous=flag.replace(true);
        let result=parse_title(name,translate_languages);
        flag.set(previous);
        result
    })
}
/// Canonical field provenance for the bounded offline ML worker.
/// Exposes the source handler index and raw match for independently
/// testing candidate regexes. API parsing remains unchanged.
pub fn parse_title_canonical_context(
    name:&str,translate_languages:bool
)->Result<ParseContext,ParseError>{
    CANONICAL_ONLY.with(|flag|{
        CAPTURE_ALL_MATCHES.with(|capture|{
            let old_flag=flag.replace(true);
            let old_capture=capture.replace(true);
            let result=engine_parse_context(name,translate_languages);
            capture.set(old_capture);
            flag.set(old_flag);
            result
        })
    })
}
/// A learned pattern reuses a trusted parser handler's field,
/// transform, options and priority semantics. The learner supplies only regex.
#[derive(Clone,Debug)]
pub struct HandlerAddition {
    pub source_index: usize,
    pub pattern: String,
}

/// Deduplicate by parser semantics, not by handler index. The same regex
/// can originate from several native templates or from both a TV addition
/// and a correction; compiling those copies only increases parsing work.
fn effective_handler_additions(
    patches:&[HandlerPatch],additions:&[HandlerAddition],
    corrections:&[HandlerCorrection]
)->Vec<HandlerAddition>{
    let catalog=&*REGEX_CATALOGUE;
    let mut seen=HashSet::new();
    let mut out=Vec::new();
    let by_index=|index:usize|catalog.iter().find(|entry|
        entry["index"].as_u64()==Some(index as u64));
    let corrected=corrections.iter().filter_map(|rule|{
        let source=by_index(rule.source_index)?;
        Some((source["field"].as_str()?.to_owned(),rule.pattern.as_str(),
            source["transform"].as_str()?,
            source["options"].to_string(),source["flags"].to_string()))
    }).collect::<HashSet<_>>();
    for addition in additions{
        let Some(source)=by_index(addition.source_index)else{continue;};
        let Some(field)=source["field"].as_str()else{continue;};
        let Some(transform)=source["transform"].as_str()else{continue;};
        // Regex equality alone is insufficient: different removal,
        // skip/append options or flags can make identical source text
        // semantically different handlers.
        let key=(field.to_owned(),addition.pattern.clone(),transform.to_owned(),
            source["options"].to_string(),source["flags"].to_string());
        if corrected.contains(&(field.to_owned(),addition.pattern.as_str(),
            transform,source["options"].to_string(),source["flags"].to_string())){
            continue;
        }
        // When an existing source regex is broadened, that same new marker
        // must not also be appended as a separate native handler.
        let extra=format!("(?:{})",addition.pattern);
        if patches.iter().any(|patch|{
            let Some(native)=by_index(patch.index)else{return false;};
            native["field"]==field &&native["transform"]==transform
                &&native["options"]==source["options"]
                &&native["flags"]==source["flags"]
                &&patch.replacement_pattern.ends_with(&extra)
        }){continue;}
        // A rule with the same field, regex and conversion already exists
        // in the canonical parser. Do not append an inert copy.
        if catalog.iter().any(|native|
            native["field"]==field &&native["pattern"]==addition.pattern
            &&native["transform"]==transform
            &&native["options"]==source["options"]
            &&native["flags"]==source["flags"]){
            continue;
        }
        if seen.insert(key){out.push(addition.clone());}
    }
    out
}
fn stable_patch_hash(patches:&[HandlerPatch],additions:&[HandlerAddition],
    corrections:&[HandlerCorrection])->u64{
    let mut value=0xcbf29ce484222325u64;
    let mut lines=patches.iter().map(|rule|
        format!("patch:{}:{}:{}\n",rule.index,
            rule.original_pattern,rule.replacement_pattern)).collect::<Vec<_>>();
    lines.extend(additions.iter().map(|rule|
        format!("add:{}:{}\n",rule.source_index,rule.pattern)));
    lines.extend(corrections.iter().map(|rule|
        format!("correct:{}:{}:{}\n",rule.source_index,rule.is_range,rule.pattern)));
    lines.sort();
    for line in lines {
        for byte in line.bytes() {
            value^=u64::from(byte);
            value=value.wrapping_mul(0x100000001b3);
        }
    }
    value.max(1)
}

/// Emergency safety switch: keep local training and replay active while
/// serving the unchanged native parser. Read only when the background
/// learning worker attempts to publish a generation.
fn live_regex_allowed(value:Option<&str>)->bool{
    !value.is_some_and(|v|matches!(v.to_ascii_lowercase().as_str(),
        "false"|"0"|"off"|"no"))
}
pub fn learned_regex_publication_enabled()->bool{
    live_regex_allowed(std::env::var("MATCHLAB_ML_LIVE_REGEX_ENABLED")
        .ok().as_deref())
}
/// Compile additions and replacements on the learning worker and publish
/// one immutable engine. MatchLab, not the learner, extracts all field values.
pub fn install_learned_handler_regex_with_corrections(
    patches:&[HandlerPatch],additions:&[HandlerAddition],
    corrections:&[HandlerCorrection]
)->Result<(),ParseError>{
    if !learned_regex_publication_enabled(){
        // A saved rule can never bypass the operator's explicit disable.
        let mut lock=LIVE_ENGINE.write().map_err(|_|ParseError::Data(
            "live handler lock unavailable".into()))?;
        *lock=None;
        LIVE_REVISION.store(stable_patch_hash(&[],&[],&[]),
            std::sync::atomic::Ordering::Release);
        return Ok(());
    }
    let additions=effective_handler_additions(patches,additions,corrections);
    let fingerprint=stable_patch_hash(patches,&additions,corrections);
    if LIVE_REVISION.load(std::sync::atomic::Ordering::Acquire)==fingerprint {
        return Ok(());
    }
    if patches.is_empty()&&additions.is_empty()&&corrections.is_empty(){
        let mut lock=LIVE_ENGINE.write().map_err(|_|ParseError::Data(
            "live handler lock unavailable".into()))?;
        *lock=None;
        LIVE_REVISION.store(fingerprint,std::sync::atomic::Ordering::Release);
        return Ok(());
    }
    let candidate=compiled_replay_engine(patches,&additions,corrections)?;
    let mut lock=LIVE_ENGINE.write().map_err(|_|
        ParseError::Data("live handler lock unavailable".into()))?;
    *lock=Some(candidate);
    LIVE_REVISION.store(fingerprint,std::sync::atomic::Ordering::Release);
    Ok(())
}

/// Compile a full candidate parser without publishing it. Every source
/// change retains its original handler identity, conversion and options.
fn compile_learned_engine(
    patches:&[HandlerPatch],additions:&[HandlerAddition],
    corrections:&[HandlerCorrection]
)->Result<ParserEngine,ParseError>{
    let mut sorted=patches.to_vec();
    sorted.sort_by_key(|p|p.index);
    if sorted.windows(2).any(|w|w[0].index==w[1].index){
        return Err(ParseError::Data("duplicate handler patch".into()));
    }
    if sorted.len()>32||additions.len()>96||corrections.len()>64{
        return Err(ParseError::Data("too many live regex rules".into()));
    }
    let mut ordered_additions=additions.to_vec();
    ordered_additions.sort_by(|a,b|(&a.source_index,&a.pattern)
        .cmp(&(&b.source_index,&b.pattern)));
    if ordered_additions.windows(2).any(|w|
        w[0].source_index==w[1].source_index&&w[0].pattern==w[1].pattern){
        return Err(ParseError::Data("duplicate handler addition".into()));
    }
    let mut document:Value=serde_json::from_str(HANDLERS_JSON)
        .map_err(|e|ParseError::Data(e.to_string()))?;
    let rows=document["handlers"].as_array_mut().ok_or_else(||
        ParseError::Data("missing handlers".into()))?;
    for patch in &sorted{
        let raw=rows.get_mut(patch.index).ok_or_else(||
            ParseError::Data("unknown handler index".into()))?;
        if raw["kind"]!="regex" || raw["pattern"].as_str()!=Some(&patch.original_pattern){
            return Err(ParseError::Data("original handler changed".into()));
        }
        verify_learned_regex(&patch.replacement_pattern)?;
        raw["pattern"]=Value::String(patch.replacement_pattern.clone());
    }
    // Source indexes always refer to the immutable generated catalogue,
    // not to positions shifted by previously inserted corrections.
    let source_rows=rows.clone();
    // Corrections are inserted before original handlers for the SAME
    // target field. This is required to fix a nonempty but incorrect value:
    // appending a regex after a skipIfAlreadyFound handler cannot repair it.
    // The source must be a safe array/range transform with no removal.
    let mut ordered_corrections=corrections.to_vec();
    ordered_corrections.sort_by(|a,b|(&a.source_index,&a.pattern)
        .cmp(&(&b.source_index,&b.pattern)));
    ordered_corrections.dedup_by(|a,b|a.source_index==b.source_index
        &&a.pattern==b.pattern&&a.is_range==b.is_range);
    let mut seen_corrections=HashSet::new();
    for correction in &ordered_corrections{
        let mut raw=source_rows.get(correction.source_index).cloned().ok_or_else(||
            ParseError::Data("unknown corrective source handler".into()))?;
        let field=raw["name"].as_str().unwrap_or_default().to_owned();
        let transform=raw["transform"].as_str().unwrap_or_default();
        // A high-priority rule can replace an already populated field.
        // Only ordinary TV coordinates have a separate independent numeric
        // oracle today. The general learner must never obtain replacement
        // authority just from its own canonical parse history.
        let is_tv=matches!(field.as_str(),"seasons"|"episodes");
        let tv_transform=transform=="array(integer)"
            ||(field=="episodes"&&correction.is_range&&transform=="range_func");
        if raw["kind"]!="regex"
            ||!is_tv||!tv_transform
            ||raw["options"]["remove"]==true
            ||raw["options"]["skipIfAlreadyFound"]!=true
            ||(correction.is_range
                &&!(field=="episodes"&&transform=="range_func")) {
            return Err(ParseError::Data("unsafe corrective handler".into()));
        }
        verify_learned_regex(&correction.pattern)?;
        let key=(field.clone(),correction.pattern.clone(),transform.to_owned());
        if !seen_corrections.insert(key){continue;}
        raw["pattern"]=Value::String(correction.pattern.clone());
        // Explicit single-coordinate rules need the same ambiguity guard
        // as native TV learning. A dedicated bounded range rule is separate.
        raw["learned_tv_guard"]=Value::Bool(is_tv&&!correction.is_range);
        // Reposition an identical native handler instead of duplicating
        // its regex at higher priority. The replay gate validates the move.
        if let Some(index)=rows.iter().position(|handler|
            handler["kind"]=="regex" &&handler["name"]==raw["name"]
            &&handler["pattern"]==raw["pattern"]
            &&handler["transform"]==raw["transform"]
            &&handler["flags"]==raw["flags"]
            &&handler["options"]==raw["options"]){
            rows.remove(index);
        }
        let insert=rows.iter().position(|handler|handler["name"]==field)
            .ok_or_else(||ParseError::Data("missing corrective field".into()))?;
        rows.insert(insert,raw);
    }
    // Ordinary learned additions remain low-priority and cannot overwrite
    // a valid value emitted by the original parser.
    for addition in &ordered_additions{
        let mut raw=source_rows.get(addition.source_index).cloned().ok_or_else(||
            ParseError::Data("unknown addition source handler".into()))?;
        let field=raw["name"].as_str().unwrap_or("").to_owned();
        if raw["kind"]!="regex" || field.is_empty(){
            return Err(ParseError::Data("unsafe addition source".into()));
        }
        verify_learned_regex(&addition.pattern)?;
        raw["pattern"]=Value::String(addition.pattern.clone());
        if field=="seasons"||field=="episodes" {
            raw["learned_tv_guard"]=Value::Bool(true);
        }
        rows.push(raw);
    }
    ParserEngine::from_json(&document.to_string())
}

// Caches exact immutable candidate engines across repeated background evidence
// replays. Keep the complete rule input as the key (not a 64-bit fingerprint)
// so a hash collision cannot cause an incorrect validation result. Bounded to
// six generations; normal API parses never acquire this mutex.
static REPLAY_ENGINE_CACHE: Lazy<Mutex<VecDeque<(String,Arc<ParserEngine>)>>> =
    Lazy::new(|| Mutex::new(VecDeque::new()));
static REPLAY_CACHE_HITS:std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static REPLAY_CACHE_BUILDS:std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Background-only cache instrumentation, exposed via /api/ml/status.
pub fn replay_cache_status()->Value{
    use std::sync::atomic::Ordering;
    json!({"entries":REPLAY_ENGINE_CACHE.lock().map(|c|c.len()).unwrap_or(0),
        "max_entries":6,
        "hits":REPLAY_CACHE_HITS.load(Ordering::Relaxed),
        "compiled_generations":REPLAY_CACHE_BUILDS.load(Ordering::Relaxed),
        "regex_cache_entries":COMPILED_REGEX_CACHE.lock()
            .map(|cache|cache.entries.len()).unwrap_or(0),
        "regex_cache_max_entries":768,
        "regex_cache_hits":REGEX_CACHE_HITS.load(Ordering::Relaxed),
        "regex_compilations":REGEX_CACHE_BUILDS.load(Ordering::Relaxed)})
}
fn compiled_replay_engine(
    patches:&[HandlerPatch],additions:&[HandlerAddition],
    corrections:&[HandlerCorrection]
)->Result<Arc<ParserEngine>,ParseError>{
    let key=format!("{patches:?}|{additions:?}|{corrections:?}");
    if let Ok(mut cache)=REPLAY_ENGINE_CACHE.lock(){
        if let Some(index)=cache.iter().position(|(stored,_)|stored==&key){
            if let Some(entry)=cache.remove(index){
                let engine=Arc::clone(&entry.1);
                cache.push_back(entry);
                REPLAY_CACHE_HITS.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
                return Ok(engine);
            }
        }
    }
    // Compile without holding the cache lock. A concurrent compile is safe;
    // only immutable, successfully compiled generations enter the cache.
    let engine=Arc::new(compile_learned_engine(patches,additions,corrections)?);
    REPLAY_CACHE_BUILDS.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut cache)=REPLAY_ENGINE_CACHE.lock(){
        if !cache.iter().any(|(stored,_)|stored==&key){
            if cache.len()>=6{cache.pop_front();}
            cache.push_back((key,Arc::clone(&engine)));
        }
    }
    Ok(engine)
}

/// Test the COMPLETE candidate parser, including existing technical and
/// TV overlays, before changing a live rule. New corrections must improve
/// the actual installed parser combination, not merely a bare regex sample.
pub fn replay_handler_rules(
    patches:&[HandlerPatch],additions:&[HandlerAddition],
    corrections:&[HandlerCorrection],titles:&[String]
)->Result<Vec<Map<String,Value>>,ParseError>{
    if titles.len()>128{return Err(ParseError::Data(
        "corrective replay corpus too large".into()));}
    let additions=effective_handler_additions(patches,additions,corrections);
    let candidate=compiled_replay_engine(patches,&additions,corrections)?;
    struct RestoreReplay;
    impl Drop for RestoreReplay{
        fn drop(&mut self){
            REPLAY_ENGINE.with(|slot|{*slot.borrow_mut()=None;});
        }
    }
    REPLAY_ENGINE.with(|slot|{
        if slot.borrow().is_some(){return Err(ParseError::Data(
            "nested corrective replay".into()));}
        *slot.borrow_mut()=Some(candidate);
        Ok(())
    })?;
    let _restore=RestoreReplay;
    titles.iter().map(|title|parse_title(title,false)).collect()
}
/// Universal fail-closed pre-publication guard for *every* learned
/// regex publisher (technical, TV, generic, source replacement). Unlike an
/// isolated pattern check, this compares complete public parser outputs
/// against the currently installed parser on known-correct representative
/// releases, including titles, years, multi-episode ranges and metadata.
pub fn verify_live_regression_corpus(
    patches:&[HandlerPatch],additions:&[HandlerAddition],
    corrections:&[HandlerCorrection]
)->Result<(),ParseError>{
    // Shadow-training mode must never block queue progression or publish
    // anything. Candidate replay still performs its own evidence checks.
    if !learned_regex_publication_enabled(){return Ok(());}
    const PROTECTED:&[&str]=&[
        "Dune.2021.1080p.BluRay.x265",
        "Dune.1984.1080p.BluRay",
        "Breaking.Bad.S01E01.1080p.BluRay",
        "The.Voice.US.S03E02.1080p.WEB-DL",
        "The.Office.US.S02E03.1080p.WEB-DL",
        "The.Simpsons.S10E05.1080p.WEB-DL",
        "Bobs.Burgers.S10E05.720p.WEB.x264",
        "90.Day.Fiance.S12E15.1080p.WEB",
        "Frieren.Beyond.Journeys.End.S01E02.1080p",
        "Bleach.Episode.1067.1080p",
        "One.Piece.Episode.1067.1080p",
        "Food.Wars.The.Third.Plate.S03E11.1080p",
        "The.Danish.Girl.2015.1080p",
        "The.German.Connection.2005.1080p",
        "The100.2014.S01E01.1080p",
        "Example.S01E01.S02E02.1080p",
        // Do not freeze S01E01-E04 as a known-correct parse: repairing
        // underextracted explicit ranges is an intended TV improvement.
        "Example.2025.1080p.DDP5.1.HDR",
        "Film.1917.2019.2160p.BluRay",
        "The.Ultimate.Edition.2025.1080p",
        "Movie.2005.1080p.WEB-DL",
        "S01E01.1999.Movie.Title.1080p",
        "Example.Movie.2025.Ultimate Edition.1080p.WEB-DL",
    ];
    let titles=PROTECTED.iter().map(|s|(*s).to_owned())
        .collect::<Vec<_>>();
    let baseline=titles.iter().map(|s|parse_title(s,false))
        .collect::<Result<Vec<_>,_>>()?;
    let proposed=replay_handler_rules(patches,additions,corrections,&titles)?;
    if proposed!=baseline{
        return Err(ParseError::Data(
            "learned regex changed a protected, previously correct parser result"
                .into()));
    }
    Ok(())
}
/// Compatibility helper for isolated parser-regression tests.
pub fn replay_corrective_regex(
    corrections:&[HandlerCorrection],titles:&[String]
)->Result<Vec<Map<String,Value>>,ParseError>{
    replay_handler_rules(&[],&[],corrections,titles)
}
fn verify_learned_regex(pattern:&str)->Result<(),ParseError>{
    if !(4..=512).contains(&pattern.len()){
        return Err(ParseError::Data("invalid learned regex length".into()));
    }
    // Require the Rust linear-time regex subset even though trusted
    // legacy MatchLab handlers may use PCRE2-specific constructs.
    let safe=regex::RegexBuilder::new(pattern)
        .size_limit(256*1024).build()
        .map_err(|e|ParseError::Regex(e.to_string()))?;
    if safe.is_match("") {
        return Err(ParseError::Data("zero-width learned regex prohibited".into()));
    }
    Ok(())
}

static ENGINE: Lazy<ParserEngine> =
    Lazy::new(|| ParserEngine::from_json(HANDLERS_JSON).expect("valid generated handler table"));

#[cfg(test)]
mod live_handler_catalog_tests {
    use super::*;
    #[test]
    fn full_handler_catalog_exposes_original_rules_and_all_field_families(){
        let rules=existing_regex_rules();
        assert!(rules.len()>400);
        for field in ["title","year","seasons","episodes","resolution",
            "codec","quality","languages","network","edition"]{
            assert!(rules.iter().any(|r|r["field"]==field),
                "source parser catalogue missing {field}");
        }
    }
    #[test]
    fn learned_additions_are_deduplicated_by_field_and_effective_regex(){
        let catalogue=existing_regex_rules();
        let source=catalogue.iter().find(|row|
            row["field"]=="episodes" &&row["transform"]=="array(integer)"
            &&row["options"]["remove"]==false
        ).expect("native episode handler");
        let source_index=source["index"].as_u64().unwrap() as usize;
        let pattern=r"(?i)(?:^|[._ -])s[0-9]{1,3}[._ -]*e([0-9]{1,5})(?:$|[._ -])";
        let addition=HandlerAddition{source_index,pattern:pattern.to_owned()};
        assert_eq!(effective_handler_additions(
            &[],&[addition.clone(),addition.clone()],&[]).len(),1);
        let correction=HandlerCorrection{
            source_index,pattern:pattern.to_owned(),is_range:false};
        assert!(effective_handler_additions(&[],&[addition.clone()],&[correction])
            .is_empty(),"a corrective rule must not also be appended");
        let native=HandlerAddition{
            source_index,pattern:source["pattern"].as_str().unwrap().to_owned()};
        assert!(effective_handler_additions(&[],&[native],&[])
            .is_empty(),"the source parser already owns this exact regex");
    }
    #[test]
    fn a_source_replacement_cannot_duplicate_its_alternative_as_an_addition(){
        let source=existing_regex_rules().into_iter().find(|row|
            row["field"]=="codec" &&row["transform"]=="value('hevc')"
            &&row["pattern"].is_string()
        ).unwrap();
        let index=source["index"].as_u64().unwrap() as usize;
        let original=source["pattern"].as_str().unwrap().to_owned();
        let extra=r"(?i)(?:^|[._ -])FUTUREHEVC(?:$|[._ -])";
        let patch=HandlerPatch{index,original_pattern:original.clone(),
            replacement_pattern:format!("(?:{original})|(?:{extra})")};
        let add=HandlerAddition{source_index:index,pattern:extra.into()};
        assert!(effective_handler_additions(&[patch],&[add],&[]).is_empty());
    }
    #[test]
    fn a_noop_learned_addition_has_the_same_effective_revision(){
        let source=existing_regex_rules().into_iter().find(|entry|
            entry["field"]=="codec" &&entry["pattern"]==r"\bavc\b"
        ).expect("existing codec handler");
        let inert=HandlerAddition{source_index:source["index"].as_u64()
            .unwrap() as usize,pattern:source["pattern"].as_str().unwrap().to_owned()};
        let normalized=effective_handler_additions(&[],&[inert],&[]);
        assert!(normalized.is_empty());
        assert_eq!(stable_patch_hash(&[],&normalized,&[]),
            stable_patch_hash(&[],&[],&[]));
    }
    #[test]
    fn learned_regex_addition_uses_native_matchlab_field_transform(){
        let sources=existing_regex_rules();
        let original=sources.iter().find(|entry|
            entry["field"]=="codec" &&entry["transform"]=="value('hevc')"
        ).expect("trusted hevc parser handler");
        let index=original["index"].as_u64().unwrap() as usize;
        let mut doc:Value=serde_json::from_str(HANDLERS_JSON).unwrap();
        let handlers=doc["handlers"].as_array_mut().unwrap();
        let mut extra=handlers[index].clone();
        extra["pattern"]=json!(r"(?i)(?:^|[._ -])FUTUREHEVC(?:$|[._ -])");
        handlers.push(extra);
        let engine=ParserEngine::from_json(&doc.to_string()).unwrap();
        let before=ENGINE.parse("Example.FUTUREHEVC.1080p",false).unwrap();
        let result=engine.parse("Example.FUTUREHEVC.1080p",false).unwrap();
        assert!(before.get("codec").is_none());
        assert_eq!(result["codec"],"hevc");
        assert_eq!(result["resolution"],"1080p");
    }
    #[test]
    fn learned_tv_guards_reject_overlapping_coordinates_and_packs(){
        assert!(!learned_tv_ambiguous("Series.S02E07.1080p"));
        assert!(learned_tv_ambiguous("Series.S02E07.S03E08.1080p"));
        assert!(learned_tv_ambiguous("Series.S02E07-E08.1080p"));
        assert!(learned_tv_ambiguous("Series.02x07-08.1080p"));
        assert!(learned_tv_ambiguous("Series.Season.2.Episode.7-8.1080p"));
    }
    #[test]
    fn unverified_non_tv_regex_cannot_override_nonempty_values(){
        let source=existing_regex_rules().into_iter().find(|r|
            r["field"]=="edition" &&r["transform"]=="value('Ultimate Edition')")
            .expect("trusted native edition rule");
        let correction=HandlerCorrection{
            source_index:source["index"].as_u64().unwrap() as usize,
            pattern:r"(?i)(?:^|[ ._-])(Ultimate[ ._-]+Edition)(?:$|[ ._-])".into(),
            is_range:false
        };
        assert!(compile_learned_engine(&[],&[],&[correction]).is_err(),
            "an arbitrary scalar field must not accept a high-priority rewrite");
    }
    #[test]
    fn universal_regression_guard_rejects_cross_field_false_positives(){
        let source=existing_regex_rules().into_iter().find(|r|
            r["field"]=="codec"&&r["transform"]=="value('hevc')"
            &&r["options"]["skipIfAlreadyFound"]==true).unwrap();
        let addition=HandlerAddition{
            source_index:source["index"].as_u64().unwrap() as usize,
            pattern:r"(?i)(?:^|[._ -])(Dune)(?:$|[._ -])".into()
        };
        assert!(verify_live_regression_corpus(&[],&[addition],&[]).is_err(),
            "learning must not convert a legitimate film-title token into codec metadata");
        assert!(verify_live_regression_corpus(&[],&[],&[]).is_ok());
    }
    #[test]
    fn live_regex_kill_switch_requires_explicit_opt_out(){
        assert!(live_regex_allowed(None));
        assert!(live_regex_allowed(Some("true")));
        for value in ["false","FALSE","off","0","no"]{
            assert!(!live_regex_allowed(Some(value)));
        }
    }
    #[test]
    fn unsafe_replacement_is_rejected_before_live_publication(){
        let old=handler_patch_revision();
        let rules=existing_regex_rules();
        let first=&rules[0];
        let patch=HandlerPatch{
            index:first["index"].as_u64().unwrap() as usize,
            original_pattern:first["pattern"].as_str().unwrap().to_owned(),
            replacement_pattern:"(?=cat).*".to_owned()
        };
        assert!(install_learned_handler_regex_with_corrections(&[patch],&[],&[]).is_err());
        assert_eq!(handler_patch_revision(),old);
    }
}

static BEFORE_TITLE_MATCH_REGEX: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^\[([^\[\]]+)\]").expect("valid regex"));
static DIGITS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d+").expect("valid regex"));
static EXPLICIT_EPISODE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:[st]\d{1,3}(?:[ ._-]*e\d{1,4})?|e(?:p(?:isode)?)?[ ._-]*\d{1,4})\b")
        .expect("valid regex")
});
static NON_WORD_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\W+").expect("valid regex"));
static LATIN_IN_PARENS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\(([^()]*)\)").expect("valid regex"));
static PARENS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\([^()]*\)").expect("valid regex"));
static HANDLE_VOLUMES_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bvol(?:ume)?[. -]*(\d{1,2})").expect("valid regex"));
static HANDLE_EPISODES_BEGINNING_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(?:[ .]+-[ .]+|[\[(][ .]*)(\d{1,4})(?:a|b|v\d|\.\d)?(?:\W|$)(?!movie|film|\d+)",
    )
    .expect("valid regex")
});
static HANDLE_EPISODES_MIDDLE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(?:[\[(\-][ .]?)?(\d{1,4})(?:a|b|v\d)?(?:\W|$)(?!movie|film)(?!\[(480|720|1080)\])",
    )
    .expect("valid regex")
});
static ANIME_SPECIAL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"One.*?Piece|Bleach|Naruto").expect("valid regex"));
static ANIME_EP_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\b\d{1,4}\b").expect("valid regex"));
static INFER_PT_EP_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)capitulo|ao").expect("valid regex"));
static INFER_PT_TITLE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)dublado").expect("valid regex"));

const NON_ENGLISH_CHARS: &str = "\u{3040}-\u{30ff}\u{3400}-\u{4dbf}\u{4e00}-\u{9fff}\u{f900}-\u{faff}\u{ff66}-\u{ff9f}\u{0400}-\u{04ff}\u{0600}-\u{06ff}\u{0750}-\u{077f}\u{0c80}-\u{0cff}\u{0d00}-\u{0d7f}\u{0e00}-\u{0e7f}";
static RUSSIAN_CAST_REGEX: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\([^)]*[\u0400-\u04ff][^)]*\)$|/.*\(.*\)$").expect("valid regex"));
static ALT_TITLES_REGEX: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"[^/|(]*[{NON_ENGLISH_CHARS}][^/|]*[/|]|[/|][^/|(]*[{NON_ENGLISH_CHARS}][^/|]*"
    ))
    .expect("valid regex")
});
static NOT_ALLOWED_SYMBOLS_AT_START_AND_END: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"^[^\w{NON_ENGLISH_CHARS}#\[【★]+|[ \-:/\\\[\|{{(#$&^]+$"
    ))
    .expect("valid regex")
});
static REMAINING_NOT_ALLOWED_SYMBOLS_AT_START_AND_END: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"^[^\w{NON_ENGLISH_CHARS}#]+|]$")).expect("valid regex"));
static REDUNDANT_SYMBOLS_AT_END: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[ \-:./\\]+$").expect("valid regex"));
static EMPTY_BRACKETS_REGEX: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\(\s*\)|\[\s*\]|\{\s*\}").expect("valid regex"));
static PARANTHESES_WITHOUT_CONTENT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\(\W*\)|\[\W*\]|\{\W*\}").expect("valid regex"));
static MOVIE_REGEX: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(?:\[|\()movie(?:\)|\])").expect("valid regex"));
static STAR_REGEX_1: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(?:\[|【|★).*(?:\]|】|★)[ .]?(.+)").expect("valid regex"));
static STAR_REGEX_2: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(.+)[ .]?(?:\[|【|★).*(?:\]|】|★)$").expect("valid regex"));
static MP3_REGEX: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bmp3$").expect("valid regex"));
static SPACING_REGEX: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s+").expect("valid regex"));
static SPECIAL_CHAR_SPACING: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[\-\+\_\{\}\[\]]\W{2,}").expect("valid regex"));
static BLURAY_HINT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bblu[ .-]*ray\b").expect("valid regex"));
static MOVIE_EP_PREFIX_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\b(?:movie|film)\s*-\s*\d+\s*-").expect("valid regex"));
static SCI_FI_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bsci[ .-]?fi\b").expect("valid regex"));
static GERMAN_HINT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:GER|DEU|german|alem[aã]o|deutsch)\b|(?<=\.)de(?=\.)")
        .expect("valid regex")
});
static RAW_SITE_TLD_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bwww\.[a-z0-9_-]+\.(nl|fi|se|tel)\b").expect("valid regex"));
static DE_CODE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\bDE\b").expect("valid regex"));
static UPPER_LANG_CODE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b[A-Z]{2,3}\b").expect("valid regex"));

const MONTH_MAPPING: &[(&str, &str)] = &[
    (r"\bJanu\b", "Jan"),
    (r"\bFebr\b", "Feb"),
    (r"\bMarc\b", "Mar"),
    (r"\bApri\b", "Apr"),
    (r"\bMay\b", "May"),
    (r"\bJune\b", "Jun"),
    (r"\bJuly\b", "Jul"),
    (r"\bAugu\b", "Aug"),
    (r"\bSept\b", "Sep"),
    (r"\bOcto\b", "Oct"),
    (r"\bNove\b", "Nov"),
    (r"\bDece\b", "Dec"),
];
static MONTH_REGEXES: Lazy<Vec<(Regex, &'static str)>> = Lazy::new(|| {
    MONTH_MAPPING
        .iter()
        .map(|(pat, replacement)| {
            (
                Regex::new(&format!("(?i){pat}")).expect("valid month regex"),
                *replacement,
            )
        })
        .collect()
});

static LANGUAGES_TRANSLATION_TABLE: Lazy<HashMap<&'static str, &'static str>> = Lazy::new(|| {
    HashMap::from([
        ("en", "English"),
        ("ja", "Japanese"),
        ("zh", "Chinese"),
        ("ru", "Russian"),
        ("ar", "Arabic"),
        ("pt", "Portuguese"),
        ("es", "Spanish"),
        ("fr", "French"),
        ("de", "German"),
        ("it", "Italian"),
        ("ko", "Korean"),
        ("hi", "Hindi"),
        ("bn", "Bengali"),
        ("pa", "Punjabi"),
        ("mr", "Marathi"),
        ("gu", "Gujarati"),
        ("ta", "Tamil"),
        ("te", "Telugu"),
        ("kn", "Kannada"),
        ("ml", "Malayalam"),
        ("th", "Thai"),
        ("vi", "Vietnamese"),
        ("id", "Indonesian"),
        ("tr", "Turkish"),
        ("he", "Hebrew"),
        ("fa", "Persian"),
        ("uk", "Ukrainian"),
        ("el", "Greek"),
        ("lt", "Lithuanian"),
        ("lv", "Latvian"),
        ("et", "Estonian"),
        ("pl", "Polish"),
        ("cs", "Czech"),
        ("sk", "Slovak"),
        ("hu", "Hungarian"),
        ("ro", "Romanian"),
        ("bg", "Bulgarian"),
        ("sr", "Serbian"),
        ("hr", "Croatian"),
        ("sl", "Slovenian"),
        ("nl", "Dutch"),
        ("da", "Danish"),
        ("fi", "Finnish"),
        ("sv", "Swedish"),
        ("no", "Norwegian"),
        ("ms", "Malay"),
        ("la", "Latino"),
    ])
});

fn adult_keywords() -> impl Iterator<Item = &'static str> {
    include_str!("../data/combined-keywords.txt")
        .lines()
        .map(str::trim)
        .filter(|keyword| !keyword.is_empty())
}

static ADULT_KEYWORDS: Lazy<AhoCorasick> = Lazy::new(|| {
    AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .build(adult_keywords())
        .expect("valid adult keyword automaton")
});

#[cfg(test)]
mod tests {
    #[test]
    fn labelled_episode_matches_former_per_call_pattern(){
        let titles=["Show.2004.E2004.720p","Show 2004 Ep 264 x265","Show.E02004.2004",
            "Show.2004.x264","Show.E20040.2004","Show.ep.264.E5","Show.E5.E2004",
            "Show.cap.2004","Show.Episode#2004-","Show.серия 264","Show.2004",
            "ShowE2004","Show.E2004x","Show.E2004","Show.e00264.mkv","Show.E99999999999999999999"];
        for raw in titles { for episode in [264,265,1999,2004,2100] {
            let former=Regex::new(&format!(
                r"(?i)(?:^|[^a-z0-9])(?:e|ep|episode|cap|серия)[ ._#-]*0*{episode}(?:$|[^0-9])"))
                .unwrap().is_match(raw).unwrap();
            assert_eq!(labelled_episode(raw,episode).unwrap(),former,"{raw} {episode}");
        }}
    }

    use super::*;

    #[test]
    fn cached_pcre2_preserves_case_flags_and_parser_results(){
        let sensitive=compile_regex(r"\bBR\b",false).unwrap();
        let insensitive=compile_regex(r"\bBR\b",true).unwrap();
        let same=compile_regex(r"\bBR\b",true).unwrap();
        assert!(!sensitive.is_match(b"br").unwrap());
        assert!(insensitive.is_match(b"br").unwrap());
        assert_eq!(same.is_match(b"br").unwrap(),
            insensitive.is_match(b"br").unwrap());
        let titles=vec!["Bleach.S17E01.1080p.WEB-DL".to_owned(),
            "The.Daily.Show.2018.02.13.1080p.WEB-DL".to_owned(),
            "Movie.2025.2160p.BluRay".to_owned()];
        let expected=replay_handler_rules(&[],&[],&[],&titles).unwrap();
        let cached=replay_handler_rules(&[],&[],&[],&titles).unwrap();
        assert_eq!(expected,cached,"compiled generation cache changed parser semantics");
    }

    #[test]
    fn date_field_normalizes_release_formats_without_inventing_episodes() {
        // All dates are published in one ISO-8601 date field. The matcher,
        // not the parser, resolves the date to IMDb season/episode.
        let cases = [
            ("The.Daily.Show.2026.11.10.1080p.WEB-DL", "2026-11-10"),
            ("The_Daily_Show_2026_11_10_WEB-DL", "2026-11-10"),
            ("The.Daily.Show.2026-11-10.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.2026/11/10.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.2026/11/30.1080p.WEB-DL", "2026-11-30"),
            ("The.Daily.Show.2026/2/9.1080p.WEB-DL", "2026-02-09"),
            ("The.Daily.Show.10/11/2026.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.2026.2.9.1080p.WEB-DL", "2026-02-09"),
            ("The.Daily.Show.10.11.2026.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.9-2-2026.1080p.WEB-DL", "2026-02-09"),
            ("The.Daily.Show.November.10.2026.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.2026-Nov-10.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.10th.November.2026.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.20261110.1080p.WEB-DL", "2026-11-10"),
            ("The.Daily.Show.11.30.2026.1080p.WEB-DL", "2026-11-30"),
            ("The.Daily.Show.2024.02.29.1080p.WEB-DL", "2024-02-29"),
            ("The.Daily.Show.2031.12.31.1080p.WEB-DL", "2031-12-31"),
        ];
        for (release, expected) in cases {
            let parsed=parse_title(release,false).unwrap();
            assert_eq!(parsed.get("date").and_then(Value::as_str),Some(expected),
                "{release} => {parsed:?}");
            assert_eq!(parsed["seasons"],json!([]),"{release}");
            assert_eq!(parsed["episodes"],json!([]),"{release}");
            assert!(parsed["title"].as_str().is_some_and(|s|
                s.to_ascii_lowercase().contains("daily")),
                "date handler damaged title: {release} => {parsed:?}");
        }
        let directory=parse_title(
            "The.Daily.Show/Season.27/Show.S27E45.1080p.WEB-DL",false).unwrap();
        assert!(directory.get("date").is_none(),
            "path separators must not create an airdate");
        assert_eq!(directory["seasons"],json!([27]));
        assert_eq!(directory["episodes"],json!([45]));
        for release in [
            "The.Daily.Show.2026.02.30.1080p.WEB-DL",
            "The.Daily.Show.2025.02.29.1080p.WEB-DL",
            "The.Daily.Show.2026.13.01.1080p.WEB-DL",
            "The.Daily.Show.20261301.WEB-DL",
            "Breaking.Bad.S02E03.1080p.WEB-DL",
            "Movie.Title.2026.1080p.BluRay",
        ] {
            let parsed=parse_title(release,false).unwrap();
            assert!(parsed.get("date").is_none(),
                "invalid date should not be exposed: {release} => {parsed:?}");
        }
    }

    #[test]
    fn unicode_slash_airdates_remain_one_release_component() {
        for (release,title) in [
            ("新闻.2026/11/10.1080p.WEB-DL", "新闻"),
            ("Новости.10/11/2026.1080p.WEB-DL", "Новости"),
            ("Dagsrevyen/新闻.2026/11/10.1080p.WEB-DL", "新闻"),
        ] {
            let parsed=parse_title(release,false).unwrap();
            assert_eq!(parsed["date"],"2026-11-10","{release}: {parsed:?}");
            assert_eq!(parsed["title"],title,"{release}: {parsed:?}");
            assert_eq!(parsed["seasons"],json!([]),"{release}: {parsed:?}");
            assert_eq!(parsed["episodes"],json!([]),"{release}: {parsed:?}");
        }
        for release in ["新闻/2026/11/10.mkv","Новости.2026/02/30.mkv"] {
            assert!(parse_title(release,false).unwrap().get("date").is_none(),
                "numeric directories and invalid dates are not broadcast dates: {release}");
        }
    }

    #[test]
    fn dot_hack_double_slash_is_part_of_the_title(){
        for (raw,title) in [(".hack//Roots S01E01 1080p","hack//Roots"),
            ("[Group] .hack//Roots - 01 [1080p]","hack//Roots"),
            (".hack//SIGN - 05","hack//SIGN")]{
            let parsed=parse_title(raw,false).unwrap();
            assert_eq!(parsed["title"],title,"{raw}");
        }
        // Real folders and URLs are unaffected.
        assert_eq!(split_release_path("Show/Season 1/Show.S01E01.mkv").len(),3);
        assert_eq!(split_release_path(".hidden/Show.S01E01.mkv").len(),2);
        assert_eq!(split_release_path("Show//Show.S01E01.mkv").len(),2);
    }

    #[test]
    fn malformed_annotations_do_not_swallow_path_separators() {
        for opening in ["[", "【", "(", "{"] {
            let parent=format!("{opening}broken publisher");
            let raw=format!("{parent}/Example.Show.S01/S01E02.mkv");
            assert_eq!(split_release_path(&raw),
                vec![parent.as_str(),"Example.Show.S01","S01E02.mkv"]);
            let parsed=parse_title(&raw,false).unwrap();
            assert_eq!(parsed["title"],"Example Show","{raw}: {parsed:?}");
            assert_eq!(parsed["seasons"],json!([1]),"{raw}: {parsed:?}");
            assert_eq!(parsed["episodes"],json!([2]),"{raw}: {parsed:?}");
        }
        assert_eq!(split_release_path(
            "【broken/[site https://example.org/download]Show.S01/S01E02.mkv"),
            vec!["【broken","[site https://example.org/download]Show.S01","S01E02.mkv"]);
        assert_eq!(split_release_path(
            "[site https://example.org/a(b)/download]Show.S01/S01E02.mkv"),
            vec!["[site https://example.org/a(b)/download]Show.S01","S01E02.mkv"]);
    }

    #[test]
    fn one_letter_work_titles_can_be_inherited_from_parent_folders() {
        for title in ["V", "X", "M"] {
            assert!(!generic_path_title(title));
            let raw=format!("{title}.1984/S01E02.mkv");
            let parsed=parse_title(&raw,false).unwrap();
            assert_eq!(parsed["title"],title,"{raw}: {parsed:?}");
            assert_eq!(parsed["year"],1984,"{raw}: {parsed:?}");
            assert_eq!(parsed["seasons"],json!([1]),"{raw}: {parsed:?}");
            assert_eq!(parsed["episodes"],json!([2]),"{raw}: {parsed:?}");
        }
        assert!(generic_path_title("S"));
        assert!(generic_path_title("E"));
    }

    #[test]
    fn guarded_cleaner_normalizes_unicode_and_ascii_whitespace() {
        for whitespace in ["\u{00a0}","\u{2003}","\u{202f}","\u{000b}"] {
            let raw=format!("Example{whitespace}{whitespace}Show");
            assert_eq!(clean_title_impl::<true>(&raw),"Example Show");
            assert_eq!(clean_title_impl::<true>(&raw),clean_title_impl::<false>(&raw));
            let parsed=parse_title(&format!("{raw}.S01E02.1080p"),false).unwrap();
            assert_eq!(parsed["title"],"Example Show","{parsed:?}");
        }
    }

    #[test]
    fn unmarked_anime_batch_does_not_claim_only_its_last_episode(){
        let parsed=parse_title("bleach_320 - 400",false).unwrap();
        let candidate=&parsed["anime_episode_range_candidate"];
        assert_eq!(candidate["title"],"bleach");
        assert_eq!(candidate["start"],320);
        assert_eq!(candidate["end"],400);
        assert_eq!(candidate["verified"],false);
        // /parse is metadata-free; only /match can verify a batch. Until
        // then, neither the final endpoint nor a single-episode hint wins.
        assert_eq!(parsed["episodes"],json!([]));
        assert!(!parsed.contains_key("anime_episode_candidate"));
    }

    const EQUIVALENCE_TITLES: &[&str] = &[
        "Deadpool 2016 1080p BluRay x264 DTS-JYK",
        "The.Walking.Dead.S05E03.720p.WEB-DL.x264-ASAP[ettv]",
        "Game.of.Thrones.S01-S08.COMPLETE.1080p.WEB-DL.DDP5.1.H.264-GoT",
        "[SubsPlease] Sousou no Frieren - 28 (1080p) [F1FF71EB].mkv",
        "Oppenheimer.2023.IMAX.2160p.UHD.BluRay.REMUX.DV.HDR10.HEVC.TrueHD.7.1.Atmos-FGT",
        "Spider-Man.No.Way.Home.2021.2160p.WEB-DL.DDP5.1.Atmos.HDR.HEVC-EVO[TGx]",
        "One Piece - 1071 (1080p) [Multi-Subs] [Dual-Audio] [x264]",
        "www.Torrenting.com - Anatomy Of A Fall (2023) 1080p WEBRip x265 10bit AAC",
        "Mission.Impossible.Pentalogy.1996-2015.1080p.BluRay.x264.AAC.5.1",
        "Мстители: Война бесконечности / Avengers: Infinity War (2018) BDRip 1080p",
        "(Hi10)_Re_Zero_Shin_Henshuu-ban_-_02v2_(720p)_(DDY)_(72006E34).mkv",
        "Movie remaſtered uncenſored 720p",
        "Kelvin K sign 1080p WEB-DL",
        "Show.S02E04.2024.06.12.GERMAN.DL.2160p.WEB.H265.DV.HDR.DDP5.1",
        "Title.2024.1080p.BluRay.REMUX.DTS-HD.MA.7.1.TrueHD.Atmos.10bit",
        "Title S01E01-E08 COMPLETE MULTi DUBBED SUBBED 1080p NF WEB-DL",
        "Wonder.Woman.1984.2020.3D.1080p.BluRay.x264-SURCODE[rarbg]",
        "Movie.vietnamese.1080p.WEB-DL",
        "Movie.norwegian.1080p.BluRay",
        "004 - Male Unbonding - [DVD].avi",
        " not to be present for ",
        "",
    ];

    #[test]
    fn prefilter_is_equivalent_to_full_handler_scan() {
        for title in EQUIVALENCE_TITLES {
            let filtered = ENGINE
                .parse_context_impl::<true>(title, false)
                .expect("filtered parse");
            let exhaustive = ENGINE
                .parse_context_impl::<false>(title, false)
                .expect("exhaustive parse");
            assert_eq!(filtered.result, exhaustive.result, "{title:?}");
            assert_eq!(
                filtered.working_title, exhaustive.working_title,
                "{title:?}"
            );
            assert_eq!(filtered.end_of_title, exhaustive.end_of_title, "{title:?}");
        }

        let fragments = [
            "Movie",
            "S01E02",
            "1080p",
            "BluRay",
            "WEB-DL",
            "REMUX",
            "x265",
            "10bit",
            "DTS-HD",
            "Atmos",
            "MULTi",
            "sample",
            "trailer",
            "COMPLETE",
            "www.site.com",
            "XXX",
            "[Group]",
            "Мстители",
            "日本語",
            "remaſtered",
            "K",
            "2024",
            ".mkv",
            "-",
            "_",
            " ",
        ];
        let separators = [".", " ", "-", "_", "/", "[", "]"];
        let mut state = 0x9e37_79b9_u32;
        for _ in 0..256 {
            let mut title = String::new();
            for _ in 0..2 + state as usize % 7 {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                title.push_str(fragments[state as usize % fragments.len()]);
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                title.push_str(separators[state as usize % separators.len()]);
            }
            let filtered = ENGINE
                .parse_context_impl::<true>(&title, false)
                .expect("filtered parse");
            let exhaustive = ENGINE
                .parse_context_impl::<false>(&title, false)
                .expect("exhaustive parse");
            assert_eq!(filtered.result, exhaustive.result, "{title:?}");
            assert_eq!(
                filtered.working_title, exhaustive.working_title,
                "{title:?}"
            );
            assert_eq!(filtered.end_of_title, exhaustive.end_of_title, "{title:?}");
        }
    }

    #[test]
    fn clean_title_guards_are_equivalent() {
        for title in EQUIVALENCE_TITLES {
            assert_eq!(
                clean_title_impl::<true>(title),
                clean_title_impl::<false>(title),
                "{title:?}"
            );
        }
    }

    #[test]
    fn embedded_e_release_codes_do_not_invent_enormous_episodes(){
        let potion=parse_title(
            "Potion danomi de Ikinobimasu 04 480p Multiple Subtitle 3E121247 Erai raws TGx",false).unwrap();
        assert!(!potion["episodes"].as_array().unwrap().contains(&json!(121247)));
        assert!(potion["title"].as_str().unwrap().to_lowercase().contains("potion"));
        let diary=parse_title("survive - Scumbag sage's diary (2020) [RE301085]",false).unwrap();
        assert!(diary["episodes"].as_array().unwrap().is_empty());
        assert!(diary["title"].as_str().unwrap().to_lowercase().contains("survive"));
        let the100=parse_title("The100.s01",false).unwrap();
        assert!(the100["title"].as_str().unwrap().to_lowercase().contains("the100"),
            "title should not be truncated to Th: {the100:?}");
        assert_eq!(the100["seasons"],json!([1]));
        assert!(the100["episodes"].as_array().unwrap().is_empty());
        // Do not break legitimately embedded season-episode coordinates.
        let explicit=parse_title("Show.S01E06.1080p",false).unwrap();
        assert_eq!(explicit["seasons"],json!([1]));
        assert_eq!(explicit["episodes"],json!([6]));
        let bare=parse_title("Show.E06.1080p",false).unwrap();
        assert_eq!(bare["episodes"],json!([6]));
    }

    #[test]
    fn weak_season_leaf_inherits_descriptive_parent_title(){
        let raw="Hercules: The Legendary Journeys / S6E1-8 (8) (Bruce Campbell, Garth Maxwell, Charles Siebert) [1999, 3 DVD9 + DVD5 (Custom)] MVO + Original";
        let result=parse_title(raw,false).unwrap();
        assert!(result["title"].as_str().unwrap().to_lowercase().contains("hercules"),
            "coordinate-only leaf should not override its descriptive parent: {result:?}");
        assert_eq!(result["seasons"],json!([6]));
    }

    #[test]
    fn matching_parent_folder_supplies_missing_series_year() {
        let full="Doctor.Who.2005.S01.REPACK.1080p.AMZN.WEB-DL.DDP2.0.H.264-KHEZU/Doctor.Who.S01E06.Dalek.1080p.AMZN.WEB-DL.DDP2.0.H.264-KHEZU.mkv";
        let leaf=parse_title(full.rsplit('/').next().unwrap(),false).unwrap();
        assert!(leaf.get("year").is_none(),"episode file alone has no year");
        let parsed=parse_title(full,false).unwrap();
        assert_eq!(parsed["year"],json!(2005));
        assert_eq!(parsed["seasons"],json!([1]));
        assert_eq!(parsed["episodes"],json!([6]));
        assert_eq!(parsed["title"],leaf["title"],"parent must not replace episode title");
    }

    #[test]
    fn hierarchy_inherits_year_at_each_level_with_deepest_value_winning() {
        for (input,year) in [
            ("Doctor.Who.1963.S01/Doctor.Who.2005.S01E06.mkv",2005),
            ("Doctor.Who.2005/Doctor.Who.S01E06.mkv",2005),
            ("Archive.2024/Doctor.Who.S01E06.mkv",2024),
            ("Doctor.Whom.2024/Doctor.Who.S01E06.mkv",2024),
            ("Doctor.Who.2005/Season.1/Doctor.Who.S01E06.mkv",2005),
            ("Doctor.Who.1963/Doctor.Who.2005/Doctor.Who.S01E06.mkv",2005),
            ("Doctor.Who.2005/Doctor.Who.2006.S01E06.mkv",2006),
            ("Doctor.Who.2005/Doctor.Who.2006/Doctor.Who.2007.S01E06.mkv",2007),
        ] {
            let parsed=parse_title(input,false).unwrap();
            assert_eq!(parsed["year"],json!(year),"{input}");
            assert_eq!(parsed["seasons"],json!([1]),"{input}");
            assert_eq!(parsed["episodes"],json!([6]),"{input}");
        }
        // Non-title metadata inherits through movie paths as well.
        let movie=parse_title("Movie.Name.2005.2160p/Movie.Name.mkv",false).unwrap();
        assert_eq!(movie["year"],2005);
    }

    #[test]
    fn bluray_stream_numeric_filename_inherits_nearest_real_movie_title(){
        for (input,expected_title,expected_year) in [
            ("Harry Potter and the Sorcerer's Stone/stream/0000.m2ts",
                "Harry Potter and the Sorcerer's Stone",None),
            ("Harry Potter and the Sorcerer's Stone/BDMV/STREAM/00000.m2ts",
                "Harry Potter and the Sorcerer's Stone",None),
            ("Harry Potter and the Sorcerer's Stone (2001)/BDMV/STREAM/00001.M2TS",
                "Harry Potter and the Sorcerer's Stone",Some(2001)),
            ("Harry Potter (2001-2012)/Harry Potter and the Sorcerer's Stone/STREAM/0000.m2ts",
                "Harry Potter and the Sorcerer's Stone",None),
        ]{
            let parsed=parse_title(input,false).unwrap();
            assert!(bluray_movie_stream_path(input));
            assert_eq!(parsed["title"],json!(expected_title),"{input}: {parsed:?}");
            assert_eq!(parsed.get("year").and_then(Value::as_i64),
                expected_year.map(i64::from),"{input}: {parsed:?}");
            assert_eq!(parsed["seasons"],json!([]),"{input}: {parsed:?}");
            assert_eq!(parsed["episodes"],json!([]),"{input}: {parsed:?}");
            for node in parsed["path_layers"].as_array().unwrap().iter().rev().take(2){
                assert!(node["parsed"].get("title").is_none(),
                    "technical layer cannot become a title: {input}: {parsed:?}");
            }
        }
        // Do not globally mark "Stream" as a generic title.
        assert!(!bluray_movie_stream_path("Stream/0000.m2ts"));
        assert!(!bluray_movie_stream_path("Stream/Stream.2024.mkv"));
        assert!(!bluray_movie_stream_path("Harry Potter/stream/featurette.m2ts"));
        let film=parse_title("Stream (2024)/Stream.2024.mkv",false).unwrap();
        assert_eq!(film["title"],"Stream");
        assert_eq!(film["year"],2024);
    }

    #[test]
    fn movie_collection_year_window_does_not_become_a_child_production_year(){
        for (full,expected) in [
            ("Harry Potter (2001-2012)/Harry Potter 1 (2001)",Some(2001)),
            ("Harry Potter (2001-2012)/Harry Potter 2 (2002)",Some(2002)),
            ("Harry Potter (2001-2012)/Harry Potter 8 (2011)",Some(2011)),
            ("Harry Potter (2001-2012)/Harry Potter 2 (2002)/Harry.Potter.2.mkv",Some(2002)),
            ("Harry Potter (2001-2012)/Harry Potter and the Sorcerer's Stone",None),
            ("Harry potter (2001-2012)/ harry potter and the sorcerer's stone",None),
            ("Harry Potter (2001–2012)/Harry Potter and the Sorcerer's Stone",None),
            ("Harry Potter (2001—2012)/Harry Potter and the Sorcerer's Stone",None),
            ("Harry Potter (2001-2012)/Harry Potter and the Sorcerer's Stone (2001)",Some(2001)),
        ]{
            let parsed=parse_title(full,false).unwrap();
            assert_eq!(parsed.get("year").and_then(Value::as_i64),
                expected.map(i64::from),"{full}: {parsed:?}");
            assert_eq!(parsed["seasons"],json!([]),"{full}: {parsed:?}");
            assert_eq!(parsed["episodes"],json!([]),"{full}: {parsed:?}");
            assert!(parsed["title"].as_str().is_some_and(|title|
                title.to_lowercase().starts_with("harry potter")),
                "{full}: {parsed:?}");
            let first=&parsed["path_layers"][0]["parsed"];
            assert!(first.get("year").is_none(),
                "a range endpoint must not become an inherited year: {parsed:?}");
        }
        assert_eq!(collection_year_span("Harry Potter (2001-2012)"),Some((2001,2012)));
        assert_eq!(collection_year_span("Harry Potter (2001–2012)"),Some((2001,2012)));
        assert_eq!(collection_year_span("Harry Potter (2001—2012)"),Some((2001,2012)));
        assert_eq!(collection_year_span("Harry Potter (2001)"),None);
        assert_eq!(collection_year_span("Harry Potter (2012-2001)"),None);
        // A true single-year parent still supplies metadata to yearless leaves.
        let film=parse_title("Movie Name (2001)/Movie.Name.mkv",false).unwrap();
        assert_eq!(film["year"],2001);
        // Do not erase an independent production year in the same parent.
        let extra=parse_title("Harry Potter (2001-2012) Remaster.2024/Unspecified.mkv",false).unwrap();
        assert_eq!(extra["year"],2024);
    }

    #[test]
    fn hierarchical_metadata_merges_season_episode_and_quality_independently() {
        let folder="The.Show.2005.S01.2160p.WEB-DL";
        let subfolder="Season.2.720p";
        let episode="The.Show.E06.1080p.mkv";
        let parsed=parse_title(&format!("{folder}/{subfolder}/{episode}"),false).unwrap();
        let leaf=parse_title(episode,false).unwrap();
        let parent=parse_title(folder,false).unwrap();
        assert_eq!(parsed["year"],2005);
        assert_eq!(parsed["seasons"],json!([2]));
        assert_eq!(parsed["episodes"],json!([6]));
        assert_eq!(parsed["title"],leaf["title"]);
        assert!(leaf.get("resolution").is_some(),"leaf must have resolution");
        assert_eq!(parsed["resolution"],leaf["resolution"]);
        if let Some(quality)=parent.get("quality"){
            assert_eq!(parsed["quality"],*quality);
        }

        let inherited=parse_title("The.Show.2005.S02/E06.mkv",false).unwrap();
        assert_eq!(inherited["year"],2005);
        assert_eq!(inherited["seasons"],json!([2]));
        assert_eq!(inherited["episodes"],json!([6]));
        assert!(!inherited["title"].as_str().unwrap_or("").is_empty());
    }

    #[test]
    fn sibling_episode_paths_reuse_parent_component_parses_not_episode_fields(){
        let root="MatchLab.Unique.Parent.Cache.Test.S01";
        let first=parse_title(&format!("{root}/E01.mkv"),false).unwrap();
        let second=parse_title(&format!("{root}/E02.mkv"),false).unwrap();
        assert_eq!(first["seasons"],json!([1]));
        assert_eq!(second["seasons"],json!([1]));
        assert_eq!(first["episodes"],json!([1]));
        assert_eq!(second["episodes"],json!([2]));
        // The parent parse is shared and immutable; each leaf's independent
        // coordinate still wins in the merged, whole-path result.
        assert_eq!(first["path_layers"][0],second["path_layers"][0]);
        let cached=PATH_COMPONENT_CACHE.get().unwrap().lock().unwrap();
        assert!(cached.contains_key(&(root.to_owned(),false)),
            "the parent directory must be cached across sibling files");
        assert!(cached.contains_key(&("E01.mkv".to_owned(),false)));
        assert!(cached.contains_key(&("E02.mkv".to_owned(),false)));
        drop(cached);
        // An obsolete regex generation must never leak a cached title.
        let key=("MatchLab.Obsolete.Path.Cache.S01".to_owned(),false);
        let mut wrong=Map::new();
        wrong.insert("title".into(),json!("incorrect old regex title"));
        {
            let cache=PATH_COMPONENT_CACHE.get().unwrap();
            cache.lock().unwrap().insert(key.clone(),(
                u64::MAX,std::time::Instant::now(),Arc::new(wrong)));
        }
        let current=cached_path_component(&key.0,false).unwrap();
        assert_ne!(current.get("title"),Some(&json!("incorrect old regex title")));
    }

    #[test]
    fn canonical_hierarchical_parsing_ignores_live_component_cache(){
        // ML's canonical labels must be computed from native handlers,
        // never a cached result produced by a different live generation.
        let parent="MatchLab.Canonical.Path.Cache.S01";
        let mut counterfeit=Map::new();
        counterfeit.insert("title".into(),json!("unsafe live title"));
        let key=(parent.to_owned(),false);
        let cache=PATH_COMPONENT_CACHE.get_or_init(||Mutex::new(HashMap::new()));
        cache.lock().unwrap().insert(key.clone(),(
            handler_patch_revision(),std::time::Instant::now(),Arc::new(counterfeit)));
        let parsed=parse_title_canonical(&format!("{parent}/E02.mkv"),false).unwrap();
        assert_ne!(parsed["path_layers"][0]["parsed"]["title"],
            json!("unsafe live title"));
        cache.lock().unwrap().remove(&key);
    }

    #[test]
    fn independent_path_layers_keep_fields_and_bottom_up_source_order(){
        let raw="monster/the.ed.gein.story/S01/E02.mkv";
        let parsed=parse_title(raw,false).unwrap();
        let layers=parsed.get("path_layers").and_then(Value::as_array).unwrap();
        assert_eq!(layers.len(),4);
        assert_eq!(layers[0]["raw"],"monster");
        assert_eq!(layers[1]["raw"],"the.ed.gein.story");
        assert_eq!(layers[2]["raw"],"S01");
        assert_eq!(layers[3]["raw"],"E02.mkv");
        assert_eq!(layers[0]["parsed"]["title"],"monster");
        // Each parsed field must originate from its own component;
        // only the whole-path result inherits closest valid coordinates.
        assert!(layers[0]["parsed"]["seasons"].is_null()
            ||layers[0]["parsed"]["seasons"].as_array().is_some_and(Vec::is_empty));
        assert_eq!(parsed["seasons"],json!([1]));
        assert_eq!(parsed["episodes"],json!([2]));
        // All parsed layers are a snapshot of the ORIGINAL independent
        // parses, not an accumulation of inherited ancestor fields.
        assert_ne!(layers[1]["parsed"].get("episodes"),Some(&json!([2])));
    }

    #[test]
    fn path_title_candidates_preserve_subfolder_anime_part_names() {
        let parsed=parse_title(
            "Sword Art Online/Sword Art Online Alicization/             Sword.Art.Online.S03E01.1080p.mkv",false).unwrap();
        assert_eq!(parsed["path_title_candidates"],
            json!(["Sword Art Online","Sword Art Online Alicization"]));
        // Parser does not decide which is anime: regular titles still use
        // the leaf (or nearest meaningful parent for a bare episode file).
        let leaf=parse_title("Sword.Art.Online.S03E01.1080p.mkv",false).unwrap();
        assert_eq!(parsed["title"],leaf["title"]);
        assert_eq!(parsed["seasons"],json!([3]));
        assert_eq!(parsed["episodes"],json!([1]));
    }

    #[test]
    fn child_episode_and_season_clear_parent_episode_ranges() {
        let single=parse_title("One.Piece.E768-E1064/One.Piece.S02E05.mkv",false).unwrap();
        assert_eq!(single["seasons"],json!([2]));
        assert_eq!(single["episodes"],json!([5]));
        assert!(single.get("episode_start").is_none());
        assert!(single.get("episode_end").is_none());
        assert!(single.get("episode_count").is_none());

        let season=parse_title("The.Show.S01E06/The.Show.S02",false).unwrap();
        assert_eq!(season["seasons"],json!([2]));
        assert!(season.get("episodes").is_none_or(|v|v.as_array().is_some_and(Vec::is_empty)));
    }

    #[test]
    fn same_season_and_independent_technical_fields_inherit_nearest_valid_values(){
        let same=parse_title(
            "A.Show.S06E05.720p.BluRay/Season.6.1080p/Featurette.mkv",false).unwrap();
        assert_eq!(same["seasons"],json!([6]),"{same:?}");
        assert_eq!(same["episodes"],json!([5]),"{same:?}");
        assert_eq!(same["resolution"],json!("1080p"),"{same:?}");
        assert_eq!(same["quality"],json!("BluRay"),"{same:?}");
        let different=parse_title(
            "A.Show.S06E05.720p.BluRay/Season.7.1080p/Featurette.mkv",false).unwrap();
        assert_eq!(different["seasons"],json!([7]),"{different:?}");
        assert!(different.get("episodes").is_none_or(|v|
            v.as_array().is_some_and(Vec::is_empty)),"{different:?}");
    }

    #[test]
    fn hierarchy_supports_windows_paths_and_deeper_overrides() {
        let parsed=parse_title("Doctor.Who.2005.S01\\Season.2\\Doctor.Who.2006.S03E06.mkv",false).unwrap();
        assert_eq!(parsed["year"],2006);
        assert_eq!(parsed["seasons"],json!([3]));
        assert_eq!(parsed["episodes"],json!([6]));
    }

    #[test]
    fn folder_season_pack_does_not_override_leaf_episode() {
        let parsed=parse_title("Supernatural S01-S12/S02E01",false).unwrap();
        assert_eq!(parsed["seasons"],json!([2]));
        assert_eq!(parsed["episodes"],json!([1]));
        assert!(parsed["title"].as_str().unwrap_or("").to_lowercase().contains("supernatural"));
    }

    #[test]
    fn absolute_anime_episode_ranges_keep_both_endpoints() {
        let p=parse_title("One.piece.E768-E1064",false).unwrap();
        assert_eq!(p["episode_start"],768);
        assert_eq!(p["episode_end"],1064);
        assert_eq!(p["episode_count"],297);
        assert!(absolute_episode_range("One.Piece.E1064-E768").is_none());
        assert!(absolute_episode_range("One.Piece.E0-E1064").is_none());
    }

    #[test]
    fn parallel_batch_preserves_order_and_results() {
        let titles: Vec<_> = EQUIVALENCE_TITLES
            .iter()
            .copied()
            .cycle()
            .take(64)
            .collect();
        let expected: Vec<_> = titles
            .iter()
            .map(|title| parse_title(title, false).expect("scalar parse"))
            .collect();
        assert_eq!(
            parse_many(titles.iter().copied(), false).expect("batch parse"),
            expected
        );
    }

    #[test]
    fn prefilter_removals_preserve_exhaustive_parser_behavior(){
        // Prefix/suffix removals may retain supersets of literal gates.
        // Interior removals MUST still rescan because joining two words can
        // introduce a newly required regex literal.
        let releases=[
            "The.Movie.2026.1080p.WEB-DL.x265.mkv",
            "[TGx]The.Series.S03E06.2160p.BluRay.DTS.x264",
            "The.Walking.Dead.S05E03.720p.WEB-DL.x264-ASAP[ettv]",
            "Lord of All Lords/Season 01/【发布 https://example.org】EP01.mp4",
            "[Group] BLEACH 千年血戦篇 S01E08 1080p WEB-DL",
            "Cops Seasons 1-24/6/s6e10.avi",
            "Game.Of.Thrones.2011.S02E09.1080p.WEB-DL.mkv",
            "The.Daily.Show.2018.02.13.1080p.WEB.x264.mkv",
            "[www.release.example] [Group] Show S01E01",
            "The.Matrix.1999.REMUX.2160p.HEVC.TrueHD.Atmos",
        ];
        for title in releases {
            let prefiltered=ENGINE.parse_context_impl::<true>(title,false).unwrap();
            let exhaustive=ENGINE.parse_context_impl::<false>(title,false).unwrap();
            assert_eq!(prefiltered.result,exhaustive.result,"{title}");
            assert_eq!(prefiltered.working_title,exhaustive.working_title,"{title}");
        }
    }

    #[test]
    fn prefilter_covers_most_regex_handlers() {
        let regex_handlers = ENGINE
            .handlers
            .iter()
            .filter(|handler| matches!(handler.kind, RuntimeHandlerKind::Regex(_)))
            .count();
        let gated_handlers = ENGINE
            .handlers
            .iter()
            .filter(|handler| handler.gate.is_active())
            .count();
        assert!(regex_handlers >= 449,
            "missing source regex handlers: {regex_handlers}");
        assert!(
            gated_handlers >= 300,
            "only {gated_handlers} of {regex_handlers} regex handlers are gated"
        );
    }
}
