//! Deterministic IMDb title matcher (independent of AniDB identity selection).
//! Collect all safe exact/prefix/suffix candidates before ranking them by
//! release-title evidence. Season/year/region/votes remain deterministic;
//! only indexed Tantivy alias queries discover candidate titles.
use crate::CachedQuery;
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};
use serde::Serialize;

pub use crate::title_normalization::clean_title;

#[derive(Debug)]
struct Aka {
    imdb_id:String, title:String, clean:String, year:i32, category:String,
    region:Option<String>, ordering:i32, media_type:String,
    // The ranker compares one alias's Unicode words in up to a dozen
    // places per request. Normalize each title at most once.
    words:std::cell::OnceCell<Vec<String>>,
}
impl Aka {
    fn words(&self)->&[String]{
        self.words.get_or_init(||semantic_words(&self.title))
    }
}
// A copy starts with an empty cache: `Aka{title:..,..row.clone()}` must
// never carry the previous title's words.
impl Clone for Aka {
    fn clone(&self)->Self{
        Self{imdb_id:self.imdb_id.clone(),title:self.title.clone(),
            clean:self.clean.clone(),year:self.year,category:self.category.clone(),
            region:self.region.clone(),ordering:self.ordering,
            media_type:self.media_type.clone(),words:Default::default()}
    }
}
impl From<crate::tantivy_search::TitleAlias> for Aka {
    fn from(a:crate::tantivy_search::TitleAlias)->Self{
        Self{imdb_id:a.imdb_id,title:a.title,clean:a.clean,year:a.year,
            category:a.category,region:a.region,ordering:a.ordering,
            media_type:a.media_type,words:Default::default()}
    }
}
fn index_error(error:String)->rusqlite::Error{
    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(error)))
}
#[derive(Clone,Debug,Serialize)]
pub struct Match {
    pub imdb_id:String,pub title:String,pub year:i32,pub category:String,
    pub matched_title:String,pub anime_ids:BTreeMap<String,String>,pub media_type:String,
}
/// Strict mode treats an explicit release production year as an identity
/// constraint. The candidate's IMDb year must be known and within
/// `STRICT_YEAR_WINDOW` years of it, which absorbs festival vs. release
/// years. Non-strict keeps year as a ranking signal instead of a hard gate.
pub(crate) const STRICT_YEAR_WINDOW:i32=1;
pub(crate) fn year_eligible(strict:bool,year:Option<i32>,candidate_year:i32)->bool{
    !strict || year.is_none_or(|requested|strict_year_matches(requested,candidate_year))
}
pub(crate) fn strict_year_matches(requested:i32,candidate_year:i32)->bool{
    candidate_year>0 && (candidate_year-requested).abs()<=STRICT_YEAR_WINDOW
}
fn is_series(t:&str)->bool {t=="tvSeries" || t=="tvMiniSeries"}
fn allowed(t:&str,series:bool,year:Option<i32>)->bool {
    if series {is_series(t)} else {
        matches!(t,"movie"|"tvMovie"|"short"|"tvShort"|"tvSpecial"|"video"|"tvEpisode")
            || (year.is_none() && is_series(t))
    }
}
fn eligible(db:&Connection,r:&Aka,season:i64)->rusqlite::Result<bool>{
    if !is_series(&r.media_type)||season<=0{return Ok(true);}
    let max:Option<i64>=db.query_row_cached("SELECT max_season FROM seasons WHERE imdb_id=?1",
        [&r.imdb_id],|row|row.get(0)).optional()?;
    if max.unwrap_or(0)>=std::cmp::max(1,season-1){return Ok(true);}
    Ok(db.query_row_cached("SELECT 1 FROM anime_series_map l JOIN episode_map m ON m.anidb_id=l.anidb_id
        WHERE l.imdb_id=?1 AND (m.tvdb_season=?2 OR l.trakt_season=?2) LIMIT 1",
        params![r.imdb_id,season],|row|row.get::<_,i32>(0)).optional()?.is_some())
}
use rusqlite::OptionalExtension;
fn filter_eligible(db:&Connection,rows:Vec<Aka>,series:bool,year:Option<i32>,season:i64)
    ->rusqlite::Result<Vec<Aka>>{
    let rows=rows.into_iter()
        .filter(|row|allowed(&row.media_type,series,year))
        .collect::<Vec<_>>();
    if season<=0 {return Ok(rows);}
    // IMDb title discovery often returns several aliases per work. Query
    // season eligibility in bounded ID batches rather than one SQL statement
    // for every candidate. Neither season bounds nor AniDB fallback criteria
    // are relaxed; order and duplicate aliases are preserved.
    let ids=rows.iter().filter(|row|is_series(&row.media_type))
        .map(|row|row.imdb_id.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter().collect::<Vec<_>>();
    if ids.is_empty(){return Ok(rows);}
    // Most ordinary exact matches involve one or two IMDb identities.
    // Avoid building dynamic SQL and collecting a full ID set for the
    // small-candidate path; retain the original memoized checks instead.
    if ids.len()<=4 {
        let mut memo=std::collections::HashMap::new();
        let mut result=Vec::with_capacity(rows.len());
        for row in rows {
            if !is_series(&row.media_type){result.push(row);continue;}
            let yes=if let Some(&yes)=memo.get(&row.imdb_id){yes}else{
                let yes=eligible(db,&row,season)?;
                memo.insert(row.imdb_id.clone(),yes);
                yes
            };
            if yes{result.push(row);}
        }
        return Ok(result);
    }
    let threshold=std::cmp::max(1,season-1);
    let mut eligible_ids=std::collections::HashSet::new();
    for batch in ids.chunks(256){
        let markers=vec!["?";batch.len()].join(",");
        let sql=format!("SELECT imdb_id,max_season FROM seasons
            WHERE imdb_id IN ({markers})");
        let mut stmt=db.prepare(&sql)?;
        for row in stmt.query_map(rusqlite::params_from_iter(batch.iter()),
            |r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<i64>>(1)?)))? {
            let (id,max)=row?;
            if max.unwrap_or(0)>=threshold{eligible_ids.insert(id);}
        }
    }
    let remaining=ids.iter().filter(|id|!eligible_ids.contains(*id))
        .collect::<Vec<_>>();
    for batch in remaining.chunks(256){
        let markers=vec!["?";batch.len()].join(",");
        let sql=format!("SELECT DISTINCT l.imdb_id
            FROM anime_series_map l JOIN episode_map m ON m.anidb_id=l.anidb_id
            WHERE l.imdb_id IN ({markers})
              AND (m.tvdb_season=? OR l.trakt_season=?)");
        let mut args=batch.iter().map(|id|*id as &dyn rusqlite::ToSql)
            .collect::<Vec<_>>();
        args.push(&season);
        args.push(&season);
        let mut stmt=db.prepare(&sql)?;
        for id in stmt.query_map(rusqlite::params_from_iter(args),
            |r|r.get::<_,String>(0))? {
            eligible_ids.insert(id?);
        }
    }
    Ok(rows.into_iter().filter(|row|
        !is_series(&row.media_type)||eligible_ids.contains(&row.imdb_id)).collect())
}
fn filter(db:&Connection,rows:Vec<Aka>,release:&str,series:bool,year:Option<i32>,season:i64)
    ->rusqlite::Result<Vec<Aka>>{
    filter_eligible(db,rows.into_iter()
        .filter(|row|release.contains(&row.clean)).collect(),series,year,season)
}
fn tantivy_aliases(db:&Connection,key:&str,suffix:bool)->rusqlite::Result<Vec<Aka>>{
    crate::tantivy_search::title_aliases(db,key,suffix)
        .map(|rows|rows.into_iter().map(Aka::from).collect()).map_err(index_error)
}
fn exact(db:&Connection,key:&str)->rusqlite::Result<Vec<Aka>>{
    crate::tantivy_search::title_aliases_exact(db,key)
        .map(|rows|rows.into_iter().map(Aka::from).collect()).map_err(index_error)
}
/// Prefer exact or complete-word edge alignment over raw alias length.
#[derive(Clone,Copy,Debug,PartialEq,Eq,PartialOrd,Ord)]
struct TitleFit{
    tier:u8,               // full-name fit, ordinary partial, fallback
    word_gap:u16,          // normalized-key collision: source vs IMDb title words
    longest_first:i64,    // among full-release fits, longest matched words win
    unmatched_bp:u32,     // relative unmatched share (basis points)
    edge:u8,              // prefix before suffix only when coverage is equal
}
impl TitleFit{
    fn exact()->Self{Self{tier:0,word_gap:0,unmatched_bp:0,edge:0,longest_first:0}}
    fn fallback(length:usize)->Self{
        Self{tier:2,word_gap:0,unmatched_bp:0,edge:0,longest_first:-(length as i64)}
    }
}
/// Preserve non-Latin title words for ranking. Legacy index keys fold to ASCII:
/// "BLEACH 千年血戦篇" and "Bleach" both have the same old key.
pub(crate) fn semantic_words(raw:&str)->Vec<String>{
    use unicode_normalization::{UnicodeNormalization,char::is_combining_mark};
    let folded=raw.to_lowercase()
        .replace('æ',"ae").replace('ø',"o").replace('œ',"oe")
        .replace('ß',"ss").replace(['\'','’','`'], "")
        // "ΑΛΕΞΗΣ.ΖΟΡΜΠΑΣ" lowercases its first Σ to σ, not final ς: '.' is case-ignorable.
        .replace('ς',"σ");
    let folded=folded.nfkd().filter(|c|!is_combining_mark(*c))
        .collect::<String>();
    folded.split(|c:char|!c.is_alphanumeric())
        .filter(|word|!word.is_empty() && *word!="and")
        .map(str::to_owned).collect()
}
/// A release with a production year but no season/episode is normally a
/// film. It is a series only when a COMPLETE series title (IMDb alias, or an
/// exact AniDB alias of an IMDb series) has exactly that start year and no
/// film with the same complete title was produced within one year of it.
/// "Trigun (1998)" is the 1998 series, not the 2010 film "Trigun".
pub(crate) fn year_identifies_series_title(
    db:&Connection,title:&str,year:i32,
)->rusqlite::Result<bool>{
    let key=clean_title(title);
    if key.is_empty()||year<=0{return Ok(false);}
    let words=semantic_words(title);
    let count=crate::title_normalization::title_word_count(title);
    let exact_rows=exact(db,&key)?.into_iter()
        .filter(|row|complete_title_alias(row,&key,&words,count))
        .collect::<Vec<_>>();
    if exact_rows.iter().any(|row|!is_series(&row.media_type)
        && row.year>0 && (row.year-year).abs()<=1){
        return Ok(false);
    }
    if exact_rows.iter().any(|row|is_series(&row.media_type)&&row.year==year){
        return Ok(true);
    }
    let ids=crate::tantivy_search::anime_aliases_exact(db,title)
        .map_err(index_error)?.into_iter().map(|alias|alias.imdb_id)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter().collect::<Vec<_>>();
    if ids.is_empty(){return Ok(false);}
    let linked=crate::tantivy_search::titles_by_ids(db,&ids).map_err(index_error)?;
    // Several anime identities share the alias: the year must select one.
    let matching=linked.iter()
        .filter(|row|is_series(&row.media_type)&&row.year==year)
        .map(|row|row.imdb_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    Ok(matching.len()==1)
}
/// True when the compact ASCII key is only digits although the title has
/// letters, i.e. folding discarded all of its non-Latin words.
pub(crate) fn numeric_key_lost_title_words(key:&str,title:&str)->bool{
    !key.is_empty() && key.bytes().all(|b|b.is_ascii_digit())
        && title.chars().any(char::is_alphabetic)
}
use crate::title_normalization::is_non_latin_letter;
fn non_latin_alias_words_in_release(row:&Aka,release_text:&str)->bool{
    // Nearly every alias is plain ASCII and has no such words to check.
    row.title.is_ascii() || row.words().iter()
        .filter(|word|word.chars().any(is_non_latin_letter))
        .all(|word|release_text.contains(word.as_str()))
}
fn complete_title_alias(row:&Aka,key:&str,words:&[String],word_count:usize)->bool{
    row.clean==key && row.words()==words
        &&crate::title_normalization::title_word_count(&row.title)==word_count
}

/// One terminal pair, or "First aka Second", may hold a second full alias. Nested/multiple
/// brackets and trailing text stay ordinary literal titles, never recursion.
fn bilingual_title_parts(title:&str)->Option<(&str,&str)>{
    let title=title.trim();
    if title.len()>512{return None;}
    let mut names=title.split(" aka ").flat_map(|part|part.split(" AKA "));
    if let (Some(first),Some(second),None)=(names.next(),names.next(),names.next()){
        let (first,second)=(first.trim(),second.trim());
        return (!first.is_empty()&&!second.is_empty()).then_some((first,second));
    }
    let open=match title.as_bytes().last()?{b')'=>'(',b']'=>'[',_=>return None};
    let index=title.rfind(open)?;
    let first=title[..index].trim();
    let second=title[index+1..title.len()-1].trim();
    if first.is_empty()||second.is_empty()
        ||first.contains(['(',')','[',']','{','}'])
        ||second.contains(['(',')','[',']','{','}']){return None;}
    Some((first,second))
}

/// Both complete names must independently resolve to the same unique
/// eligible IMDb work. A translated name in brackets is not permission to
/// discard unknown text or to choose the first/highest-vote intersection.
fn bilingual_exact_aliases(
    db:&Connection,title:&str,year:Option<i32>,series:bool,season:i64,
)->rusqlite::Result<Vec<Aka>>{
    let Some((first,second))=bilingual_title_parts(title)else{return Ok(Vec::new());};
    let eligible_aliases=|name:&str|->rusqlite::Result<Vec<Aka>>{
        let key=clean_title(name);
        if key.is_empty(){return Ok(Vec::new());}
        let words=semantic_words(name);
        let count=crate::title_normalization::title_word_count(name);
        let rows=exact(db,&key)?.into_iter().filter(|row|
            complete_title_alias(row,&key,&words,count)
                &&year_eligible(true,year,row.year)).collect();
        filter_eligible(db,rows,series,year,season)
    };
    let first=eligible_aliases(first)?;
    if first.is_empty(){return Ok(Vec::new());}
    let second=eligible_aliases(second)?;
    let first_ids=first.iter().map(|row|row.imdb_id.as_str()).collect::<HashSet<_>>();
    let shared=second.iter().filter(|row|first_ids.contains(row.imdb_id.as_str()))
        .map(|row|row.imdb_id.as_str()).collect::<std::collections::BTreeSet<_>>();
    if shared.len()!=1{return Ok(Vec::new());}
    let id=shared.into_iter().next().expect("one verified bilingual identity").to_owned();
    drop(first_ids);
    Ok(first.into_iter().chain(second).filter(|row|row.imdb_id==id).collect())
}
/// Check whole-word containment in *both* directions; score the proportion
/// of the longer title not covered by the shorter title.
fn semantic_extension(short:&[String],long:&[String])->Option<TitleFit>{
    if short.is_empty()||short.len()>=long.len(){return None;}
    let prefix=long.starts_with(short);
    let suffix=long.ends_with(short);
    if !prefix&&!suffix{return None;}
    let matched=short.iter().map(|s|s.chars().count()).sum::<usize>();
    let total=long.iter().map(|s|s.chars().count()).sum::<usize>();
    if total==0{return None;}
    Some(TitleFit{tier:1,word_gap:0,
        unmatched_bp:((total-matched)*10_000/total) as u32,
        edge:if prefix{0}else{1},longest_first:-(matched as i64)})
}
fn title_fit(key:&str,words:&[String],release_words:&[String],row:&Aka,
    semantic_release:&[String],cached_alias:Option<&[String]>)->Option<TitleFit>{
    if row.clean==key{
        // An identical ASCII index key is not necessarily an identical
        // Unicode title. Prefer complete identity to partial prefix/suffix.
        let full=match cached_alias{
            Some(words)=>words,
            None=>row.words()
        };
        if let Some(partial)=semantic_extension(semantic_release,full)
            .or_else(||semantic_extension(full,semantic_release)){
            return Some(partial);
        }
        return Some(TitleFit::exact());
    }
    let short=key.len().min(row.clean.len());
    let long=key.len().max(row.clean.len());
    if short<4||short.saturating_mul(2)<long
        ||long-short>crate::tantivy_search::MAX_EXTENSION{return None;}
    let unmatched_bp=((long-short) as u64*10_000/long as u64) as u32;
    // The parser can treat an immediately trailing number as technical
    // metadata even when it is part of an IMDb title: Televisionseries1.
    // Reattach ONLY a complete ASCII numeric suffix already present in the
    // source release (checked by filter). Never accept a partial word.
    if row.clean.strip_prefix(key).is_some_and(|tail|
        !tail.is_empty() && tail.bytes().all(|b|b.is_ascii_digit())){
        return Some(TitleFit{tier:1,word_gap:0,unmatched_bp,edge:0,
            longest_first:-(short as i64)});
    }
    let alias_words=crate::title_normalization::clean_words(&row.title);
    if words.is_empty()||alias_words.is_empty(){return None;}
    // The parser sometimes consumes part of a *real* title as release
    // metadata: Televisionseries1 -> Television. Restore a longer alias
    // only when its FULL normalized words occur in the original release.
    // A character-only prefix (Dune vs Duneland) is never sufficient.
    if row.clean.starts_with(key)
        && release_words.windows(alias_words.len())
            .any(|window|window==alias_words.as_slice()){
        return Some(TitleFit{tier:1,word_gap:0,unmatched_bp,edge:0,
            longest_first:-(short as i64)});
    }
    let prefix=words.starts_with(&alias_words)||alias_words.starts_with(words);
    let suffix=words.ends_with(&alias_words)||alias_words.ends_with(words);
    if !prefix&&!suffix{return None;}
    Some(TitleFit{tier:1,word_gap:0,unmatched_bp,edge:if prefix{0}else{1},
        longest_first:-(short as i64)})
}

/// Parser-independent title boundary shared by prefix and suffix
/// recovery. Technical metadata, an explicit production year or TV
/// coordinates delimit the meaningful words in the original release.
fn release_metadata_boundary(word:&str)->bool{
    let season=word.strip_prefix('s').is_some_and(|suffix|{
        let (s,e)=suffix.split_once('e').unwrap_or((suffix,""));
        !s.is_empty()&&s.len()<=3&&s.bytes().all(|b|b.is_ascii_digit())
            &&(e.is_empty()||e.bytes().all(|b|b.is_ascii_digit()))
    });
    let episode=word.strip_prefix("ep").or_else(||word.strip_prefix('e'))
        .is_some_and(|digits|!digits.is_empty()&&digits.len()<=5
            &&digits.bytes().all(|b|b.is_ascii_digit()));
    let quality=matches!(word,"web"|"webdl"|"webrip"|"bluray"|"brrip"
        |"dvdrip"|"hdtv"|"x264"|"x265"|"h264"|"h265"|"hevc"
        |"av1"|"aac"|"ac3"|"dts"|"mkv"|"mp4"|"avi"|"proper"
        |"repack"|"hdr"|"remux"|"dubbed"|"subbed"|"multi"
        |"720p"|"1080p"|"2160p"|"480p"|"4k");
    let production_year=word.len()==4
        && word.bytes().all(|b|b.is_ascii_digit())
        && word.parse::<i32>().is_ok_and(|n|(1900..=2099).contains(&n));
    season||episode||quality||production_year
}
fn release_content_words(release_title:&str)->Vec<String>{
    crate::title_normalization::clean_words(release_title).into_iter()
        .take(32).take_while(|word|!release_metadata_boundary(word))
        .collect()
}
/// The words of the parsed title are content also when one looks like a year
/// or a tag: "Space 1999" is not the series "Space".
fn semantic_release_content_words(release_title:&str,title:&[String])->Vec<String>{
    let words=semantic_words(release_title);
    let known=if words.starts_with(title){title.len()}else{0};
    words.into_iter().enumerate().take(32)
        .take_while(|(index,word)|*index<known||!release_metadata_boundary(word))
        .map(|(_,word)|word).collect()
}
/// The compact key of a release's content words, or None when it can differ
/// from the key of a title with the same words. Only ASCII words survive the
/// two normalizations alike, and "and" is dropped at different boundaries
/// ("D'And", "B–and–C").
fn ascii_content_key(content:&[String])->Option<String>{
    content.iter().all(|word|word.is_ascii() && !word.contains("and"))
        .then(||content.concat())
}

/// Recover longer complete/partial IMDb titles beginning at the source
/// title's first word, even when the parser stopped early.
fn longer_release_title_prefixes(parsed_title:&str,release_title:&str)->Vec<String>{
    let parsed=crate::title_normalization::clean_words(parsed_title);
    let release=release_content_words(release_title);
    if parsed.is_empty()||!release.starts_with(&parsed){return Vec::new();}
    let mut joined=parsed.concat();
    let mut keys=Vec::new();
    for word in release.iter().skip(parsed.len()){
        joined.push_str(word);
        keys.push(joined.clone());
    }
    keys
}
/// Candidate IMDb titles whose START is at a later complete word boundary
/// and whose matching span reaches the END of the source's content title.
/// Requiring two source words avoids treating an isolated generic tag/word
/// as sufficient suffix evidence. At most 14 trailing words are searched.
fn longer_release_title_suffix_keys(release_title:&str,title:&[String])->Vec<String>{
    // Preserve non-Latin word boundaries while generating compact ASCII
    // Tantivy keys, so "Scene BLEACH 千年血戦篇" can discover "BLEACH"
    // without treating the Japanese subtitle as an empty token.
    let content=semantic_release_content_words(release_title,title);
    if content.len()<3{return Vec::new();}
    let mut keys=Vec::new();
    let start=content.len().saturating_sub(14).max(1);
    for idx in start..content.len()-1{
        // The validator requires EVERY remaining content word to belong to
        // this candidate. Use that entire suffix as the indexed prefix term:
        // far fewer false discoveries than a generic first-two-word query.
        let key=clean_title(&content[idx..].join(" "));
        if key.len()>=4 && !keys.contains(&key){keys.push(key);}
    }
    keys
}

/// Compare the longest candidate IMDb title against the ORIGINAL release
/// title words, up to the parser-independent metadata boundary. A complete
/// title prefix is exact; a source prefix of a longer IMDb title is accepted
/// only if it covers >=50% and leaves <=16 unmatched characters.
/// A different word before the metadata boundary invalidates the candidate.
fn title_in_original_release_fit(
    release_words:&[String],parsed_words:&[String],max_title_words:usize,row:&Aka,
)->Option<TitleFit>{
    let title_words=row.words();
    if title_words.len()<=parsed_words.len()||max_title_words<=parsed_words.len(){
        return None;
    }
    let content=&release_words[..max_title_words.min(release_words.len())];
    let full=content.starts_with(&title_words);
    let count=if full{title_words.len()}else if title_words.starts_with(content){
        content.len()
    }else{return None};
    let matched=title_words[..count].iter().map(|s|s.chars().count()).sum::<usize>();
    let total=title_words.iter().map(|s|s.chars().count()).sum::<usize>();
    if total==0{return None;}
    let unmatched=total-matched;
    if !full && (matched<4||matched.saturating_mul(2)<total||unmatched>16){
        return None;
    }
    Some(TitleFit{tier:0,word_gap:0,longest_first:-(matched as i64),
        unmatched_bp:((unmatched as u64*10_000)/total as u64) as u32,
        edge:if full{0}else{1}})
}

/// Rank an existing eligible prefix candidate on the *same* raw-release
/// length scale as a recovered suffix, even if the parser retained more
/// non-title words. This is only a re-ranking of already discovered valid
/// rows, so it does not broaden the candidate set to unsafe generic words.
fn title_prefix_in_original_release_fit(
    content:&[String],row:&Aka,
)->Option<TitleFit>{
    let title=row.words();
    if content.len()<2||title.len()<2{return None;}
    let full=content.starts_with(&title);
    let count=if full{title.len()}else if title.starts_with(content){
        content.len()
    }else{return None};
    let matched=title[..count].iter().map(|w|w.chars().count()).sum::<usize>();
    let total=title.iter().map(|w|w.chars().count()).sum::<usize>();
    if total==0{return None;}
    let unmatched=total-matched;
    if !full && (matched<4||matched.saturating_mul(2)<total||unmatched>16){
        return None;
    }
    Some(TitleFit{tier:0,word_gap:0,longest_first:-(matched as i64),
        unmatched_bp:((unmatched as u64*10_000)/total as u64) as u32,
        edge:0})
}

/// Symmetric raw-release suffix evidence: a complete IMDb title must equal
/// the entire final title span, or the entire span must be a whole-word
/// prefix of the IMDb title (bounded partial match). Stray words between
/// the title and the metadata boundary invalidate the candidate.
fn title_suffix_in_original_release_fit(
    content:&[String],row:&Aka,
)->Option<TitleFit>{
    let title=row.words();
    if content.len()<3||title.len()<2{return None;}
    let mut best=None;
    let start=content.len().saturating_sub(14).max(1);
    for idx in start..content.len()-1{
        let suffix=&content[idx..];
        if !title.starts_with(suffix){continue;}
        let matched=suffix.iter().map(|w|w.chars().count()).sum::<usize>();
        let total=title.iter().map(|w|w.chars().count()).sum::<usize>();
        if total==0{continue;}
        let unmatched=total-matched;
        let full=unmatched==0;
        if !full && (matched<4||matched.saturating_mul(2)<total||unmatched>16){
            continue;
        }
        let fit=TitleFit{tier:0,word_gap:0,longest_first:-(matched as i64),
            unmatched_bp:((unmatched as u64*10_000)/total as u64) as u32,
            edge:1};
        if best.is_none_or(|old|fit<old){best=Some(fit);}
    }
    best
}

/// The *source* can itself be a suffix of a LONGER IMDb title:
/// "The Ed Gein Story" is the trailing four words of
/// "Monster: The Ed Gein Story". This is a different direction from
/// matching an IMDb title at the end of a longer torrent title.
/// Require ALL significant release words to be the candidate's final
/// complete words, with the same coverage guard as partial-prefix recovery.
fn release_is_imdb_title_suffix_fit(
    content:&[String],row:&Aka,
)->Option<TitleFit>{
    if content.len()<2{return None;}
    let candidate=row.words();
    if candidate.len()<=content.len()||!candidate.ends_with(content){
        return None;
    }
    let matched=content.iter().map(|s|s.chars().count()).sum::<usize>();
    let total=candidate.iter().map(|s|s.chars().count()).sum::<usize>();
    if total==0{return None;}
    let unmatched=total-matched;
    if matched<4||matched.saturating_mul(2)<total||unmatched>16{
        return None;
    }
    Some(TitleFit{tier:0,word_gap:0,longest_first:-(matched as i64),
        unmatched_bp:((unmatched as u64*10_000)/total as u64) as u32,
        edge:1})
}

/// Stronger original-release evidence suppresses an unrelated shorter anime
/// identity even if that anime has a mapped episode. This covers complete
/// full-title matches AND validated partial prefix matches.
pub fn has_longer_title_evidence_in_release(
    parsed_title:&str,raw_release:&str,matched_title:&str,
)->bool{
    let raw_release=release_component_for_title(raw_release,parsed_title);
    let keys=longer_release_title_prefixes(parsed_title,raw_release);
    let release=semantic_words(raw_release);
    let parsed=semantic_words(parsed_title);
    let content=semantic_release_content_words(raw_release,&semantic_words(parsed_title));
    let candidate=Aka{
        imdb_id:String::new(),title:matched_title.into(),clean:String::new(),
        year:0,category:String::new(),region:None,ordering:0,
        media_type:String::new(),words:Default::default()
    };
    (!keys.is_empty() && title_in_original_release_fit(
        &release,&parsed,content.len(),&candidate).is_some())
        ||title_suffix_in_original_release_fit(&content,&candidate).is_some()
        ||release_is_imdb_title_suffix_fit(&content,&candidate).is_some()
}

/// `candidate` is the parsed title continued by the words that follow it
/// in the release ("Fairy Tail" + "100 Years Quest"): a strictly longer
/// title whose words begin with the parsed title's and occur contiguously
/// in the release, starting where the parsed title does.
pub fn release_continues_title_with(parsed_title:&str,raw_release:&str,candidate:&str)->bool{
    let parsed=semantic_words(parsed_title);
    let candidate=semantic_words(candidate);
    if parsed.is_empty() || candidate.len()<=parsed.len() || !candidate.starts_with(&parsed){
        return false;
    }
    let release=semantic_words(release_component_for_title(raw_release,parsed_title));
    release.windows(candidate.len()).any(|window|window==candidate.as_slice())
}

/// On a torrent hierarchy, title relevance belongs to ONE meaningful
/// path component, never the concatenation of folder names, episode
/// coordinates, and the file extension. The parser already extracts fields
/// per level and chooses the nearest meaningful title; use that title to
/// identify the matching original component for bidirectional IMDb search.
/// Prefer the closest aligned component. Keep a conservative descriptive
/// fallback only when the parser normalized a title differently.
fn release_component_for_title<'a>(raw:&'a str,title:&str)->&'a str{
    if !raw.bytes().any(|c|c==b'/'||c==b'\\'){return raw;}
    let parsed=semantic_words(title);
    let mut fallback=None;
    for component in raw.rsplit(&['/','\\'][..]).filter(|s|!s.is_empty()){
        let content=semantic_release_content_words(component,&[]);
        if content.is_empty(){continue;}
        if !parsed.is_empty()
            && (content.starts_with(&parsed)||content.ends_with(&parsed)){
            return component;
        }
        // Do not choose numeric intermediate folders or leaf-only episode /
        // technical components as the source of a recovered IMDb title.
        let meaningful=content.len()>=2
            && !matches!(content[0].as_str(),"season"|"seasons"
                |"episode"|"episodes"|"specials"|"extras"|"subtitles"
                |"library"|"archive"|"movies"|"tv");
        if meaningful&&fallback.is_none(){fallback=Some(component);}
    }
    fallback.unwrap_or(raw)
}

/// Title relevance is ranked by the caller. After that, use release-year
/// distance, region preference, IMDb votes, and the earliest production year.
/// When no release year was supplied, its distance is neutral for all works.
/// IMDb ID is only a final deterministic tie-breaker.
// The same identity can have many AKA rows. During *intra-identity*
// alias selection, IMDb ID never distinguishes aliases and cloning it for
// every comparison is needless CPU/allocation. Keep the owned-ID rank only
// for the final cross-identity deterministic tie-break.
fn rank_without_id(r:&Aka,year:Option<i32>,duplicate:bool,
    country:Option<&str>,anidb:i32,votes:i64,worldwide:bool)->(i64,i32,i32,i64,i32){
    let distance=year.map_or(0,|y|(i64::from(r.year)-i64::from(y)).abs());
    // Explicit country overrides the default US region only for duplicate
    // aliases. IMDb names its British region GB; torrent markers use UK.
    let preferred=country.map(|code|if code=="UK"{"GB"}else{code});
    // `worldwide`: without a country marker, IMDb's worldwide title (XWW)
    // counts like the US one for a work that is far more popular than every
    // work holding the title as its primary title. See `search`.
    let region=if !duplicate
        || r.region.as_deref()==Some(preferred.unwrap_or("US"))
        || (worldwide&&country.is_none()&&r.region.as_deref()==Some("XWW")){0}else{1};
    let earliest_year=if r.year>0{r.year}else{i32::MAX};
    (distance,region,anidb,-votes,earliest_year)
}
fn rank(r:&Aka,year:Option<i32>,duplicate:bool,country:Option<&str>,anidb:i32,votes:i64,
    worldwide:bool)->(i64,i32,i32,i64,i32,String){
    let (distance,region,anidb,negative_votes,earliest_year)=
        rank_without_id(r,year,duplicate,country,anidb,votes,worldwide);
    (distance,region,anidb,negative_votes,earliest_year,r.imdb_id.clone())
}
// For a tied IMDb shortlist, the scalar ranker used one ratings query,
// one anime_ids query and often one anime_series_map query per identity.
// All shortlisted IDs already have a verified lexical fit; read only these
// exact relational rows in bounded IN batches, never the title catalogue.
// Keep small shortlists on their existing prepared-statement-friendly path.
fn shortlist_metadata(
    db:&Connection,ids:&[String],
)->rusqlite::Result<HashMap<String,(i64,BTreeMap<String,String>)>>{
    let mut metadata=ids.iter().map(|id|(id.clone(),(0,BTreeMap::new())))
        .collect::<HashMap<_,_>>();
    for batch in ids.chunks(200){
        let markers=vec!["?";batch.len()].join(",");
        let params=||rusqlite::params_from_iter(batch.iter());
        // The historical votes lookup treated a missing/malformed rating
        // as zero, even if ratings import was unavailable. Preserve that
        // nonfatal behavior; anime ID queries still propagate SQL errors.
        let sql=format!("SELECT imdb_id,num_votes FROM imdb_ratings
            WHERE imdb_id IN ({markers})");
        if let Ok(mut stmt)=db.prepare(&sql) {
            if let Ok(rows)=stmt.query_map(params(),|row|
                Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?))){
                for row in rows.flatten(){
                    if let Some(entry)=metadata.get_mut(&row.0){entry.0=row.1;}
                }
            }
        }
        let sql=format!("SELECT group_id,type,value FROM anime_ids
            WHERE group_id IN ({markers}) ORDER BY group_id,type,value");
        let mut stmt=db.prepare(&sql)?;
        for row in stmt.query_map(params(),|row|Ok((
            row.get::<_,String>(0)?,row.get::<_,String>(1)?,
            row.get::<_,String>(2)?)))?{
            let (id,kind,value)=row?;
            if let Some(entry)=metadata.get_mut(&id){
                entry.1.insert(kind,value);
            }
        }
        // A verified explicit AniDB ID makes the fallback query unnecessary.
        // This also preserves legacy snapshots which have anime_ids but no
        // anime_series_map table unless fallback discovery is actually needed.
        let missing=batch.iter().filter(|id|
            metadata.get(*id).is_some_and(|(_,ids)|!ids.contains_key("anidb")))
            .collect::<Vec<_>>();
        if missing.is_empty(){continue;}
        let markers=vec!["?";missing.len()].join(",");
        let sql=format!("SELECT DISTINCT imdb_id,anidb_id FROM anime_series_map
            WHERE imdb_id IN ({markers})");
        let mut stmt=db.prepare(&sql)?;
        let mut links=HashMap::<String,std::collections::BTreeSet<String>>::new();
        for row in stmt.query_map(rusqlite::params_from_iter(missing.iter().copied()),|row|
            Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))?{
            let (id,anidb)=row?;
            links.entry(id).or_default().insert(anidb);
        }
        for (id,linked) in links {
            if linked.len()==1 {
                if let Some(entry)=metadata.get_mut(&id){
                    entry.1.insert("anidb".into(),linked.into_iter().next().unwrap());
                }
            }
        }
    }
    Ok(metadata)
}

pub fn search(db:&Connection,title:&str,year:Option<i32>,series:bool,required_season:i64,
    release_title:&str,has_episode:bool,limit:usize)->rusqlite::Result<Vec<Match>>{
    search_inner_mode(db,title,year,series,required_season,release_title,
        has_episode,limit,false,crate::strict_match_mode()).map(|(hits,_)|hits)
}

/// Other usual spellings of a title, for when no title is written like the
/// release: "Part 2" / "Part II" / "Part Two", "Mister" / "Mr", and the title
/// without a tag the parser could not tell from it.
fn spelling_variants(title:&str,series:bool,film_year:bool)->Vec<String>{
    // Tags that stand between a film's title and its year: "Noah German 2014".
    const TAGS:[&str;26]=["german","french","italian","spanish","english","dutch","swedish",
        "norwegian","danish","finnish","polish","russian","hindi","multi","dl","dc","se","ee",
        "om","3d","hsbs","imax","uncut","remastered","extended","ultimate"];
    const PARTS:[[&str;3];5]=[["1","I","One"],["2","II","Two"],["3","III","Three"],
        ["4","IV","Four"],["5","V","Five"]];
    let words=title.split_whitespace().collect::<Vec<_>>();
    let rebuilt=|at:usize,with:&str|words.iter().enumerate()
        .map(|(index,word)|if index==at{with}else{*word}).collect::<Vec<_>>().join(" ");
    let mut variants=Vec::new();
    for (index,word) in words.iter().enumerate(){
        if index>0&&words[index-1].eq_ignore_ascii_case("part")
            &&let Some(row)=PARTS.iter().find(|row|row.iter().any(|n|n.eq_ignore_ascii_case(word))){
            variants.extend(row.iter().filter(|n|!n.eq_ignore_ascii_case(word))
                .map(|number|rebuilt(index,number)));
        }else if word.eq_ignore_ascii_case("mister"){
            variants.push(rebuilt(index,"Mr"));
        }
    }
    // The parser may already have changed "Pt 2" to "Part 2", which the
    // release text itself does not hold.
    if !variants.is_empty(){variants.insert(0,title.to_owned());}
    if film_year{
        let kept=words.iter().rposition(|word|!TAGS.iter().any(|tag|tag.eq_ignore_ascii_case(word)));
        if let Some(last)=kept&&last+1<words.len(){variants.push(words[..=last].join(" "));}
    }
    // "Show - 05 - S01E05": the absolute number is not part of the title.
    if series&&let Some((name,number))=title.rsplit_once(" - ")
        &&(2..=4).contains(&number.len())&&number.bytes().all(|byte|byte.is_ascii_digit()){
        variants.push(name.to_owned());
    }
    // "blow-how.to.be.single": a scene file starts with its group in lower case.
    if let Some((group,name))=title.split_once('-')
        &&(2..=8).contains(&group.len())&&group.bytes().all(|byte|byte.is_ascii_lowercase()||byte.is_ascii_digit())
        &&name.contains(' ')&&!name.contains(char::is_uppercase){
        variants.push(name.to_owned());
    }
    variants
}

/// Preserve the public API's final eligibility gate when an exact-only
/// shortlist is used. If exact results fail a caller-specific gate (e.g.
/// year evidence), retry full discovery; non-strict still rejects IMDb
/// aliases shorter than the parser title before selecting a replacement.
pub fn search_validated(
    db:&Connection,title:&str,year:Option<i32>,series:bool,required_season:i64,
    release_title:&str,has_episode:bool,limit:usize,
    validate:impl Fn(Vec<Match>)->Vec<Match>,
)->rusqlite::Result<Vec<Match>>{
    let strict=crate::strict_match_mode();
    let (hits,exact_only)=search_inner_mode(
        db,title,year,series,required_season,release_title,has_episode,limit,false,strict)?;
    let filtered=validate(hits);
    if !strict && exact_only && filtered.is_empty(){
        let (fallback,_) = search_inner_mode(
            db,title,year,series,required_season,release_title,has_episode,limit,true,false)?;
        let fallback=validate(fallback);
        if !fallback.is_empty(){return Ok(fallback);}
    }else if !filtered.is_empty(){
        return Ok(filtered);
    }
    // Nothing is written like the release. Accept another spelling only as a
    // complete title, in both modes.
    for variant in spelling_variants(title,series,year.is_some()&&!series){
        let (hits,_)=search_inner_mode(db,&variant,year,series,required_season,
            &variant,has_episode,limit,false,true)?;
        let hits=validate(hits);
        if !hits.is_empty(){return Ok(hits);}
    }
    Ok(Vec::new())
}

/// The last resort when no title holds the season: complete titles only, as
/// numbering can differ from IMDb's (TVDB counts a revival as later seasons).
pub fn search_any_season(db:&Connection,title:&str,year:Option<i32>,required_season:i64,
    release_title:&str,limit:usize)->rusqlite::Result<Vec<Match>>{
    Ok(search_seasons(db,title,year,true,required_season,false,release_title,limit,false,true)?.0)
}

#[cfg(test)]
fn search_inner(db:&Connection,title:&str,year:Option<i32>,series:bool,required_season:i64,
    release_title:&str,has_episode:bool,limit:usize,force_full:bool,
)->rusqlite::Result<(Vec<Match>,bool)>{
    search_inner_mode(db,title,year,series,required_season,release_title,
        has_episode,limit,force_full,false)
}

/// Strict retrieval is a separate exact-only path within the same ranker.
/// It does not enumerate a single prefix, suffix or inside-term candidate,
/// and it never retries the broad discovery when a gate rejects the result.
fn search_inner_mode(db:&Connection,title:&str,year:Option<i32>,series:bool,required_season:i64,
    release_title:&str,_has_episode:bool,limit:usize,force_full:bool,strict:bool,
)->rusqlite::Result<(Vec<Match>,bool)>{
    search_seasons(db,title,year,series,required_season,true,release_title,limit,force_full,strict)
}
fn search_seasons(db:&Connection,title:&str,year:Option<i32>,series:bool,required_season:i64,
    check_season:bool,release_title:&str,limit:usize,force_full:bool,strict:bool,
)->rusqlite::Result<(Vec<Match>,bool)>{
    // The parser has already inherited season/episode/year across the
    // hierarchy. Only the lexical candidate discovery should operate on
    // the original component containing its chosen title, not on a joined
    // parent/child path that is not a real IMDb title.
    let release_title=release_component_for_title(release_title,title);
    // Ranking still uses the season; only eligibility can be switched off.
    let season_gate=if check_season{required_season}else{0};
    let key=clean_title(title);
    // A title key in another script must be found among the release's words in
    // that script; the release's ASCII key would hold only "1966bdrip1080p".
    let release_words=if key.is_ascii(){crate::title_normalization::clean_words(release_title)}
        else{crate::title_normalization::all_script_words(release_title)};
    let release=release_words.concat();
    if key.is_empty()||limit==0{return Ok((vec![],false));}
    // For a complete, verified source title of at least six normalized
    // characters, exact aliases form a safe first phase. A truncated parser
    // title or a country-qualified alias must still use all lexical paths.
    // Otherwise the ordinary exhaustive discovery and global ranking stay
    // authoritative, including valid partial and reversed-title matches.
    let words=crate::title_normalization::clean_words(title);
    let mut rows=Vec::new();
    let mut ordinary_title_matches=HashSet::new();
    let mut country_title_matches=HashSet::new();
    // An explicit country qualifier is a complete-title equivalence, not a
    // partial match. It is valid in strict mode as well.
    let country_qualified=crate::country_aliases::qualified_after_title(release_title,title);
    let country=country_qualified.as_ref().map(|(code,_)|*code);
    let semantic_release=semantic_words(title);
    let source_word_count=crate::title_normalization::title_word_count(title);
    let semantic_full_release=semantic_words(release_title);
    let semantic_content=semantic_release_content_words(release_title,&semantic_release);

    // Recognized, explicitly country-qualified TV aliases remain eligible,
    // but do not preempt more specific names on another search path.
    if series{
        if let Some((_,aliases))=&country_qualified{
            for name in aliases {
                for row in exact(db,name)?{
                    if is_series(&row.media_type){
                        country_title_matches.insert((row.imdb_id.clone(),
                            row.title.clone()));
                        rows.push(row);
                    }
                }
            }
        }
    }
    let mut discovered=exact(db,&key)?;
    // TMDB is asked about a film by year, so a film the table has from another
    // year must not stand in for the one it has not been asked about.
    if !series{
        discovered.retain(|row|is_series(&row.media_type)||year_eligible(true,year,row.year)
            ||!crate::tantivy_search::rests_on_tmdb(db,&row.imdb_id,&row.title).unwrap_or(false));
    }
    if strict {
        // Compact ASCII keys may collide for Unicode titles (Bleach vs
        // BLEACH 千年血戦篇). Require the entire imported IMDb alias to match
        // the entire parsed title in Unicode-aware normalized words.
        discovered.retain(|row|
            complete_title_alias(row,&key,&semantic_release,source_word_count));
    }
    // Presence in the index is NOT enough: the source's complete significant
    // words must equal the parsed title, and at least one exact alias must
    // have the same Unicode-preserving words (ASCII keys may collide).
    // This protects longer names such as Monster / The Ed Gein Story and
    // BLEACH with a Japanese subtitle from premature early exits.
    let exact_only=strict || (!force_full && key.len()>=6 && country_qualified.is_none()
        && !semantic_content.is_empty() && semantic_release==semantic_content
        && discovered.iter().any(|row|
            row.clean==key && row.words()==semantic_content.as_slice()));
    if !exact_only && key.len()>=4{
        // The filter below keeps only titles the release contains, so look
        // those up instead of loading every title that extends the key.
        discovered.extend(crate::tantivy_search::title_aliases_extending(db,&key,&release)
            .map_err(index_error)?.into_iter().map(Aka::from));
        // The downstream TitleFit validator accepts only complete source
        // words. Query those edges directly rather than enumerating every
        // character-length substring in Tantivy's posting union.
        discovered.extend(crate::tantivy_search::title_aliases_inside_words(db,&key,&words)
            .map_err(index_error)?.into_iter().map(Aka::from));
    }
    // Lexical discovery from a parser title is less trustworthy than the
    // original release, so keep the historical word-boundary and containment
    // checks. Only the raw-release validation below can admit longer names.
    if !strict {
        discovered.retain(|row|release.contains(&row.clean)
            &&title_fit(&key,&words,&release_words,row,&semantic_release,None).is_some());
    }
    for row in discovered{
        ordinary_title_matches.insert((row.imdb_id.clone(),row.title.clone()));
        rows.push(row);
    }
    // The parser can truncate a real title on a metadata-like word.
    // Recover full IMDb titles and legitimate longer partial prefixes from
    // the ORIGINAL release, keeping only whole-word matches before technical
    // metadata, without SQL title scans or unbounded substring searches.
    let extended_keys=if exact_only{Vec::new()}else{
        longer_release_title_prefixes(title,release_title)
    };
    let mut extended_title_matches=HashSet::new();
    if !extended_keys.is_empty(){
        let max_title_words=semantic_content.len();
        let content=ascii_content_key(&semantic_content);
        let found=crate::tantivy_search::title_aliases_at_release_prefixes(
            db,&extended_keys,content.as_deref()).map_err(index_error)?;
        let matching=found.into_iter().map(Aka::from)
            .filter(|row|title_in_original_release_fit(
                &semantic_full_release,&semantic_release,max_title_words,row).is_some())
            .collect::<Vec<_>>();
        // The original release already proves lexical relevance; defer
        // all media/season SQL eligibility to the single shared final pass.
        for candidate in matching {
            extended_title_matches.insert((candidate.imdb_id.clone(),
                candidate.title.clone()));
            rows.push(candidate);
        }
    }
    // Strict retrieval stays exact, but the parser can stop a title early on
    // a number ("Fairy Tail: 100 Years Quest 001" → "Fairy Tail"). Only then
    // look up the parsed title continued by the words that follow it in the
    // release, each as a complete exact IMDb title.
    if strict && !semantic_release.is_empty()
        && let Some(start)=semantic_full_release.windows(semantic_release.len())
            .position(|window|window==semantic_release.as_slice())
        // Only the parser's stop on a number: the next word is numeric.
        && semantic_full_release.get(start+semantic_release.len())
            .is_some_and(|next|next.starts_with(|c:char|c.is_ascii_digit()))
    {
        let first_end=start+semantic_release.len();
        let last_end=semantic_full_release.len().min(first_end+8);
        for end in first_end+1..=last_end {
            let continued=&semantic_full_release[start..end];
            // The release's own year is not a title word ("Amanda (2018)").
            if let Some(year)=year
                && continued[semantic_release.len()..]==[year.to_string()]{continue;}
            let joined=continued.join(" ");
            let continued_key=clean_title(&joined);
            let word_count=crate::title_normalization::title_word_count(&joined);
            for row in exact(db,&continued_key)?{
                if complete_title_alias(&row,&continued_key,continued,word_count){
                    extended_title_matches.insert((row.imdb_id.clone(),row.title.clone()));
                    rows.push(row);
                }
            }
        }
    }
    // The same recovery strategy also applies to suffixes of the source's
    // content title, not only to the parser's already-truncated title.
    // Never search in technical metadata, require complete word edges, and
    // reject stray source-title words that are not covered by the candidate.
    // Always collect suffix evidence, even if an exact/prefix candidate
    // already exists. Every candidate must be compared in one global rank.
    let suffix_keys=if exact_only{Vec::new()}else{
        longer_release_title_suffix_keys(release_title,&semantic_release)
    };
    let mut suffix_title_matches=HashSet::new();
    if !suffix_keys.is_empty(){
        let found=crate::tantivy_search::title_aliases_at_release_suffixes(
            db,&suffix_keys).map_err(index_error)?;
        let matching=found.into_iter().map(Aka::from)
            .filter(|row|title_suffix_in_original_release_fit(
                &semantic_content,row).is_some()).collect::<Vec<_>>();
        for candidate in matching {
            suffix_title_matches.insert((candidate.imdb_id.clone(),
                candidate.title.clone()));
            rows.push(candidate);
        }
    }
    // The opposite suffix direction must also be considered: the original
    // torrent content may omit the START of the IMDb title, e.g.
    // "The.Ed.Gein.Story.S01E01" vs "Monster: The Ed Gein Story".
    // Tantivy's existing reversed-title index finds suffix completions in
    // one targeted lookup. Ordinary filter(release.contains(alias)) cannot
    // be used here: by definition the IMDb name is longer than the source.
    let mut imdb_title_suffix_matches=HashSet::new();
    if !exact_only && semantic_content.len()>=2 {
        let suffix_key=clean_title(&semantic_content.join(" "));
        if suffix_key.len()>=6{
            let found=tantivy_aliases(db,&suffix_key,true)?;
            let matching=found.into_iter()
                .filter(|row|release_is_imdb_title_suffix_fit(
                    &semantic_content,row).is_some()).collect::<Vec<_>>();
            for candidate in matching {
                imdb_title_suffix_matches.insert((candidate.imdb_id.clone(),
                    candidate.title.clone()));
                rows.push(candidate);
            }
        }
    }
    // Apply media-type and season eligibility once, after lexical discovery
    // has exhausted EVERY path. A more specific suffix can no longer be
    // starved by a shorter prefix/alias.
    // In strict mode a supplied production year is an absolute identity
    // constraint, not merely a sorting signal. Apply it before any expensive
    // season/crosswalk checks; unknown IMDb years (0) cannot satisfy it.
    // Non-strict retains its existing year-distance ranking unchanged.
    // A non-Latin title whose compact ASCII key keeps only digits
    // ("1.1 Интро" -> "11", "悬疑…[全26集]" -> "26") has lost every
    // identity word. A number-only key collision with an unrelated
    // translated alias is not title evidence: require the same Unicode words.
    if numeric_key_lost_title_words(&key,title){
        rows.retain(|row|row.words()==semantic_release.as_slice());
    }
    // The same folding makes a Latin fragment equal to a mixed-script alias
    // ("COM" vs "拿命.COM"). Broad matching may use such an alias only when
    // its non-Latin words are actually written in the release.
    if !strict {
        let release_text=semantic_full_release.join(" ");
        rows.retain(|row|non_latin_alias_words_in_release(row,&release_text));
    }
    let rows=if strict {
        rows.into_iter().filter(|row|year_eligible(true,year,row.year))
            .collect()
    }else{rows};
    let eligible_rows=filter_eligible(db,rows,series,year,season_gate)?;
    // An exact title can exist but be ineligible for the requested media
    // type/season. Avoid letting another alias with the same ASCII key
    // masquerade as a verified complete title; resume full discovery.
    if !strict && exact_only && !eligible_rows.iter().any(|row|
        row.clean==key && row.words()==semantic_content.as_slice()){
        return search_seasons(db,title,year,series,required_season,check_season,
            release_title,limit,true,false);
    }
    let mut rows=eligible_rows;
    let mut strict_anime_ids=HashSet::new();
    if strict && series {
        // Exact IMDb and AniDB titles compete in the SAME shortlist. AniDB
        // part/season aliases can map to a different canonical IMDb title,
        // even when an unrelated work has the exact IMDb name.
        // Only exact, Unicode-verified AniDB aliases are admitted.
        let ids=crate::tantivy_search::anime_aliases_exact(db,title)
            .map_err(index_error)?.into_iter()
            .map(|row|row.imdb_id).collect::<std::collections::BTreeSet<_>>();
        if !ids.is_empty(){
            let aliases=crate::tantivy_search::titles_by_ids(
                db,&ids.iter().cloned().collect::<Vec<_>>()).map_err(index_error)?;
            // AniDB aliases can resolve to a differently named IMDb work.
            // Its IMDb production year must still agree with an explicit
            // torrent year before the identity enters the strict shortlist.
            let anime_rows=filter_eligible(db,
                aliases.into_iter().map(Aka::from)
                    .filter(|row|year_eligible(true,year,row.year)).collect(),
                series,year,season_gate)?;
            strict_anime_ids.extend(anime_rows.iter().map(|row|row.imdb_id.clone()));
            rows.extend(anime_rows);
        }
    }
    // The AniDB-only title lookup remains a separate *fallback* when none
    // of the IMDb title search paths found any eligible identity.
    if !strict && rows.is_empty()&&series&&key.len()>=4{
        // IMDb's English primary title need not appear in the release at
        // all: e.g. Shinigami Bocchan to Kuro Maid is indexed under its
        // English title. The exact/longest AniDB alias provides identity;
        // requiring release.contains(imdb_alias) silently rejects it.
        // Search via the existing Tantivy anime index, not SQLite title scans.
        let anime_aliases=crate::tantivy_search::anime_aliases_for_title(db,title,4)
            .map_err(index_error)?;
        let best_len=anime_aliases.first().map(|alias|alias.clean_title.len())
            .unwrap_or(0);
        let ids=anime_aliases.into_iter()
            .filter(|alias|alias.clean_title.len()==best_len
                && key.starts_with(&alias.clean_title))
            .map(|alias|alias.imdb_id)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter().collect::<Vec<_>>();
        if !ids.is_empty(){
            let aliases=crate::tantivy_search::titles_by_ids(db,&ids).map_err(index_error)?;
            let mut eligibility=std::collections::HashMap::new();
            for row in aliases.into_iter().map(Aka::from) {
                if !is_series(&row.media_type){continue;}
                let yes=if let Some(&cached)=eligibility.get(&row.imdb_id){cached}
                    else {
                        let value=eligible(db,&row,season_gate)?;
                        eligibility.insert(row.imdb_id.clone(),value);
                        value
                    };
                if yes{rows.push(row);}
            }
        }
        if rows.is_empty(){
            // Keep the original exact indexed anime-ID discovery path as
            // a conservative fallback, for legacy datasets and alias
            // shapes that the prefix lookup cannot represent.
            let ids=crate::tantivy_search::anime_candidates(db,&key)
                .map_err(index_error)?;
            if !ids.is_empty(){
                let aliases=crate::tantivy_search::titles_by_ids(db,&ids)
                    .map_err(index_error)?;
                rows=filter(db,aliases.into_iter().map(Aka::from).collect(),
                    &release,series,year,season_gate)?;
            }
        }
    }
    // An eligible full literal (including an ambiguous literal shortlist)
    // always preempts bilingual interpretation. Only exact component aliases
    // can fill an otherwise empty strict result; broad mode is unchanged.
    let mut bilingual_title_matches=HashSet::new();
    if strict && rows.is_empty(){
        let aliases=bilingual_exact_aliases(db,title,year,series,season_gate)?;
        for row in aliases{
            bilingual_title_matches.insert((row.imdb_id.clone(),row.title.clone()));
            rows.push(row);
        }
    }
    if rows.is_empty(){return Ok((vec![],false));}
    // Keep all plausible identities until ranked. Unrelated word fragments
    // are rejected before season eligibility and expensive ID lookups.
    // Score every (IMDb title alias, source) independently and use its
    // strongest verifiable alignment. The discovery order is irrelevant.
    // Repeat appearances via exact/forward/reverse retrieval do not change
    // the winner, and aliases of the same IMDb work are compared as one work.
    // Original title boundaries are deliberately absent from Tantivy's
    // compact normalized key. Distinguish Supernatural (1) from
    // Super-Natural / Super.Natural (2) at shortlist ranking time only.
    // No extra search, SQL lookup, allocation, or index rebuild.
    let mut groups:BTreeMap<String,Vec<(Aka,TitleFit)>>=BTreeMap::new();
    let semantic_content_length=semantic_content.iter()
        .map(|word|word.chars().count()).sum::<usize>();
    // When the release names a season and the unique AniDB identity already
    // holds the exact IMDb title, it needs no boost to be found; without it,
    // a regular series with the same title (One Piece live action) competes
    // on equal terms and the series/anime rule in the ranking decides.
    let anime_boost=strict_anime_ids.len()==1 && !(series && required_season>0
        && rows.iter().any(|row|strict_anime_ids.contains(&row.imdb_id)
            && complete_title_alias(row,&key,&semantic_release,source_word_count)));
    for row in rows{
        if strict {
            let exact_imdb=complete_title_alias(&row,&key,
                &semantic_release,source_word_count);
            let alias_key=(row.imdb_id.clone(),row.title.clone());
            let exact_country=country_title_matches.contains(&alias_key);
            let exact_anime=strict_anime_ids.contains(&row.imdb_id);
            let exact_bilingual=bilingual_title_matches.contains(&alias_key);
            // An exact IMDb title that continues the parsed title in the
            // release (see above); only strict lookups fill this set here.
            let exact_continuation=extended_title_matches.contains(&alias_key);
            if !exact_imdb && !exact_country && !exact_anime && !exact_bilingual
                && !exact_continuation {continue;}
            // Prefer a unique exact AniDB identity: a named cour/season may
            // point to the correct parent IMDb series instead of a same-name
            // OVA. If the AniDB alias resolves to several eligible IMDb IDs,
            // do not grant any one of them an arbitrary priority.
            // Country-equivalent exact aliases outrank an unqualified IMDb
            // title but never replace a verified unique anime identity.
            let preference=if exact_anime && anime_boost {2}
                else if exact_country {1}else{0};
            let fit=TitleFit{tier:0,word_gap:0,longest_first:-preference,
                unmatched_bp:0,edge:0};
            groups.entry(row.imdb_id.clone()).or_default().push((row,fit));
            continue;
        }
        // Reuse the Unicode tokenization for the candidate's title-fit
        // evidence and exact-source comparison in this scoring pass.
        let alias_semantic=row.words().to_vec();
        let alias_key=(row.imdb_id.clone(),row.title.clone());
        let mut evidence=Vec::new();
        if ordinary_title_matches.contains(&alias_key){
            if let Some(fit)=title_fit(&key,&words,&release_words,
                &row,&semantic_release,Some(&alias_semantic)){evidence.push(fit);}
        }
        if country_title_matches.contains(&alias_key){
            // AU and "Australia" are equivalent *complete* release title
            // qualifiers when an exact imported IMDb alias confirms the
            // expanded form. A full qualified title must outrank a shorter
            // unqualified prefix ("Lego Masters"), regardless of votes.
            //
            // TitleFit::exact() has longest_first=0, which inadvertently
            // ranks BELOW a shorter prefix with a negative matched length.
            // Score the length of the original qualified title instead,
            // keeping ordinary lexical fit/season gates and the later
            // regional vote tie-breakers unchanged.
            evidence.push(TitleFit{tier:0,word_gap:0,longest_first:-(semantic_content_length as i64),
                unmatched_bp:0,edge:0});
        }
        if extended_title_matches.contains(&alias_key){
            if let Some(fit)=title_in_original_release_fit(
                &semantic_full_release,&semantic_release,
                semantic_content.len(),&row){evidence.push(fit);}
        }
        if suffix_title_matches.contains(&alias_key){
            if let Some(fit)=title_suffix_in_original_release_fit(
                &semantic_content,&row){evidence.push(fit);}
        }
        if imdb_title_suffix_matches.contains(&alias_key){
            if let Some(fit)=release_is_imdb_title_suffix_fit(
                &semantic_content,&row){evidence.push(fit);}
        }
        if let Some(fit)=title_prefix_in_original_release_fit(
            &semantic_content,&row){evidence.push(fit);}
        // Score the full source title consistently, including exact-match
        // rows that are also returned by a different discovery direction.
        if alias_semantic==semantic_content{
            evidence.push(TitleFit{tier:0,word_gap:0,longest_first:-(semantic_content_length as i64),
                unmatched_bp:0,edge:0});
        }
        let mut fit=evidence.into_iter().min().unwrap_or(TitleFit::fallback(
            row.clean.len()));
        // Distinct spellings can collapse to the same compact search key.
        // Prefer a candidate with the SAME number of original title words
        // before length, year, region or IMDb vote count breaks ties.
        // Do not penalize legitimate country equivalents, AniDB translations,
        // or validated partial prefix/suffix matches.
        if fit.tier==0 && row.clean==key
            && !country_title_matches.contains(&alias_key)
        {
            let alias_count=crate::title_normalization::title_word_count(&row.title);
            fit.word_gap=source_word_count.abs_diff(alias_count)
                .min(u16::MAX as usize) as u16;
        }
        groups.entry(row.imdb_id.clone()).or_default().push((row,fit));
    }
    // A shorter AKA can otherwise tie a complete title, e.g. "Bleach" for
    // a later "BLEACH 千年血戦篇" work. Compare full title.basics names
    // through Tantivy only when distinct IDs share an exact alias. All
    // comparisons are Unicode-preserving and work in both directions.
    let exact_ids=groups.iter().filter_map(|(id,aliases)|
        aliases.iter().any(|(_,fit)|fit.tier==0).then_some(id.clone()))
        .collect::<Vec<_>>();
    if !strict && exact_ids.len()>1 {
        let mut full_titles=BTreeMap::<String,Vec<Vec<String>>>::new();
        for id in &exact_ids {
            let forms=groups.get(id).unwrap().iter()
                .filter(|(a,_)|a.ordering==0
                    && a.region.as_deref().unwrap_or("").is_empty())
                .map(|(a,_)|a.words().to_vec()).collect::<Vec<_>>();
            if !forms.is_empty(){full_titles.insert(id.clone(),forms);}
        }
        let missing=exact_ids.iter().filter(|id|!full_titles.contains_key(*id))
            .cloned().collect::<Vec<_>>();
        if !missing.is_empty(){
            let fetched=crate::tantivy_search::titles_by_ids(db,&missing)
                .map_err(index_error)?;
            for item in fetched {
                if item.ordering==0
                    && item.region.as_deref().unwrap_or("").is_empty(){
                    full_titles.entry(item.imdb_id).or_default()
                        .push(semantic_words(&item.title));
                }
            }
        }
        // The penalty separates a shortened AKA from the work that really
        // carries this name. Without such an owner, an exact alias must not
        // fall below a mere prefix of the title ("Dragon Ball Kai", whose
        // primary name is longer, vs. the unrelated prefix "Dragon Ball").
        let canonical_owner=full_titles.values()
            .any(|forms|forms.iter().any(|full|full==&semantic_release));
        for id in exact_ids {
            if !canonical_owner {break;}
            let Some(forms)=full_titles.get(&id)else{continue};
            if forms.iter().any(|full|full==&semantic_release){continue;}
            // The parser can strip an AU/US country suffix and report only
            // "Lego Masters" even though the original release explicitly
            // reads "Lego Masters AU". Its canonical IMDb title may be the
            // fully equivalent "Lego Masters Australia". Do not demote that
            // verified country-qualified exact match as if it were a
            // shortened sequel title. Only exempt canonical forms that are
            // themselves *exact* expanded source-country aliases.
            let qualified_canonical=country_qualified.as_ref().is_some_and(|(_,keys)|
                groups.get(&id).is_some_and(|aliases|aliases.iter().any(|(a,_)|
                    country_title_matches.contains(&(a.imdb_id.clone(),a.title.clone()))))
                && forms.iter().any(|words|keys.contains(&clean_title(&words.join(" ")))));
            if qualified_canonical {continue;}
            // IMDb renamed BBC "Strike" to "C.B. Strike" but kept "Strike" as
            // its worldwide (XWW) title. That is a rename, not a shortened
            // AKA: keep it exact for a work with at least 100 times the votes
            // of every canonical owner, as the worldwide region rule requires.
            let votes_of=|id:&str|->i64{db.query_row_cached(
                "SELECT num_votes FROM imdb_ratings WHERE imdb_id=?1",[id],|r|r.get(0))
                .optional().unwrap_or(None).unwrap_or(0)};
            let worldwide_rename=groups.get(&id).is_some_and(|aliases|aliases.iter()
                .any(|(a,fit)|fit.tier==0&&a.region.as_deref()==Some("XWW")))
                &&votes_of(&id)>=full_titles.iter()
                    .filter(|(_,forms)|forms.iter().any(|full|full==&semantic_release))
                    .map(|(owner,_)|votes_of(owner)).max().unwrap_or(0).max(1)
                    .saturating_mul(100);
            if worldwide_rename {continue;}
            // Penalize a demonstrably shortened name, but NOT unrelated
            // translated aliases (e.g. exact English vs Japanese main title).
            let extension=forms.iter()
                .filter_map(|full|semantic_extension(&semantic_release,full))
                .min();
            if let Some(extension)=extension {
                if let Some(aliases)=groups.get_mut(&id){
                    for (_,fit) in aliases {
                        if fit.tier==0{*fit=extension;}
                    }
                }
            }
        }
    }
    // Longest whole-word title evidence in the original torrent outranks
    // shorter matching names, even if the longer IMDb title only partially
    // fits the source before the episode/technical marker. Year distance,
    // region, votes and earliest candidate year apply only to equal title fit.
    // Candidates below the lexical rank at `limit` cannot be returned.
    // Retain the entire tied boundary for the remaining criteria.
    // This avoids most per-IMDb rating, anime-ID and duplicate-title lookups.
    let mut ranked_groups=groups.into_iter().map(|(id,aliases)|{
        let best_fit=aliases.iter().map(|(_,fit)|*fit).min().unwrap();
        (best_fit,id,aliases)
    }).collect::<Vec<_>>();
    ranked_groups.sort_by_key(|(fit,_,_)|*fit);
    if ranked_groups.len()>limit {
        let cutoff=ranked_groups[limit-1].0;
        ranked_groups.retain(|(fit,_,_)|*fit<=cutoff);
    }
    let alias_keys=ranked_groups.iter()
        .flat_map(|(_,_,aliases)|aliases.iter().map(|(row,_)|row.clean.clone()))
        .collect::<std::collections::BTreeSet<_>>();
    let duplicates=crate::tantivy_search::duplicate_titles(db,&alias_keys)
        .map_err(index_error)?;
    // With no release year, every eligible work has zero distance.
    // Region always precedes votes, including season/episode releases.
    // Title fit and verified episode eligibility still outrank both.
    // An exact, Unicode-verified AniDB title is independent identity
    // evidence. IMDb lists the current season name of a long-running
    // franchise as a regional alias of the original work (Pokémon 1997 has
    // a US "Pokémon Horizons: The Series" alias), while the AniDB title
    // crosswalks only to the separate 2023 series. Among otherwise tied
    // works, prefer those the AniDB title maps to before comparing votes.
    let anidb_ids:HashSet<String>=if series && ranked_groups.len()>1 {
        crate::tantivy_search::anime_aliases_exact(db,title).map_err(index_error)?
            .into_iter().map(|alias|alias.imdb_id).collect()
    }else{HashSet::new()};
    // Only when the AniDB-linked work carries the title as its PRIMARY IMDb
    // title (ordering 0) and a competitor reaches it solely through a
    // secondary regional alias. Remakes with the same primary title
    // (Hunter x Hunter 1999/2011, Fruits Basket 2001/2019) keep votes.
    let primary_hits:HashSet<String>=ranked_groups.iter()
        .filter(|(best_fit,_,aliases)|aliases.iter()
            // Reached through "Title (USA)", it still has the title as its own.
            .any(|(row,fit)|row.ordering==0&&(fit==best_fit||country.is_some()&&row.clean==key)))
        .map(|(_,id,_)|id.clone()).collect();
    let anidb_primary=anidb_ids.iter().any(|id|primary_hits.contains(id));
    // IMDb also carries stray secondary aliases: The Sopranos has a US
    // "Family Guy" alias, and both series are from 1999. After year
    // distance and region, a work that holds the title as its primary IMDb
    // title outranks one that reaches it only through a secondary alias,
    // before votes. Works that share a primary title keep the vote order.
    // A foreign-language alias of a far more popular work ("Perdidos" for
    // Lost, "Merlina" for Wednesday) must not go to an obscure work with
    // that primary title: the rule applies only while the best such work
    // has at least a quarter of the alias holder's votes.
    let needs_primary_votes=!primary_hits.is_empty()
        &&ranked_groups.iter().any(|(_,id,_)|!primary_hits.contains(id));
    let primary_votes:i64=if needs_primary_votes {
        let mut best=0;
        for id in &primary_hits {
            let votes:i64=db.query_row_cached("SELECT num_votes FROM imdb_ratings WHERE imdb_id=?1",[id],|r|r.get(0))
                .optional().unwrap_or(None).unwrap_or(0);
            best=best.max(votes);
        }
        best
    }else{0};
    // IMDb lists the US and UK editions of a show with the same title in both
    // countries; an alias like "US Version" is what tells them apart.
    let other_editions:HashSet<String>=match country{
        Some(country) if series&&ranked_groups.len()>1=>{
            let ids=ranked_groups.iter().map(|(_,id,_)|id.clone()).collect::<Vec<_>>();
            crate::tantivy_search::titles_by_ids(db,&ids).map_err(index_error)?.into_iter()
                .filter(|row|crate::country_aliases::names_other_edition(&row.title,title,country))
                .map(|row|row.imdb_id).collect()
        }
        _=>HashSet::new(),
    };
    let anidb_rank=|id:&str,votes:i64|{
        let primary=primary_hits.contains(id);
        let anidb=i32::from(anidb_primary&&!anidb_ids.contains(id)&&!primary);
        let secondary=needs_primary_votes&&!primary&&votes<=primary_votes.saturating_mul(4);
        anidb*2+i32::from(secondary)
    };
    let mut metadata=if ranked_groups.len()>4 {
        let ids=ranked_groups.iter().map(|(_,id,_)|id.clone()).collect::<Vec<_>>();
        Some(shortlist_metadata(db,&ids)?)
    }else{None};
    let mut output=Vec::new();
    let mut work_votes=Vec::new();
    for (_,id,aliases) in ranked_groups{
        let prefetched=metadata.as_mut().and_then(|rows|rows.remove(&id));
        let votes:i64=if let Some((votes,_))=prefetched.as_ref() {*votes}else{
            db.query_row_cached("SELECT num_votes FROM imdb_ratings WHERE imdb_id=?1",[&id],|r|r.get(0))
                .optional().unwrap_or(None).unwrap_or(0)
        };
        let ids=if let Some((_,ids))=prefetched{ids}else{
            let mut ids=BTreeMap::new();
            let mut stmt=db.prepare_cached("SELECT type,value FROM anime_ids WHERE group_id=?1")?;
            for item in stmt.query_map([&id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?{
                let (k,v)=item?;ids.insert(k,v);
            }
            if !ids.contains_key("anidb"){
                let mut stmt=db.prepare_cached("SELECT DISTINCT anidb_id FROM anime_series_map WHERE imdb_id=?1")?;
                let linked=stmt.query_map([&id],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                if linked.len()==1{ids.insert("anidb".into(),linked[0].clone());}
            }
            ids
        };
        // Tantivy returns equally ranked aliases of one work in hash order.
        // Break the remaining tie by IMDb's own alias ordering and then the
        // text, so the published title is identical on every run. The
        // series/anime preference below is constant per work, so it is
        // added to the score only once every work's votes are known.
        let anidb=anidb_rank(&id,votes)*2;
        // IMDb renamed BBC "Strike" (34k votes) to "C.B. Strike" everywhere
        // but its worldwide (XWW) and a few regional rows, so a 49-vote
        // "Strike!" with a US row won on region. A worldwide title counts as
        // the default region only for a work with at least 100 times the
        // votes of the best primary-title holder: an XWW nickname ("Sunny"
        // for It's Always Sunny, 24x) or an obscure XWW alias still loses
        // to the work that carries the title as its own. The title must also
        // be whole words of the work's own primary title: XWW also holds
        // literal translations ("Twine" for The World Is Not Enough, "Story"
        // for Kahaani) that are not the name releases use.
        let worldwide=needs_primary_votes&&!primary_hits.contains(&id)
            &&votes>=primary_votes.max(1).saturating_mul(100)
            &&!semantic_release.is_empty()
            &&crate::tantivy_search::titles_by_ids(db,std::slice::from_ref(&id))
                .map_err(index_error)?.iter()
                .filter(|t|t.ordering==0&&t.region.as_deref().unwrap_or("").is_empty())
                .any(|t|semantic_words(&t.title).windows(semantic_release.len())
                    .any(|w|w==semantic_release.as_slice()));
        let (best,fit)=aliases.into_iter().min_by(|(a,fit_a),(b,fit_b)|
            (*fit_a,rank_without_id(a,year,duplicates.contains(&a.clean),country,anidb,votes,worldwide),
                a.ordering,&a.title)
            .cmp(&(*fit_b,rank_without_id(b,year,duplicates.contains(&b.clean),country,anidb,votes,worldwide),
                b.ordering,&b.title))
        ).unwrap();
        let mut score=(fit,rank(&best,year,duplicates.contains(&best.clean),country,anidb,votes,worldwide));
        if other_editions.contains(&id){score.1.1=2;}
        work_votes.push(votes);
        output.push((score,Match{imdb_id:id,title:best.title.clone(),year:best.year,
            category:best.category,matched_title:best.title,anime_ids:ids,media_type:best.media_type}));
    }
    // Among otherwise tied series (One Piece: the anime and the live-action
    // series share the title), a season in the release title points to the
    // regular series, and no season to the anime. The preferred kind needs
    // at least a quarter of the other kind's best votes, so an obscure
    // same-name series never displaces a well-known one (Monster S01E50:
    // a 148-vote drama does not beat the anime). It ranks after the
    // AniDB-title and primary-title rules and before votes, so year, title
    // fit, region and eligibility for the season still decide first.
    if series {
        let is_anime=|hit:&Match|hit.anime_ids.contains_key("anidb");
        let best_votes=|anime:bool|output.iter().zip(&work_votes)
            .filter(|((_,hit),_)|is_anime(hit)==anime)
            .map(|(_,votes)|*votes).max();
        let (best_anime,best_regular)=(best_votes(true),best_votes(false));
        if let (Some(best_anime),Some(best_regular))=(best_anime,best_regular){
            let prefer_anime=required_season<=0;
            let rival_best=if prefer_anime {best_regular}else{best_anime};
            for (((_,rank),hit),votes) in output.iter_mut().zip(&work_votes){
                let preferred=is_anime(hit)==prefer_anime
                    && votes.saturating_mul(4)>=rival_best;
                rank.2+=i32::from(!preferred);
            }
        }
    }
    // Broad matching ranks an explicit film year instead of requiring it.
    // A different film is still not the release: a partial title must be
    // within one year, and a complete title may differ by two years only
    // when it is the single complete-title identity (festival vs. release).
    // Strict mode already applies its own window; series are unaffected
    // because their release year is often a later season's air year.
    if !strict && !series && let Some(requested)=year {
        let complete=output.iter().filter(|((fit,_),_)|fit.tier==0).count();
        output.retain(|((fit,_),hit)|{
            if hit.year<=0 {return fit.tier==0;}
            let distance=(i64::from(hit.year)-i64::from(requested)).abs();
            distance<=1 || (fit.tier==0 && distance==2 && complete==1)
        });
    }
    // Shorts, videos and single episodes only fill in where no film or series
    // fits: a 36-vote episode never displaces the film it is named after.
    let extra=|hit:&Match|matches!(hit.media_type.as_str(),"short"|"tvShort"|"video"|"tvEpisode");
    output.sort_by(|a,b|(extra(&a.1),&a.0).cmp(&(extra(&b.1),&b.0)));
    // No season fits: among works tied before votes, the one with the most
    // seasons comes closest. It needs a tenth of the winner's votes, so an
    // obscure namesake does not win.
    if series&&!check_season&&let Some(((fit,first),_))=output.first(){
        let key=(*fit,first.0,first.1,first.2);
        let votes=-first.3;
        let mut best=(0,-1);
        for (index,((fit,rank),hit)) in output.iter().enumerate(){
            if (*fit,rank.0,rank.1,rank.2)!=key||(-rank.3).saturating_mul(10)<votes{continue;}
            let seasons:i64=db.query_row_cached("SELECT max_season FROM seasons WHERE imdb_id=?1",
                [&hit.imdb_id],|row|row.get(0)).optional()?.unwrap_or(0);
            if seasons>best.1{best=(index,seasons);}
        }
        output[..=best.0].rotate_right(1);
    }
    Ok((output.into_iter().take(limit).map(|(_,m)|m).collect(),exact_only))
}
/// A uniquely named AniDB part can use coordinates local to that part.
/// Prove the complete interval within the already identified IMDb family
/// before preferring it to a different work's ordinary/global bounds.
pub(crate) fn verified_named_part_remap(
    db:&Connection,imdb:&str,title:&str,season:i64,start:i64,end:i64,
)->rusqlite::Result<bool>{
    if !(1..=9_999).contains(&season)||start<=0||end<start
        ||end>99_999||end-start>=1_000{return Ok(false);}
    let aliases=crate::tantivy_search::anime_aliases_exact(db,title)
        .map_err(index_error)?;
    if aliases.is_empty()||aliases.iter().any(|alias|alias.imdb_id!=imdb)
        ||aliases.iter().map(|alias|alias.anidb_id.as_str())
            .collect::<std::collections::BTreeSet<_>>().len()!=1
        ||!crate::anime_title::has_specific_alias(db,imdb,title)?{
        return Ok(false);
    }
    let mapped=crate::anime_title::resolve_range(db,imdb,title,season,start,end)?;
    Ok(mapped.len()==(end-start+1) as usize
        &&mapped.iter().all(Option::is_some)
        &&mapped.iter().enumerate().any(|(index,episode)|
            episode.as_ref().is_some_and(|episode|
                episode.season!=season||episode.episode!=start+index as i64)))
}

/// A matching English IMDb alias can belong to an older OVA with too few
/// episodes, while the modern TV series is linked only by AniDB's English
/// alias (e.g. JoJo 1993 versus JoJo 2012 S02E37).
///
/// Prefer a verified named-part remap, then positive IMDb episode coverage,
/// then the established crosswalk fallback. Preserve order within each tier.
/// Only an episode-evidence miss can introduce a uniquely verified identity
/// from exact AniDB aliases. Named-part checks run only for competing
/// candidates; title discovery never scans SQLite or guesses offsets.
pub fn prefer_verified_episode_identity(
    db:&Connection,mut candidates:Vec<Match>,title:&str,season:i64,episode:i64,
)->rusqlite::Result<Vec<Match>>{
    if !(1..=9_999).contains(&season)||!(1..=99_999).contains(&episode){
        return Ok(candidates);
    }
    let competing=candidates.len()>1;
    let evidence=|id:&str|->rusqlite::Result<u8>{
        if competing && verified_named_part_remap(db,id,title,season,episode,episode)?{
            return Ok(3);
        }
        let max:Option<i64>=db.query_row_cached(
            "SELECT max_episode FROM season_episodes WHERE imdb_id=?1 AND season=?2",
            params![id,season],|r|r.get(0)).optional()?;
        if max.is_some_and(|max|(episode..=99_999).contains(&max)){return Ok(2);}
        // A direct AniDB default can be open-ended. It is weaker identity
        // evidence than an independently confirmed IMDb episode in another
        // same-name series; keep it as a fallback when bounds are unknown.
        Ok(u8::from(crate::episode_crosswalk::resolve_season(
            db,id,season,episode)?.is_some()))
    };
    // A verified named-part remap precedes ordinary/global IMDb bounds;
    // those bounds in turn precede an open-ended alternate crosswalk.
    // Preserve relative ranking among equally supported candidates.
    let mut support=Vec::with_capacity(candidates.len());
    for candidate in &candidates{support.push(evidence(&candidate.imdb_id)?);}
    let strongest=support.iter().copied().max().unwrap_or(0);
    if strongest>0{
        let mut confirmed=Vec::new();
        let mut unconfirmed=Vec::new();
        for (candidate,supported) in candidates.into_iter().zip(support) {
            if supported==strongest {confirmed.push(candidate)}else{unconfirmed.push(candidate)}
        }
        confirmed.extend(unconfirmed);
        return Ok(confirmed);
    }
    let key=clean_title(title);
    if key.is_empty() || (!crate::strict_match_mode() && key.len()<4){
        return Ok(candidates);
    }
    let aliases=if crate::strict_match_mode(){
        crate::tantivy_search::anime_aliases_exact(db,title)
    }else{crate::tantivy_search::anime_aliases_for_title(db,title,4)};
    let exact_anime_ids=aliases.map_err(index_error)?.into_iter()
        .filter(|alias|alias.clean_title==key)
        .map(|alias|alias.imdb_id)
        .collect::<std::collections::BTreeSet<_>>();
    // Never choose between multiple independently plausible anime works
    // with identical aliases solely because of a database iteration order.
    let mut verified=Vec::new();
    for id in exact_anime_ids {
        if candidates.iter().any(|c|c.imdb_id==id) || evidence(&id)?==0{continue;}
        verified.push(id);
    }
    if verified.len()!=1{return Ok(candidates);}
    let id=verified.pop().unwrap();
    let aliases=crate::tantivy_search::titles_by_ids(db,&[id.clone()])
        .map_err(index_error)?;
    let Some(best)=aliases.into_iter()
        .filter(|alias|is_series(&alias.media_type))
        .min_by_key(|alias|(
            if alias.original{0}else{1},
            alias.ordering,
            alias.title.len()
        )) else{return Ok(candidates)};
    // An EXACT AniDB alias equal to the parsed title and an independently
    // verified episode crosswalk already prove this identity. The canonical
    // IMDb name may be shorter or translated (JoJo 2012); the non-strict
    // minimum-length check applies to discovered IMDb lexical aliases.
    let mut anime_ids=BTreeMap::new();
    let mut stmt=db.prepare_cached("SELECT type,value FROM anime_ids WHERE group_id=?1")?;
    for row in stmt.query_map([&id],|r|
        Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))? {
        let (kind,value)=row?;
        anime_ids.insert(kind,value);
    }
    if !anime_ids.contains_key("anidb"){
        let mut stmt=db.prepare_cached(
            "SELECT DISTINCT anidb_id FROM anime_series_map WHERE imdb_id=?1")?;
        let linked=stmt.query_map([&id],|r|r.get::<_,String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if linked.len()==1{anime_ids.insert("anidb".into(),linked[0].clone());}
    }
    candidates.insert(0,Match{
        imdb_id:id,title:best.title.clone(),year:best.year,
        category:best.category,matched_title:best.title,
        anime_ids,media_type:best.media_type
    });
    Ok(candidates)
}
#[cfg(test)]
mod tests{
    #[test]
    fn a_later_candidate_must_continue_the_parsed_title_in_the_release(){
        let release="Fairy Tail: 100 Years Quest 001";
        assert!(super::release_continues_title_with(
            "Fairy Tail",release,"Fairy Tail: 100 Years Quest"));
        // Not strictly longer, not a continuation, or not in the release.
        assert!(!super::release_continues_title_with("Fairy Tail",release,"Fairy Tail"));
        assert!(!super::release_continues_title_with(
            "The Last of Us","The.Last.of.Us.S02.720p","Making of: The Last of Us"));
        assert!(!super::release_continues_title_with(
            "Breaking Bad","Breaking Bad Season 2","Season 2"));
        assert!(!super::release_continues_title_with(
            "Fairy Tail","Fairy Tail - 001","Fairy Tail: 100 Years Quest"));
    }


    fn bilingual_fixture()->Connection{
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,
                anidb_season INTEGER,tvdb_season INTEGER,start INTEGER,
                end INTEGER,offset INTEGER,map TEXT);").unwrap();
        for (id,title,year,kind) in [
            ("tt9883996","Caballo soñador",2020,"movie"),
            ("tt9883996","Dream Horse",2020,"movie"),
            ("tt8265928","Love at Second Sight",2019,"movie"),
            ("tt8265928","Mon Inconnue",2019,"movie"),
            ("tt0296042","Ichi the Killer",2001,"movie"),
            ("tt0296042","Koroshiya 1",2001,"movie"),
            ("tt6805938","El abismo",2022,"movie"),
            ("tt6805938","The Ledge",2022,"movie"),
            // Synthetic collisions exercise complete-set intersections,
            // independent source years/types, and Unicode/word boundaries.
            ("tt0000101","Love at Second Sight",2019,"movie"),
            ("tt0000102","El abismo",2022,"movie"),
            ("tt0000103","The Ledge",2022,"movie"),
            ("tt0000200","Bright Dream",2020,"movie"),
            ("tt0000200","Dream Horse 夢",2020,"movie"),
            ("tt0000400","Calendar Primary",2020,"movie"),
            ("tt0000400","Calendar Other",2021,"movie"),
            ("tt0000500","Type Primary",2020,"movie"),
            ("tt0000500","Type Other",2020,"tvSeries"),
            ("tt0000600","Complete Series",2020,"tvSeries"),
            ("tt0000600","Serie Complete",2020,"tvSeries"),
            ("tt0000700","Primary Alias",2020,"movie"),
            ("tt0000700","Second Alias",2020,"movie"),
            ("tt0000701","Primary Alias (Second Alias)",2020,"movie"),
            ("tt0000702","Primary Alias (Second Alias)",2020,"movie"),
            ("tt0000801","Shared First",2020,"movie"),
            ("tt0000801","Shared Second",2020,"movie"),
            ("tt0000802","Shared First",2020,"movie"),
            ("tt0000802","Shared Second",2020,"movie"),
        ]{
            db.execute("INSERT INTO titles VALUES(?1,?2,?3,?4,'work','US',1,0,?5)",
                params![id,title,clean_title(title),year,kind]).unwrap();
        }
        db.execute_batch("INSERT INTO seasons VALUES('tt0000500',2),('tt0000600',2);
            INSERT INTO imdb_ratings VALUES('tt0000101',1000000),('tt0000102',1000000),
                ('tt0000103',1000000),('tt0000700',1000000),('tt0000801',1000000);")
            .unwrap();
        db
    }

    #[test]
    fn strict_bilingual_complete_aliases_require_one_shared_eligible_identity(){
        let db=bilingual_fixture();
        for (title,year,expected) in [
            ("Caballo sonador (Dream Horse)",2020,"tt9883996"),
            ("Love at Second Sight [Mon Inconnue]",2019,"tt8265928"),
            ("Ichi The Killer (Koroshiya 1)",2001,"tt0296042"),
            ("El abismo (The Ledge)",2022,"tt6805938"),
            ("Dream Horse aka Caballo sonador",2020,"tt9883996"),
            ("Mon Inconnue AKA Love at Second Sight",2019,"tt8265928"),
        ]{
            let release=format!("{title}.{year}.1080p.WEB-DL-GROUP");
            let found=search_inner_mode(&db,title,Some(year),false,0,
                &release,false,1,false,true).unwrap().0;
            assert_eq!(found.len(),1,"{title}: {found:?}");
            assert_eq!(found[0].imdb_id,expected,
                "both complete aliases identify the work, regardless of competing votes");
            let wrong_year=search_inner_mode(&db,title,Some(2025),false,0,
                &release,false,20,false,true).unwrap().0;
            assert!(wrong_year.is_empty(),"strict production year remains mandatory");
        }
        let series=search_inner_mode(&db,"Complete Series [Serie Complete]",Some(2020),
            true,2,"Complete.Series.[Serie.Complete].S02E01",true,20,false,true)
            .unwrap().0;
        assert_eq!(series[0].imdb_id,"tt0000600");
        assert!(search_inner_mode(&db,"Complete Series [Serie Complete]",Some(2020),
            true,7,"Complete.Series.[Serie.Complete].S07E01",true,20,false,true)
            .unwrap().0.is_empty(),"both components retain season eligibility");
    }

    #[test]
    fn strict_bilingual_aliases_never_drop_unknown_or_inexact_components(){
        let db=bilingual_fixture();
        for (title,year,series) in [
            ("Dream Horse (Mon Inconnue)",None,false),
            ("Dream Horse [Not a Catalog Alias]",Some(2020),false),
            ("Bright Dream [Dream Horse 葉]",Some(2020),false),
            ("Bright Dream [Dream and Horse 夢]",Some(2020),false),
            // The components' years (2020, 2021) must both lie within one
            // year of the release year.
            ("Calendar Primary (Calendar Other)",Some(2019),false),
            ("Calendar Primary (Calendar Other)",Some(2022),false),
            ("Type Primary [Type Other]",Some(2020),false),
            ("Type Primary [Type Other]",Some(2020),true),
            ("Shared First [Shared Second]",Some(2020),false),
        ]{
            let found=search_inner_mode(&db,title,year,series,0,title,false,1,
                false,true).unwrap().0;
            assert!(found.is_empty(),"unverified/ambiguous component: {title}: {found:?}");
        }
        for year in [2020,2021]{
            let found=search_inner_mode(&db,"Calendar Primary (Calendar Other)",Some(year),
                false,0,"Calendar Primary (Calendar Other)",false,1,false,true).unwrap().0;
            assert_eq!(found.first().map(|hit|hit.imdb_id.as_str()),Some("tt0000400"),
                "both components within one year of {year}");
        }
    }

    #[test]
    fn eligible_full_literal_bracket_titles_preempt_bilingual_interpretation(){
        let db=bilingual_fixture();
        let title="Primary Alias (Second Alias)";
        let found=search_inner_mode(&db,title,Some(2020),false,0,title,false,20,
            false,true).unwrap().0;
        assert_eq!(found.len(),2,"retain the complete ambiguous literal shortlist");
        assert!(found.iter().all(|row|matches!(row.imdb_id.as_str(),
            "tt0000701"|"tt0000702")),
            "a high-vote shared component identity cannot replace full literal titles");
    }

    #[test]
    fn a_title_spelled_another_way_is_found_only_when_its_own_spelling_is_not(){
        let db=bilingual_fixture();
        for (id,title,year,kind) in [
            ("tt0071562","The Godfather Part II",1974,"movie"),
            ("tt0000901","Dune: Part Two",2024,"movie"),
            ("tt0000902","Own Spelling Part 2",2020,"movie"),
            ("tt0000903","Own Spelling Part II",2020,"movie"),
            ("tt4158110","Mr. Robot",2015,"tvSeries"),
        ]{
            db.execute("INSERT INTO titles VALUES(?1,?2,?3,?4,'work','US',1,0,?5)",
                params![id,title,clean_title(title),year,kind]).unwrap();
        }
        db.execute("INSERT INTO seasons VALUES('tt4158110',4)",[]).unwrap();
        let ids=|title:&str,year,series,season,release:&str|
            search_validated(&db,title,year,series,season,release,series,20,|hits|hits)
                .unwrap().into_iter().map(|hit|hit.imdb_id).collect::<Vec<_>>();
        assert_eq!(ids("The Godfather Part 2",Some(1974),false,0,"The.Godfather.Pt.2.1974"),["tt0071562"]);
        // The release text says "Pt", the title says "Part".
        assert_eq!(ids("The Godfather Part II",Some(1974),false,0,"The.Godfather.Pt.II.1974"),["tt0071562"]);
        assert_eq!(ids("Dune Part 2",Some(2024),false,0,"Dune.Part.2.2024"),["tt0000901"]);
        assert_eq!(ids("Own Spelling Part 2",Some(2020),false,0,"Own.Spelling.Part.2.2020"),["tt0000902"]);
        assert_eq!(ids("Mister Robot",None,true,1,"Mister.Robot.S01E01"),["tt4158110"]);
        // A tag, an absolute number or a scene group the parser left in the title.
        assert_eq!(ids("Dune Part Two German",Some(2024),false,0,"Dune.Part.Two.German.2024"),["tt0000901"]);
        assert_eq!(ids("Mr Robot - 05",None,true,1,"Mr Robot - 05 - S01E05"),["tt4158110"]);
        assert_eq!(ids("blow-own spelling part 2",Some(2020),false,0,"blow-own.spelling.part.2.2020"),["tt0000902"]);
        assert!(ids("Dune Part Two German",None,true,1,"Dune.Part.Two.German.S01E01").is_empty());
        assert!(ids("The Godfather Part 3",Some(1990),false,0,"The.Godfather.Part.3.1990").is_empty());
    }

    #[test]
    fn bilingual_component_grammar_is_terminal_balanced_bounded_and_nonrecursive(){
        assert_eq!(bilingual_title_parts("Caballo soñador (Dream Horse)"),
            Some(("Caballo soñador","Dream Horse")));
        assert_eq!(bilingual_title_parts("Ichi the Killer[Koroshiya 1]"),
            Some(("Ichi the Killer","Koroshiya 1")));
        assert_eq!(bilingual_title_parts("First AKA Second"),Some(("First","Second")));
        for title in ["First aka Second aka Third","Aka Second","First Akame",
            "First (Second) trailing","First ((Second))",
            "First [Second)","First (Second]","First [Second] (Third)",
            "(Second)","First []","First (Second", "First Second)"]{
            assert!(bilingual_title_parts(title).is_none(),"{title}");
        }
        assert!(bilingual_title_parts(&format!("{} [Second]","é".repeat(256))).is_none());
    }

    #[test]
    fn strict_complete_aliases_equate_and_with_ampersand_without_omitting_words(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt3007572','Locke & Key','lockekey',2020,'series','US',1,0,'tvSeries'),
                ('tt3457530','Fat Tony & Co','fattonyco',2014,'series','US',1,0,'tvMiniSeries'),
                ('tt0000001','Locke Key','lockekey',2020,'series','US',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt3007572',3),('tt3457530',1),('tt0000001',3);
            INSERT INTO imdb_ratings VALUES('tt3007572',1),('tt0000001',1000000);")
            .unwrap();
        for (title,season,expected) in [
            ("Locke and Key",3,"tt3007572"),
            ("Locke & Key",3,"tt3007572"),
            ("Fat Tony and Co",1,"tt3457530"),
            ("Fat Tony & Co",1,"tt3457530"),
            ("Locke Key",3,"tt0000001"),
        ]{
            let raw=format!("{title}.S{season:02}E01.1080p.WEB-DL-GROUP");
            let found=search_inner_mode(&db,title,None,true,season,&raw,
                true,20,false,true).unwrap().0;
            assert_eq!(found.len(),1,"{title}: {found:?}");
            assert_eq!(found[0].imdb_id,expected,
                "the connective is equivalent, but cannot be silently omitted");
        }
    }

    #[test]
    fn strict_matches_equivalent_unicode_apostrophes_and_decomposed_accents(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt0000001','JoJo''s Bizarre Adventure','jojosbizarreadventure',
                    2012,'series','US',1,0,'tvSeries'),
                ('tt0000002','Amélie','amelie',2001,'movie','FR',1,0,'movie'),
                ('tt0000003','V','v',1983,'series','US',1,0,'tvMiniSeries');")
            .unwrap();
        for (title,year,series,expected) in [
            ("JoJo’s Bizarre Adventure",2012,true,"tt0000001"),
            ("Ame\u{301}lie",2001,false,"tt0000002"),
            ("V",1983,true,"tt0000003"),
        ] {
            let release=format!("{title}.{year}.1080p");
            let hits=search_inner_mode(&db,title,Some(year),series,0,
                &release,false,5,false,true).unwrap().0;
            assert_eq!(hits.len(),1,"{title}: {hits:?}");
            assert_eq!(hits[0].imdb_id,expected);
        }
        // Word separators still distinguish separate names in strict mode.
        assert_ne!(semantic_words("JoJo s"),semantic_words("JoJo’s"));
    }

    /// Strict mode ranks all exact IMDb and AniDB identities together.
    /// A uniquely linked named anime part can beat a same-name unrelated
    /// IMDb work; ambiguous AniDB links must not acquire that priority.
    #[test]
    fn strict_prioritizes_unique_exact_anidb_part_over_same_name_imdb(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,
                title_type TEXT,language TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO titles VALUES
                ('tt0000100','Jojo Stone Ocean','jojostoneocean',2022,'series','US',1,0,'tvSeries'),
                ('tt0000200','Jojos Bizarre Adventure','jojosbizarreadventure',
                    2012,'series','JP',1,0,'tvSeries');
            INSERT INTO anidb_titles VALUES
                ('16187','Jojo Stone Ocean','jojostoneocean','main','en');
            INSERT INTO anime_series_map VALUES('tt0000200','16187','262954',0);
            INSERT INTO imdb_ratings VALUES('tt0000100',1000000),('tt0000200',1);").unwrap();
        let search_part=||search_inner_mode(&db,"Jojo Stone Ocean",None,true,0,
            "Jojo.Stone.Ocean.E01",true,5,false,true).unwrap().0;
        assert_eq!(search_part()[0].imdb_id,"tt0000200",
            "unique exact AniDB part should outrank the same-name IMDb work");
        db.execute("INSERT INTO anime_series_map VALUES('tt0000100','16187','262954',0)",[])
            .unwrap();
        assert_eq!(search_part()[0].imdb_id,"tt0000100",
            "ambiguous AniDB links cannot give arbitrary priority");
    }

    /// IMDb lists a renamed franchise season ("Pokémon Horizons: The
    /// Series") as a US alias of the popular 1997 work while a separate 2023
    /// work carries it as its primary title. An exact AniDB title that
    /// crosswalks only to the 2023 work decides the tie before IMDb votes.
    #[test]
    fn exact_anidb_title_breaks_a_same_alias_tie_before_votes(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,
                title_type TEXT,language TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE seasons(imdb_id TEXT PRIMARY KEY,max_season INTEGER);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,episode_count INTEGER,max_episode INTEGER);
            INSERT INTO titles VALUES
                ('tt0000197','Example Monsters','examplemonsters',1997,'series','',0,0,'tvSeries'),
                ('tt0000197','Example Monsters Horizons The Series','examplemonstershorizonstheseries',
                    1997,'series','US',0,191,'tvSeries'),
                ('tt0002023','Example Monsters Horizons The Series','examplemonstershorizonstheseries',
                    2023,'series','',0,0,'tvSeries'),
                ('tt0002023','Example Monsters Horizons The Series','examplemonstershorizonstheseries',
                    2023,'series','US',0,19,'tvSeries');
            INSERT INTO anidb_titles VALUES
                ('17777','Example Monsters Horizons: The Series','examplemonstershorizonstheseries','official','en'),
                ('230','Example Monsters','examplemonsters','official','en');
            INSERT INTO anime_series_map VALUES('tt0002023','17777','76703',1),
                ('tt0000197','230','76703',1);
            INSERT INTO seasons VALUES('tt0000197',25),('tt0002023',8);
            INSERT INTO season_episodes VALUES('tt0000197',1,82,82),('tt0002023',1,25,25);
            INSERT INTO imdb_ratings VALUES('tt0000197',57801),('tt0002023',1940);").unwrap();
        for strict in [false,true]{
            let hits=search_inner_mode(&db,"Example Monsters Horizons The Series",None,true,1,
                "Example.Monsters.Horizons.The.Series.S01.1080p",false,5,false,strict).unwrap().0;
            assert_eq!(hits[0].imdb_id,"tt0002023","strict={strict}: {hits:?}");
        }
        // Without the AniDB evidence, votes decide: the primary-title work
        // has under a quarter of the alias holder's votes.
        db.execute_batch("DELETE FROM anidb_titles WHERE anidb_id='17777'").unwrap();
        let hits=search_inner_mode(&db,"Example Monsters Horizons The Series",None,true,1,
            "Example.Monsters.Horizons.The.Series.S01.1080p",false,5,false,false).unwrap().0;
        assert_eq!(hits[0].imdb_id,"tt0000197");
    }

    /// IMDb lists a stray US "Family Guy" alias on The Sopranos; both
    /// series are from 1999 and The Sopranos has more votes. The work whose
    /// primary title it is wins while it has at least a quarter of the
    /// competitor's votes. Works sharing a primary title keep votes.
    #[test]
    fn primary_title_outranks_a_stray_secondary_alias_before_votes(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,
                title_type TEXT,language TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE seasons(imdb_id TEXT PRIMARY KEY,max_season INTEGER);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,episode_count INTEGER,max_episode INTEGER);
            INSERT INTO titles VALUES
                ('tt0000101','Example Family','examplefamily',1999,'series','',0,0,'tvSeries'),
                ('tt0000101','Example Family','examplefamily',1999,'series','US',0,20,'tvSeries'),
                ('tt0000202','The Other Crew','theothercrew',1999,'series','',0,0,'tvSeries'),
                ('tt0000202','Example Family','examplefamily',1999,'series','US',0,28,'tvSeries'),
                ('tt0000303','Shared Name','sharedname',2001,'series','',0,0,'tvSeries'),
                ('tt0000404','Shared Name','sharedname',2001,'series','',0,0,'tvSeries');
            INSERT INTO seasons VALUES('tt0000101',27),('tt0000202',6),('tt0000303',2),('tt0000404',2);
            INSERT INTO season_episodes VALUES('tt0000101',1,7,7),('tt0000202',1,13,13),
                ('tt0000303',1,10,10),('tt0000404',1,10,10);
            INSERT INTO imdb_ratings VALUES('tt0000101',393880),('tt0000202',606170),
                ('tt0000303',100),('tt0000404',5000);").unwrap();
        for strict in [false,true]{
            let hits=search_inner_mode(&db,"Example Family",None,true,1,
                "Example.Family.S01.1080p",false,5,false,strict).unwrap().0;
            assert_eq!(hits[0].imdb_id,"tt0000101","strict={strict}: {hits:?}");
            let hits=search_inner_mode(&db,"Shared Name",None,true,1,
                "Shared.Name.S01.1080p",false,5,false,strict).unwrap().0;
            assert_eq!(hits[0].imdb_id,"tt0000404","strict={strict}: {hits:?}");
        }
        // A far more popular alias holder keeps the title: the primary-title
        // work has under a quarter of its votes (foreign-language alias).
        db.execute("UPDATE imdb_ratings SET num_votes=90000 WHERE imdb_id='tt0000101'",[]).unwrap();
        for strict in [false,true]{
            let hits=search_inner_mode(&db,"Example Family",None,true,1,
                "Example.Family.S01.1080p",false,5,false,strict).unwrap().0;
            assert_eq!(hits[0].imdb_id,"tt0000202","strict={strict}: {hits:?}");
        }
    }

    #[test]
    fn strict_accepts_complete_country_alias_without_partial_title_search(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttus','Lego Masters','legomasters',2020,'series','US',1,0,'tvSeries'),
                ('ttau','Lego Masters Australia','legomastersaustralia',
                    2019,'series','AU',1,0,'tvSeries');
            INSERT INTO imdb_ratings VALUES('ttus',1000000),('ttau',1);").unwrap();
        let hits=search_inner_mode(&db,"Lego Masters",None,true,0,
            "Lego.Masters.AU.S03E09",true,5,false,true).unwrap().0;
        assert_eq!(hits[0].imdb_id,"ttau",
            "complete AU/Australia equivalence must beat unqualified IMDb");
        let incomplete=search_inner_mode(&db,"Lego Mas",None,true,0,
            "Lego.Mas.S03E09",true,5,false,true).unwrap().0;
        assert!(incomplete.is_empty(),"strict cannot accept a title prefix");
    }

    #[test]
    fn non_strict_accepts_complete_imdb_suffix_despite_longer_parsed_title(){
        // "Dahmer" is extra content at the front, not a reason to reject
        // an otherwise verified complete IMDb title at the release suffix.
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt1111111','Monster: The Jeffrey Dahmer Story',
                    'monsterthejeffreydahmerstory',2022,'series','US',1,0,'tvSeries'),
                ('tt2222222','Monster','monster',2004,'series','JP',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt1111111',1),('tt2222222',1);
            INSERT INTO imdb_ratings VALUES('tt1111111',1),('tt2222222',1000000);")
            .unwrap();
        let title="Dahmer Monster the Jeffrey Dahmer story";
        let release="Dahmer.Monster.The.Jeffrey.Dahmer.Story.S01E01";
        let broad=search_inner_mode(&db,title,None,true,1,release,true,10,
            false,false).unwrap().0;
        assert_eq!(broad.first().map(|candidate|candidate.imdb_id.as_str()),
            Some("tt1111111"),"complete IMDb suffix should survive: {broad:?}");
        let strict=search_inner_mode(&db,title,None,true,1,release,true,10,
            false,true).unwrap().0;
        assert!(strict.is_empty(),"strict must still require a complete exact alias");
    }


    #[test]
    fn same_compact_title_key_prefers_matching_word_count_over_imdb_votes(){
        // Both IMDb aliases share the key "supernatural" in Tantivy,
        // but the release's original word boundaries distinguish them.
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttone','Supernatural','supernatural',2005,'series','US',1,0,'tvSeries'),
                ('tttwo','Super-Natural','supernatural',2005,'series','US',1,0,'tvSeries');
            INSERT INTO imdb_ratings VALUES('ttone',10000000),('tttwo',1);")
            .unwrap();
        for (title,release,expected) in [
            ("Supernatural","Supernatural.S01E01.1080p","ttone"),
            ("Super-Natural","Super-Natural.S01E01.1080p","tttwo"),
            ("Super.Natural","Super.Natural.S01E01.1080p","tttwo"),
        ] {
            let (found,_) = search_inner_mode(
                &db,title,None,true,0,release,true,5,false,false).unwrap();
            assert_eq!(found[0].imdb_id,expected,"{title}: {found:?}");
            let (strict,_) = search_inner_mode(
                &db,title,None,true,0,release,true,5,false,true).unwrap();
            assert_eq!(strict[0].imdb_id,expected,"strict: {title}: {strict:?}");
            assert_eq!(strict.len(),1,"strict must reject different word boundaries");
        }
    }

    #[test]
    fn different_word_count_remains_a_non_strict_fallback_without_a_better_alias(){
        // Preserve broad-mode backward compatibility when no word-aligned
        // alternate IMDb title exists, but never loosen strict exact.
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttone','Supernatural','supernatural',2005,'series','US',1,0,'tvSeries');")
            .unwrap();
        let (broad,_) = search_inner_mode(
            &db,"Super.Natural",None,true,0,"Super.Natural.S01E01",
            true,5,false,false).unwrap();
        assert_eq!(broad[0].imdb_id,"ttone");
        let (strict,_) = search_inner_mode(
            &db,"Super.Natural",None,true,0,"Super.Natural.S01E01",
            true,5,false,true).unwrap();
        assert!(strict.is_empty(),"strict must not merge two original words");
    }

    #[test]
    fn strict_mode_retains_only_complete_exact_imdb_aliases(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt0000001','The Ed','theed',2025,'series','US',1,0,'tvSeries'),
                ('tt0000002','Monster: The Ed Gein Story','monstertheedgeinstory',
                    2025,'series','US',1,0,'tvSeries'),
                ('tt0000003','Dune','dune',2021,'movie','US',1,0,'movie'),
                ('tt0000004','Duneland','duneland',2020,'movie','US',1,0,'movie'),
                ('tt0000005','Bleach','bleach',2004,'series','US',1,0,'tvSeries'),
                ('tt0000006','BLEACH 千年血戦篇','bleach',2022,'series','JP',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt0000001',1),('tt0000002',1),
                ('tt0000005',17),('tt0000006',4);").unwrap();
        let fetch=|title:&str,raw:&str,series:bool|{
            search_inner_mode(&db,title,None,series,0,raw,false,20,false,true)
                .unwrap().0.into_iter().map(|m|m.imdb_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(fetch("The Ed","The.Ed.Gein.Story.S01E01",true),
            vec!["tt0000001"],"full-release suffix must not supersede exact title");
        assert!(fetch("The Ed Gein Story","The.Ed.Gein.Story.S01E01",true)
            .is_empty(),"partial source title must not recover longer IMDb title");
        assert_eq!(fetch("Dune","Dune.2021",false),vec!["tt0000003"],
            "strict exact matching works for keys shorter than six characters");
        assert!(fetch("Dunel","Dunel.2020",false).is_empty());
        assert_eq!(fetch("Bleach","Bleach.S01E01",true),vec!["tt0000005"],
            "Unicode-colliding longer aliases are not strict matches");
        assert_eq!(fetch("BLEACH 千年血戦篇","BLEACH.千年血戦篇.S01E01",true),
            vec!["tt0000006"]);
    }

    #[test]
    fn strict_mode_rejects_mismatched_year_without_retrying_partials(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt0000010','Star Force','starforce',2010,'movie','US',1,0,'movie'),
                ('tt0000011','Force','force',2025,'movie','US',1,0,'movie');")
            .unwrap();
        let (exact,_)=search_inner_mode(&db,"Star Force",Some(2025),false,
            0,"Star.Force.2025",false,20,false,true).unwrap();
        assert!(exact.is_empty(),
            "strict must discard the 2010 exact title for a 2025 torrent,
             and must not fall back to the shorter 2025 Force title");
    }

    #[test]
    fn requested_production_year_is_a_hard_constraint_only_in_strict_mode(){
        assert!(year_eligible(true,Some(2023),2023));
        assert!(year_eligible(true,Some(2023),2022),"strict allows one year either way");
        assert!(year_eligible(true,Some(2023),2024),"strict allows one year either way");
        assert!(!year_eligible(true,Some(2023),2021));
        assert!(!year_eligible(true,Some(2023),2025));
        assert!(!year_eligible(true,Some(2023),2005));
        assert!(!year_eligible(true,Some(2023),0));
        assert!(year_eligible(true,None,2005));
        assert!(year_eligible(true,None,0));
        assert!(year_eligible(false,Some(2023),2005));
        assert!(year_eligible(false,Some(2023),0));
    }

    #[test]
    fn strict_year_is_required_for_movie_and_series_duplicate_identities(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt9002005','The Island','theisland',2005,'movie','US',1,0,'movie'),
                ('tt9002023','The Island','theisland',2023,'movie','US',1,0,'movie'),
                ('tt8002005','Example Show','exampleshow',2005,'series','US',1,0,'tvSeries'),
                ('tt8002023','Example Show','exampleshow',2023,'series','US',1,0,'tvSeries'),
                ('tt8000000','Example Show','exampleshow',0,'series','US',1,0,'tvSeries');
            INSERT INTO imdb_ratings VALUES('tt9002005',1000000),
                ('tt9002023',1),('tt8002005',1000000),('tt8002023',1);")
            .unwrap();

        for (title,year,series,release,expected) in [
            ("The Island",2023,false,"The.Island.2023.1080p", "tt9002023"),
            ("Example Show",2023,true,"Example.Show.2023.S01E01", "tt8002023"),
        ]{
            let (strict,_) = search_inner_mode(&db,title,Some(year),series,0,
                release,series,20,false,true).unwrap();
            assert_eq!(strict.len(),1,"{release}: {strict:?}");
            assert_eq!(strict[0].imdb_id,expected,"{release}");
            let (unspecified,_) = search_inner_mode(&db,title,None,series,0,
                release,series,20,false,true).unwrap();
            assert!(unspecified.len()>=2,"no production year must preserve all exact names");
            let (missing,_) = search_inner_mode(&db,title,Some(2017),series,0,
                release,series,20,false,true).unwrap();
            assert!(missing.is_empty(),"wrong release year must not return any identity");
        }
        let (broad,_) = search_inner_mode(&db,"The Island",Some(2023),false,0,
            "The.Island.2023",false,20,false,false).unwrap();
        assert_eq!(broad.len(),1,
            "non-strict no longer keeps a film from another decade as a fallback");
        assert_eq!(broad[0].imdb_id,"tt9002023");
        let (near,_) = search_inner_mode(&db,"The Island",Some(2024),false,0,
            "The.Island.2024",false,20,false,false).unwrap();
        assert_eq!(near.iter().map(|hit|hit.imdb_id.as_str()).collect::<Vec<_>>(),
            vec!["tt9002023"],"a one-year difference is still tolerated");
    }

    #[test]
    fn strict_year_excludes_anidb_linked_work_with_different_imdb_year(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,
                title_type TEXT,language TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO titles VALUES
                ('tt7002005','The Duke of Death','thedukeofdeath',
                    2005,'series','US',1,0,'tvSeries'),
                ('tt7002021','The Duke of Death','thedukeofdeath',
                    2021,'series','US',1,0,'tvSeries');
            INSERT INTO anidb_titles VALUES
                ('7777','Shinigami Bocchan','shinigamibocchan','main','ja');
            INSERT INTO anime_series_map VALUES
                ('tt7002005','7777','12345',0),
                ('tt7002021','7777','12345',0);")
            .unwrap();
        let search=|year|search_inner_mode(&db,"Shinigami Bocchan",year,true,0,
            "Shinigami.Bocchan.S01E01",true,20,false,true).unwrap().0;
        let found=search(Some(2021));
        assert_eq!(found.len(),1);
        assert_eq!(found[0].imdb_id,"tt7002021");
        assert!(search(Some(2019)).is_empty(),"no year-compatible identity exists");
        assert_eq!(search(None).len(),2,"without year, both AniDB identities remain");
    }

    #[test]
    fn strict_mode_allows_exact_anidb_alias_with_distinct_english_imdb_name(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,
                title_type TEXT,language TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO titles VALUES
                ('tt0000020','The Duke of Death','thedukeofdeath',
                    2021,'series','US',1,0,'tvSeries');
            INSERT INTO anidb_titles VALUES
                ('7777','Shinigami Bocchan','shinigamibocchan','main','ja');
            INSERT INTO anime_series_map VALUES('tt0000020','7777','12345',0);")
            .unwrap();
        let (strict,_)=search_inner_mode(&db,"Shinigami Bocchan",None,
            true,0,"Shinigami.Bocchan.S01E01",true,20,false,true).unwrap();
        assert_eq!(strict.len(),1);
        assert_eq!(strict[0].imdb_id,"tt0000020");
        let (partial,_)=search_inner_mode(&db,"Shinigami",None,true,0,
            "Shinigami.S01E01",true,20,false,true).unwrap();
        assert!(partial.is_empty(),"no partial AniDB alias fallback");
    }

    /// Exacts must be fast without changing duplicate-title ranking, including
    /// two IMDb works that share the same complete title and have different years.
    #[test]
    fn exact_first_matches_exhaustive_ranking_for_complete_titles(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttmatrix','The Matrix','thematrix',1999,'movie','US',1,0,'movie'),
                ('ttnew','The Matrix','thematrix',2010,'movie','US',1,0,'movie'),
                ('ttsequel','The Matrix Reloaded','thematrixreloaded',2003,'movie','US',1,0,'movie');
            INSERT INTO imdb_ratings VALUES('ttmatrix',10),('ttnew',100000),
                ('ttsequel',999999);").unwrap();
        let args=("The Matrix",Some(1999),false,0,"The.Matrix.1999.1080p.BluRay",false,20);
        let (fast,exact_only)=search_inner(&db,args.0,args.1,args.2,args.3,
            args.4,args.5,args.6,false).unwrap();
        assert!(exact_only,"complete six-character-plus IMDb alias uses the fast path");
        let (full,used_fast)=search_inner(&db,args.0,args.1,args.2,args.3,
            args.4,args.5,args.6,true).unwrap();
        assert!(!used_fast);
        assert_eq!(fast.iter().map(|item|&item.imdb_id).collect::<Vec<_>>(),
            full.iter().map(|item|&item.imdb_id).collect::<Vec<_>>());
        assert_eq!(fast[0].imdb_id,"ttmatrix");
    }

    #[test]
    fn five_character_title_keeps_all_lexical_search_paths(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES('ttshort','DuneX','dunex',2020,'movie','US',1,0,'movie');")
            .unwrap();
        let (hits,exact_only)=search_inner(&db,"DuneX",Some(2020),false,0,
            "DuneX.2020.WEB-DL",false,20,false).unwrap();
        assert!(!exact_only);
        assert_eq!(hits[0].imdb_id,"ttshort");
    }

    #[test]
    fn rejected_exact_only_candidate_retries_full_search_after_api_gate(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttold','Star Force','starforce',2010,'movie','US',1,0,'movie'),
                ('ttnew','Force','force',2025,'movie','US',1,0,'movie');")
            .unwrap();
        let (quick,exact_only)=search_inner(&db,"Star Force",Some(2025),false,0,
            "Star.Force.2025",false,20,false).unwrap();
        assert!(exact_only);
        assert!(quick.is_empty(),
            "an exact title fifteen years from the release year is not the film");
        // Mirrors the production /match year gate: rejected exact results
        // must never prevent a shorter, word-boundary-safe newer candidate.
        let valid=search_validated(&db,"Star Force",Some(2025),false,0,
            "Star.Force.2025",false,20,|hits|{
                hits.into_iter().filter(|hit|hit.year==2025).collect()
            }).unwrap();
        let full=search_inner(&db,"Star Force",Some(2025),false,0,
            "Star.Force.2025",false,20,true).unwrap().0;
        assert_eq!(valid.iter().map(|hit|&hit.imdb_id).collect::<Vec<_>>(),
            full.iter().filter(|hit|hit.year==2025)
                .map(|hit|&hit.imdb_id).collect::<Vec<_>>());
        assert_eq!(valid[0].imdb_id,"ttnew");
    }

    #[test]
    fn longer_original_title_disables_exact_hit_for_shorter_parser_title(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttshort','The Office','theoffice',2005,'series','US',1,0,'tvSeries'),
                ('ttlong','The Office US','theofficeus',2005,'series','US',1,0,'tvSeries');
            INSERT INTO seasons VALUES('ttshort',9),('ttlong',9);
            INSERT INTO imdb_ratings VALUES('ttshort',50000),('ttlong',1);")
            .unwrap();
        let (hits,exact_only)=search_inner(&db,"The Office",None,true,1,
            "The.Office.US.S01E01",true,20,false).unwrap();
        assert!(!exact_only,"the source contains an additional title word");
        assert_eq!(hits[0].imdb_id,"ttlong",
            "longer full-source identity must outrank a shorter exact parser hit");
    }

    #[test]
    fn incomplete_or_unicode_qualified_exact_title_never_shortcuts(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttshort','The Ed','theed',2025,'series','US',1,0,'tvSeries'),
                ('ttgein','Monster: The Ed Gein Story','monstertheedgeinstory',
                    2025,'series','US',0,0,'tvSeries'),
                ('ttbleach','Bleach','bleach',2004,'series','US',1,0,'tvSeries'),
                ('ttjapan','BLEACH 千年血戦篇','bleach',2022,'series','JP',1,0,'tvSeries');
            INSERT INTO seasons VALUES('ttshort',1),('ttgein',2),
                ('ttbleach',17),('ttjapan',4);").unwrap();
        let (short,shortcut)=search_inner(&db,"The Ed",None,true,1,
            "The.Ed.Gein.Story.S01E01",true,20,false).unwrap();
        assert!(!shortcut);
        assert_eq!(short[0].imdb_id,"ttgein",
            "longer IMDb suffix must beat an exact but truncated parser title");
        let (anime,shortcut)=search_inner(&db,"Bleach",None,true,1,
            "Bleach.千年血戦篇.S01E01",true,20,false).unwrap();
        assert!(!shortcut,"a truncated Unicode title cannot use exact-only");
        let full=search_inner(&db,"Bleach",None,true,1,
            "Bleach.千年血戦篇.S01E01",true,20,true).unwrap().0;
        assert_eq!(anime.iter().map(|hit|&hit.imdb_id).collect::<Vec<_>>(),
            full.iter().map(|hit|&hit.imdb_id).collect::<Vec<_>>());
        let (complete,exact_only)=search_inner(&db,"Bleach 千年血戦篇",None,
            true,1,"Bleach.千年血戦篇.S01E01",true,20,false).unwrap();
        assert!(exact_only);
        assert_eq!(complete[0].imdb_id,"ttjapan",
            "full Unicode identity is preferred over a colliding ASCII alias");
    }


    use super::*;
    #[test] fn votes_replace_alias_count_as_tiebreaker(){
        let db=Connection::open_in_memory().unwrap();
        db.create_scalar_function("reverse",1,
            rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
                |rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx|{let s:String=ctx.get(0)?;Ok(s.chars().rev().collect::<String>())}).unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES('ttlow','Example','example',2020,'movie','',1,0,'movie');
            INSERT INTO titles VALUES('tthigh','Example','example',2020,'movie','',1,0,'movie');
            INSERT INTO titles VALUES('ttlow','Example alternate','examplealternate',2020,'movie','',0,1,'movie');
            INSERT INTO imdb_ratings VALUES('ttlow',100);
            INSERT INTO imdb_ratings VALUES('tthigh',50000);").unwrap();
        let found=search(&db,"Example",Some(2020),false,0,"Example.2020",false,1).unwrap();
        assert_eq!(found.len(),1);
        assert_eq!(found[0].imdb_id,"tthigh",
            "lexical cutoff must retain all tied identities for vote ranking");
    }
    #[test]
    fn films_rank_before_shorts_videos_and_episodes_of_the_same_name(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES('ttfilm','Fire Saga','firesaga',2020,'movie','',1,0,'movie');
            INSERT INTO titles VALUES('ttepisode','Fire Saga','firesaga',2020,'movie','',1,0,'tvEpisode');
            INSERT INTO titles VALUES('ttvideo','Lone Video','lonevideo',2003,'movie','',1,0,'video');
            INSERT INTO imdb_ratings VALUES('ttfilm',10);
            INSERT INTO imdb_ratings VALUES('ttepisode',50000);
            INSERT INTO imdb_ratings VALUES('ttvideo',10);").unwrap();
        let found=search(&db,"Fire Saga",Some(2020),false,0,"Fire.Saga.2020",false,2).unwrap();
        assert_eq!(found.iter().map(|m|m.imdb_id.as_str()).collect::<Vec<_>>(),["ttfilm","ttepisode"],
            "a popular episode never displaces the film of the same name");
        let found=search(&db,"Lone Video",Some(2003),false,0,"Lone.Video.2003",false,1).unwrap();
        assert_eq!(found[0].imdb_id,"ttvideo","with no film, a video is matchable");
    }
    #[test]
    fn votes_precede_year_when_release_year_is_missing_even_with_episode_coordinates(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            INSERT INTO titles VALUES
                ('ttold','Example','example',1993,'series','US',1,0,'tvSeries'),
                ('ttnew','Example','example',2012,'series','US',1,0,'tvSeries');
            INSERT INTO seasons VALUES('ttold',5),('ttnew',5);
            INSERT INTO imdb_ratings VALUES('ttold',100),('ttnew',90000);")
            .unwrap();
        // A missing year must choose popularity regardless of whether the
        // parsed torrent has a season, an episode, both, or neither.
        for (season,has_episode,release) in [
            (0,false,"Example"),
            (0,true,"Example.E37"),
            (2,false,"Example.S02"),
            (2,true,"Example.S02E37"),
        ] {
            let found=search(&db,"Example",None,true,season,release,has_episode,1).unwrap();
            assert_eq!(found.len(),1,"release: {release}");
            assert_eq!(found[0].imdb_id,"ttnew","release: {release}");
        }
        // An explicit year is still authoritative ahead of popularity.
        let with_year=search(&db,"Example",Some(1993),true,2,
            "Example.1993.S02E37",true,1).unwrap();
        assert_eq!(with_year[0].imdb_id,"ttold");
        // Eligibility continues to outrank popularity even with no year.
        db.execute("UPDATE seasons SET max_season=1 WHERE imdb_id='ttnew'",[])
            .unwrap();
        let eligible=search(&db,"Example",None,true,4,
            "Example.S04E37",true,1).unwrap();
        assert_eq!(eligible[0].imdb_id,"ttold");
    }
    #[test]
    fn ranking_orders_year_region_votes_then_earliest_year(){
        let candidate=|id:&str,year:i32,region:&str|{
            Aka{imdb_id:id.into(),title:"Example".into(),clean:"example".into(),
                year,category:"movie".into(),region:Some(region.into()),
                ordering:0,media_type:"movie".into(),words:Default::default()}
        };
        let us_old=candidate("ttus",2018,"US");
        let no_exact=candidate("ttno",2020,"NO");
        let no_old=candidate("ttno",2018,"NO");
        // An explicit release year always beats popularity and region.
        assert!(rank(&no_exact,Some(2020),true,None,0,1,false)
            <rank(&us_old,Some(2020),true,None,0,1_000_000,false));
        // Region wins ahead of popularity even without a country marker.
        assert!(rank(&us_old,Some(2018),true,None,0,1,false)
            <rank(&no_old,Some(2018),true,None,0,1_000_000,false));
        assert!(rank(&us_old,None,true,None,0,1,false)
            <rank(&no_old,None,true,None,0,1_000_000,false));
        // Explicit country qualifier: prefer the requested region first.
        assert!(rank(&us_old,Some(2018),true,Some("US"),0,1,false)
            <rank(&no_old,Some(2018),true,Some("US"),0,1_000_000,false));
        assert!(rank(&no_old,None,true,Some("NO"),0,1,false)
            <rank(&us_old,None,true,Some("NO"),0,1_000_000,false));
        // British releases use IMDb's GB regional title code.
        let british=candidate("ttgb",2018,"GB");
        assert!(rank(&british,None,true,Some("UK"),0,1,false)
            <rank(&us_old,None,true,Some("UK"),0,1_000_000,false));
        // An exact AniDB title crosswalk outranks IMDb popularity.
        assert!(rank(&us_old,None,true,None,0,1,false)
            <rank(&no_old,None,false,None,1,1_000_000,false));
        // If region is not applicable, votes alone lead.
        assert!(rank(&no_old,Some(2018),false,None,0,2,false)
            <rank(&us_old,Some(2018),false,None,0,1,false));
        // A complete vote/region/year-distance tie favors the earliest year.
        assert!(rank(&us_old,None,true,None,0,100,false)
            <rank(&candidate("ttnew",2020,"US"),None,true,None,0,100,false));
        // The same applies when two years are equally close to the given year.
        assert!(rank(&us_old,Some(2019),true,None,0,100,false)
            <rank(&candidate("ttnew",2020,"US"),Some(2019),true,None,0,100,false));
        // An unknown metadata year is not preferred as the earliest known.
        assert!(rank(&us_old,None,true,None,0,100,false)
            <rank(&candidate("ttmissing",0,"US"),None,true,None,0,100,false));
        // IMDb ID makes exact ties deterministic, but is not a semantic score.
        assert!(rank(&candidate("ttaaa",2020,"US"),None,true,None,0,100,false)
            <rank(&candidate("ttbbb",2020,"US"),None,true,None,0,100,false));
    }

    #[test]
    fn region_precedes_votes_with_or_without_explicit_country(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttus','Example','example',2020,'movie','US',0,99,'movie'),
                ('ttno','Example','example',2020,'movie','NO',1,0,'tvMovie'),
                ('ttgb','Example','example',2020,'movie','GB',1,0,'movie');
            INSERT INTO imdb_ratings VALUES('ttus',10),('ttno',100000),('ttgb',1000);")
            .unwrap();
        for specified_year in [None,Some(2020)] {
            // Without a country qualifier, the existing US-first
            // preference beats vote count for otherwise equal title/year.
            let found=search(&db,"Example",specified_year,false,0,
                "Example.1080p",false,3).unwrap();
            assert_eq!(found.iter().map(|m|m.imdb_id.as_str())
                .collect::<Vec<_>>(),vec!["ttus","ttno","ttgb"]);
            // Country explicitly supplied: requested region wins before votes.
            let us=search(&db,"Example",specified_year,false,0,
                "Example.US.1080p",false,3).unwrap();
            assert_eq!(us[0].imdb_id,"ttus");
            let gb=search(&db,"Example",specified_year,false,0,
                "Example.UK.1080p",false,3).unwrap();
            assert_eq!(gb[0].imdb_id,"ttgb");
            let no=search(&db,"Example",specified_year,false,0,
                "Example.Norge.1080p",false,3).unwrap();
            assert_eq!(no[0].imdb_id,"ttno");
        }
    }

    #[test]
    fn editions_of_a_show_follow_the_country_and_an_unlisted_season_is_kept(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,title_type TEXT,language TEXT);
            INSERT INTO seasons VALUES('ttus',8),('ttnew',14),('ttuk',10),('ttobscure',15);
            INSERT INTO imdb_ratings VALUES('ttus',49823),('ttnew',10667),('ttuk',6198),('ttobscure',25);").unwrap();
        for (id,year,edition) in [("ttus",1998,Some("Whose Line? US Version")),
            ("ttnew",2013,Some("Whose Line? (USA)")),("ttobscure",2009,Some("Whose Line? America")),("ttuk",1988,None)]{
            for (ordering,(title,region)) in [("Whose Line?",""),("Whose Line?","US"),("Whose Line?","GB")]
                .into_iter().chain(edition.map(|title|(title,"SE"))).enumerate(){
                db.execute("INSERT INTO titles VALUES(?1,?2,?3,?4,'series',?5,0,?6,'tvSeries')",
                    params![id,title,clean_title(title),year,region,ordering as i64]).unwrap();
            }
        }
        for strict in [true,false]{
            let first=|season:i64,release:&str|search_inner_mode(&db,"Whose Line",None,true,season,
                release,true,20,false,strict).unwrap().0.first().map(|hit|hit.imdb_id.clone());
            assert_eq!(first(1,"Whose Line S01E01").as_deref(),Some("ttus"));
            assert_eq!(first(1,"Whose Line (US) - S01E01").as_deref(),Some("ttus"));
            assert_eq!(first(1,"Whose Line (UK) - S01E01").as_deref(),Some("ttuk"));
            assert_eq!(first(1,"Whose.Line.UK.S01E01").as_deref(),Some("ttuk"));
            assert_eq!(first(21,"Whose Line (US) - S21E01"),None);
        }
        let any=|title:&str,year|search_any_season(&db,title,year,21,&format!("{title} (US) - S21E01"),20)
            .unwrap().first().map(|hit|hit.imdb_id.clone());
        // Most seasons (14) before most votes (ttus, 8), but 25 votes are too few.
        assert_eq!(any("Whose Line",None).as_deref(),Some("ttnew"));
        // Only complete titles, and an explicit year still counts.
        assert_eq!(any("Whose Line Extra",None),None);
        assert_eq!(any("Whose Line",Some(1998)).as_deref(),Some("ttus"));
    }

    #[test]
    fn worldwide_title_counts_as_default_region(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttnew','Example!','example',2026,'movie','',1,0,'movie'),
                ('ttnew','Example!','example',2026,'movie','US',0,1,'movie'),
                ('ttbbc','C.B. Example','cbexample',2017,'movie','',1,0,'movie'),
                ('ttbbc','C.B. Example','cbexample',2017,'movie','US',0,1,'movie'),
                ('tttr','Other Name','othername',2015,'movie','',1,0,'movie'),
                ('tttr','Other Name','othername',2015,'movie','US',0,1,'movie'),
                ('tttr','Example','example',2015,'movie','XWW',0,2,'movie'),
                ('ttbbc','Example','example',2017,'movie','XWW',0,2,'movie'),
                ('ttbbc','Example','example',2017,'movie','CA',0,3,'movie');
            INSERT INTO imdb_ratings VALUES('ttnew',49),('ttbbc',34033),('tttr',20000);")
            .unwrap();
        // Production matches in strict mode, which keeps "C.B. Example" an
        // exact holder of the "Example" alias.
        let find=|release:&str|search_inner_mode(&db,"Example",None,false,0,release,false,3,
            false,true).unwrap().0;
        // No country marker: the worldwide title ties with the US one on
        // region, so votes decide.
        let found=find("Example.1080p");
        assert_eq!(found[0].imdb_id,"ttbbc");
        // Broad (non-strict) matching must not demote the renamed work as a
        // shortened alias of "Example!" before the region rule applies.
        let broad=search_inner_mode(&db,"Example",None,false,0,"Example.1080p",false,3,
            false,false).unwrap().0;
        assert_eq!(broad[0].imdb_id,"ttbbc");
        // An explicit US marker still prefers the US title.
        let us=find("Example.US.1080p");
        assert_eq!(us[0].imdb_id,"ttnew");
        // Under 100x the primary holder's votes, an XWW alias (a nickname
        // such as "Sunny" for It's Always Sunny) does not outrank the work
        // that carries the title as its own.
        db.execute("UPDATE imdb_ratings SET num_votes=1000 WHERE imdb_id='ttnew'",[]).unwrap();
        let close=find("Example.1080p");
        assert_eq!(close[0].imdb_id,"ttnew");
        // An XWW translation that is not part of the work's own primary
        // title ("Twine" for The World Is Not Enough) never counts.
        db.execute("UPDATE imdb_ratings SET num_votes=49 WHERE imdb_id='ttnew'",[]).unwrap();
        db.execute("DELETE FROM titles WHERE imdb_id='ttbbc'",[]).unwrap();
        let translated=find("Example.1080p");
        assert_eq!(translated[0].imdb_id,"ttnew");
    }

    #[test]
    fn earliest_year_breaks_complete_vote_region_and_year_distance_ties(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttold','Example','example',2018,'movie','US',1,0,'movie'),
                ('ttnew','Example','example',2020,'movie','US',0,0,'movie');
            INSERT INTO imdb_ratings VALUES('ttold',100),('ttnew',100);")
            .unwrap();
        let old=search(&db,"Example",None,false,0,"Example.1080p",false,2)
            .unwrap();
        assert_eq!(old[0].imdb_id,"ttold");
        // The release year 2019 is equidistant from 2018 and 2020.
        let equidistant=search(&db,"Example",Some(2019),false,0,
            "Example.2019",false,2).unwrap();
        assert_eq!(equidistant[0].imdb_id,"ttold");
        // More votes still outrank the earliest candidate year.
        db.execute("UPDATE imdb_ratings SET num_votes=101 WHERE imdb_id='ttnew'",[])
            .unwrap();
        let popular=search(&db,"Example",None,false,0,
            "Example.1080p",false,2).unwrap();
        assert_eq!(popular[0].imdb_id,"ttnew");
    }

    #[test]
    fn votes_break_equal_movie_type_and_title_alias_ties(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('ttmovie','Same','same',2020,'movie','US',1,0,'movie'),
                ('tttv','Same','same',2020,'movie','US',0,0,'tvMovie');
            INSERT INTO imdb_ratings VALUES('ttmovie',10),('tttv',10000);")
            .unwrap();
        let found=search(&db,"Same",Some(2020),false,0,
            "Same.2020",false,1).unwrap();
        assert_eq!(found[0].imdb_id,"tttv",
            "media type and original flag are not ranking factors");
    }
    #[test]
    fn same_title_series_prefers_regular_series_with_season_and_anime_without(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            INSERT INTO titles VALUES
                ('tt0388629','One Piece','onepiece',1999,'series','',0,0,'tvSeries'),
                ('tt11737520','One Piece','onepiece',2023,'series','',0,0,'tvSeries');
            INSERT INTO imdb_ratings VALUES('tt0388629',370000),('tt11737520',210000);
            INSERT INTO anime_ids VALUES('tt0388629','anidb','69');
            INSERT INTO anime_series_map VALUES('tt0388629','69',0);
            INSERT INTO seasons VALUES('tt0388629',22),('tt11737520',3);")
            .unwrap();
        // A season in the release title: the regular (live-action) series,
        // even though the anime has more votes.
        let season=search(&db,"One Piece",None,true,1,"One.Piece.S01E01",true,1).unwrap();
        assert_eq!(season[0].imdb_id,"tt11737520");
        // No season: the anime.
        let absolute=search(&db,"One Piece",None,true,0,"One Piece - 1071",true,1).unwrap();
        assert_eq!(absolute[0].imdb_id,"tt0388629");
        // An explicit year still decides first.
        let dated=search(&db,"One Piece",Some(1999),true,1,"One.Piece.1999.S01E01",true,1).unwrap();
        assert_eq!(dated[0].imdb_id,"tt0388629");
        // A season only the anime has: the regular series is not eligible.
        let late=search(&db,"One Piece",None,true,22,"One.Piece.S22E01",true,1).unwrap();
        assert_eq!(late[0].imdb_id,"tt0388629");
    }

    #[test]
    fn obscure_same_title_series_never_displaces_a_well_known_anime(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,
                episode_count INTEGER,max_episode INTEGER);
            INSERT INTO titles VALUES
                ('tt0434706','Monster','monster',2004,'series','',0,0,'tvSeries'),
                ('tt5569480','Monster','monster',2016,'series','',0,0,'tvSeries');
            INSERT INTO imdb_ratings VALUES('tt0434706',77500),('tt5569480',148);
            INSERT INTO anime_ids VALUES('tt0434706','anidb','1539');
            INSERT INTO anime_series_map VALUES('tt0434706','1539',0);
            INSERT INTO seasons VALUES('tt0434706',1),('tt5569480',1);")
            .unwrap();
        // The 148-vote drama has under a quarter of the anime's votes, so a
        // season in the title does not make it the preferred series.
        let hits=search(&db,"Monster",None,true,1,"Monster.S01E50",true,1).unwrap();
        assert_eq!(hits[0].imdb_id,"tt0434706");
    }

    #[test]
    fn bleach_s01_uses_canonical_title_not_shortened_sequel_aka(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            INSERT INTO titles VALUES
                ('tt0434665','Bleach','bleach',2004,'series','',0,0,'tvSeries'),
                ('tt14986406','BLEACH 千年血戦篇',
                    'bleach',2022,'series','',0,0,'tvSeries'),
                ('tt14986406','Bleach: Thousand-Year Blood War',
                    'bleachthousandyearbloodwar',2022,'series','US',0,17,'tvSeries'),
                ('tt14986406','Bleach','bleach',2022,'series','US',0,42,'tvSeries');
            INSERT INTO imdb_ratings VALUES('tt0434665',90000),('tt14986406',120000);
            INSERT INTO seasons VALUES('tt0434665',16),('tt14986406',4);")
            .unwrap();
        // IMDb's sequel has more votes, but 'Bleach' is only an abbreviated
        // AKA of the sequel and is the main title of the 2004 series.
        for release in ["bleach.s1","Bleach.S01","Bleach.S01E01"] {
            let hits=search(&db,"Bleach",None,true,1,release,
                release.contains('E'),1).unwrap();
            assert_eq!(hits[0].imdb_id,"tt0434665","release: {release}");
        }
        // A full sequel title still resolves to the sequel.
        let sequel=search(&db,"Bleach Thousand Year Blood War",None,true,1,
            "Bleach.Thousand.Year.Blood.War.S01",false,1).unwrap();
        assert_eq!(sequel[0].imdb_id,"tt14986406");
        // Title fit ALWAYS precedes year: a full canonical title wins over
        // the sequel's abbreviated AKA even with 2022 explicitly supplied.
        let year=search(&db,"Bleach",Some(2022),true,1,
            "Bleach.2022.S01",false,1).unwrap();
        assert_eq!(year[0].imdb_id,"tt0434665");
        // The full Japanese title contains additional significant Unicode
        // words and must NOT normalize into an exact plain "bleach" title.
        let original_japanese=search(&db,"BLEACH 千年血戦篇",None,true,1,
            "BLEACH 千年血戦篇.S01",false,1).unwrap();
        assert_eq!(original_japanese[0].imdb_id,"tt14986406");
        let japanese_with_year=search(&db,"BLEACH 千年血戦篇",Some(2022),
            true,1,"BLEACH 千年血戦篇.2022.S01",false,1).unwrap();
        assert_eq!(japanese_with_year[0].imdb_id,"tt14986406");
        assert_eq!(semantic_words("BLEACH 千年血戦篇"),
            vec!["bleach","千年血戦篇"]);
        assert!(semantic_extension(&semantic_words("Bleach"),
            &semantic_words("BLEACH 千年血戦篇")).is_some());
        // The older series still survives the 1-season import tolerance;
        // the newer series must not be selected for the older show's S17.
        let season=search(&db,"Bleach",None,true,17,
            "Bleach.S17E01",true,1).unwrap();
        assert_eq!(season[0].imdb_id,"tt0434665");
    }

    #[test]
    fn equal_primary_titles_still_choose_imdb_votes(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt1984','Dune','dune',1984,'movie','',0,0,'movie'),
                ('tt2021','Dune','dune',2021,'movie','',0,0,'movie');
            INSERT INTO imdb_ratings VALUES('tt1984',2000),('tt2021',200000);")
            .unwrap();
        let hits=search(&db,"Dune",None,false,0,
            "Dune.1080p",false,1).unwrap();
        assert_eq!(hits[0].imdb_id,"tt2021",
            "popularity must win when both candidates share the full title");
        let with_year=search(&db,"Dune",Some(1984),false,0,
            "Dune.1984.1080p",false,1).unwrap();
        assert_eq!(with_year[0].imdb_id,"tt1984",
            "year distance is used only AFTER equal full-title relevance");
    }
    #[test] fn normalization(){assert_eq!(clean_title("Pokémon and Ægir"),"pokemonaegir");}
    #[test] fn short_titles_require_exact_match_instead_of_broad_tantivy_prefix(){
        let db=Connection::open_in_memory().unwrap();
        db.create_scalar_function("reverse",1,
            rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
                |rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx|{let s:String=ctx.get(0)?;Ok(s.chars().rev().collect::<String>())}).unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            INSERT INTO titles VALUES('tt0000001','Up','up',2009,'movie','',1,0,'movie');
            INSERT INTO titles VALUES('tt0000002','Upgrade','upgrade',2018,'movie','',1,0,'movie');
            INSERT INTO titles VALUES('tt0000003','The 100','the100',2014,'series','',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt0000003',7);").unwrap();
        let up=search(&db,"Up",Some(2009),false,0,"Up.2009",false,5).unwrap();
        assert_eq!(up.len(),1);
        assert_eq!(up[0].imdb_id,"tt0000001");
        let partial=search(&db,"Th",None,true,1,"The100.s01",false,5).unwrap();
        assert!(partial.is_empty(),"broken short title must not trigger broad prefix matching");
        let full=search(&db,"The100",None,true,1,"The100.s01",false,5).unwrap();
        assert_eq!(full[0].imdb_id,"tt0000003");
    }
    #[test]
    fn lego_masters_au_country_alias_beats_unqualified_us_title(){
        // Real IMDb identity names: the Australian 2019 series uses the
        // long-form "Lego Masters Australia", while releases write "AU".
        // The US 2020 series is simply called "Lego Masters" and may have
        // more IMDb votes. An explicit country-qualified full alias must
        // not lose to the shorter unqualified prefix.
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,
                clean_title TEXT,year INTEGER,category TEXT,region TEXT,
                original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt9615014','Lego Masters','legomasters',2020,'series','',1,0,'tvSeries'),
                ('tt10285320','Lego Masters Australia','legomastersaustralia',2019,'series','',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt9615014',5),('tt10285320',8);
            INSERT INTO imdb_ratings VALUES('tt9615014',1000000),('tt10285320',1);")
            .unwrap();
        for release in [
            "LEGO Masters AU S03E09 HDTV x264-FQM",
            "Lego.Masters.Australia.S03E09.HDTV.x264-FQM",
        ]{
            let parsed=matchlab_parser::parse_title(release,false).unwrap();
            assert_eq!(parsed["seasons"],serde_json::json!([3]),"{parsed:?}");
            assert_eq!(parsed["episodes"],serde_json::json!([9]),"{parsed:?}");
            let title=parsed["title"].as_str().unwrap();
            let hits=search(&db,title,None,true,3,release,true,5).unwrap();
            assert_eq!(hits.first().map(|hit|hit.imdb_id.as_str()),
                Some("tt10285320"),
                "AU qualifier must select the matching complete IMDb title: {release}; parsed={title}; hits={hits:?}");
        }
        // The country marker is a useful identity signal, not an excuse
        // to discard the shorter US work when no qualifier was supplied.
        let unqualified=search(&db,"LEGO Masters",None,true,3,
            "LEGO Masters S03E09 HDTV x264-FQM",true,5).unwrap();
        assert_eq!(unqualified.first().map(|hit|hit.imdb_id.as_str()),
            Some("tt9615014"));
    }
    #[test] fn country_specific_series_beats_generic_alias() {
        let db=Connection::open_in_memory().unwrap();
        db.create_scalar_function("reverse",1,
            rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC|rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx|{let s:String=ctx.get(0)?;Ok(s.chars().rev().collect::<String>())}).unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,clean_title TEXT);
            INSERT INTO titles VALUES('tt100','The Voice US','thevoiceus',2011,'series','US',1,0,'tvSeries');
            INSERT INTO titles VALUES('tt200','The Voice','thevoice',2010,'series','US',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt100',10);
            INSERT INTO seasons VALUES('tt200',10);").unwrap();
        let found=search(&db,"The Voice US",None,true,3,"The.Voice.US.S03E02.1080p",true,10).unwrap();
        assert_eq!(found[0].imdb_id,"tt100");
    }
    #[test]
    fn original_release_longest_complete_title_beats_truncated_parser_title(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO titles VALUES
                ('tt0434706','Monster','monster',2004,'series','JP',1,0,'tvSeries'),
                ('tt13207736','Monster: The Ed Gein Story',
                    'monstertheedgeinstory',2025,'series','US',0,7,'tvSeries');
            INSERT INTO seasons VALUES ('tt0434706',1),('tt13207736',3);
            INSERT INTO imdb_ratings VALUES('tt0434706',200000),
                ('tt13207736',10);").unwrap();

        for (raw,year) in [
            ("Monster.the.ed.gein.story.s1.e1",None),
            ("Monster.the.ed.gein.story.2025.s1.e1",Some(2025)),
            ("Monster.The.Ed.Gein.Story.S01E01.1080p.WEB-DL",None),
            // The source omits "Story": this must still outrank "Monster"
            // because 4 complete title words match before the episode.
            ("Monster.the.ed.gein.s1.e1",None),
            ("Monster.the.ed.gein.2025.s1.e1",Some(2025)),
            ("Monster.The.Ed.Gein.S01E01.1080p.WEB-DL",None),
        ] {
            let parsed=matchlab_parser::parse_title(raw,false).unwrap();
            let parser_title=parsed["title"].as_str().unwrap();
            // The native extras handler recognizes "Ed" as anime ED,
            // but full raw-title evidence must still make the right title win.
            let hits=search(&db,parser_title,year,true,1,raw,true,5).unwrap();
            assert_eq!(hits[0].imdb_id,"tt13207736",
                "raw={raw:?} parsed={parser_title:?} hits={hits:?}");
        }

        // A complete shorter title ending at the same word boundary wins
        // against a title that has further unmatched words. Both still
        // outrank the unrelated bare "Monster" show.
        db.execute("INSERT INTO titles VALUES
            ('ttshort','Monster: The Ed Gein','monstertheedgein',2025,
             'series','US',0,0,'tvSeries')",[]).unwrap();
        db.execute("INSERT INTO seasons VALUES('ttshort',3)",[]).unwrap();
        db.execute("INSERT INTO imdb_ratings VALUES('ttshort',1)",[]).unwrap();
        let shorter=search(&db,"Monster the",None,true,1,
            "Monster.the.ed.gein.s1.e1",true,5).unwrap();
        assert_eq!(shorter[0].imdb_id,"ttshort",
            "a complete full-length prefix must beat an equally long partial IMDb name");

        // No complete matching title, no upgrade to a generic anime title.
        let wrong=search(&db,"Monster The Jeffrey Dahmer Story",None,true,1,
            "Monster.the.jeffrey.dahmer.story.s01.e01",true,10).unwrap();
        assert!(wrong.is_empty());

        // A word fragment is not a full title. "storyline" must not
        // authenticate "Monster The Ed Gein Story".
        let fragment=search(&db,"Monster the",None,true,1,
            "Monster.the.ed.gein.storyline.s1.e1",true,10).unwrap();
        assert!(!fragment.iter().any(|m|m.imdb_id=="tt13207736"));

        // Longer matching title wins despite a lower rating, unlike
        // works with identical full titles where region/votes decide.
        let source="Monster.the.ed.gein.story.s1.e1";
        let parsed=matchlab_parser::parse_title(source,false).unwrap();
        let chosen=search(&db,parsed["title"].as_str().unwrap(),None,true,1,
            source,true,1).unwrap();
        assert_eq!(chosen[0].imdb_id,"tt13207736");
    }

    #[test]
    fn original_release_partial_title_prefix_requires_real_word_boundary_and_coverage(){
        let row=Aka{imdb_id:"tt1".into(),title:"Monster: The Ed Gein Story".into(),
            clean:"monstertheedgeinstory".into(),year:2025,category:"series".into(),
            region:None,ordering:0,media_type:"tvSeries".into(),words:Default::default()};
        let parsed=semantic_words("Monster the");
        for original in [
            "Monster.the.ed.gein.s1.e1",
            "Monster.the.ed.gein.2025.s1.e1",
            "Monster.the.ed.gein.1080p.WEB-DL",
        ] {
            let keys=longer_release_title_prefixes("Monster the",original);
            assert_eq!(keys.last().map(String::as_str),Some("monstertheedgein"));
            let fit=title_in_original_release_fit(
                &semantic_words(original),&parsed,parsed.len()+keys.len(),&row)
                .expect("valid 4-word prefix of the longer IMDb title");
            assert_eq!(fit.tier,0);
            assert!(has_longer_title_evidence_in_release("Monster the",original,&row.title));
        }
        let fragment="Monster.the.ed.gein.storyline.s1.e1";
        let keys=longer_release_title_prefixes("Monster the",fragment);
        assert!(title_in_original_release_fit(&semantic_words(fragment),
            &parsed,parsed.len()+keys.len(),&row).is_none(),
            "an unrelated word after the prefix must not be ignored");

        let weak=Aka{title:"Monster the Ed Gein Story of Eighty Other Things".into(),
            ..row.clone()};
        let raw="Monster.the.ed.gein.s1.e1";
        let keys=longer_release_title_prefixes("Monster the",raw);
        assert!(title_in_original_release_fit(&semantic_words(raw),&parsed,
            parsed.len()+keys.len(),&weak).is_none(),
            "less than 50% or more than 16 unmatched characters is not a safe partial match");
        assert!(!has_longer_title_evidence_in_release(
            "Monster","Monster.S01E01",&row.title));
    }

    #[test]
    fn source_suffix_words_use_same_partial_title_coverage_as_source_prefix(){
        let candidate=Aka{
            imdb_id:"ttlong".into(),title:"Monster: The Ed Gein Story".into(),
            clean:"monstertheedgeinstory".into(),year:2025,
            category:"series".into(),region:Some("US".into()),
            ordering:0,media_type:"tvSeries".into(),words:Default::default()
        };
        for (raw,complete) in [
            ("Scene.Monster.the.Ed.Gein.S01E01",false),
            ("Scene.Monster.the.Ed.Gein.2025.S01E01",false),
            ("Scene.Monster.the.Ed.Gein.1080p.WEB-DL",false),
            ("Scene.Monster.the.Ed.Gein.Story.S01E01",true),
        ]{
            let content=semantic_release_content_words(raw,&[]);
            let fit=title_suffix_in_original_release_fit(&content,&candidate)
                .unwrap_or_else(||panic!("expected valid suffix in {raw}"));
            assert_eq!(fit.tier,0);
            assert_eq!(fit.edge,1,
                "suffix location is the edge tie-breaker; completeness is unmatched_bp");
            assert_eq!(fit.unmatched_bp==0,complete);
            let keys=longer_release_title_suffix_keys(raw,&[]);
            assert!(keys.iter().any(|key|key.starts_with("monstertheedgein")),
                "{keys:?}");
            assert!(has_longer_title_evidence_in_release(
                "Scene Monster the",raw,&candidate.title));
        }
        for raw in [
            "Scene.Monster.the.Ed.Gein.Storyline.S01E01",
            "Scene.Monster.the.Ed.Gein.Story.Extra.S01E01",
            "Scene.Monster.the.Jeffrey.Dahmer.Story.S01E01",
            "Scene.Monster.the.Ed.Gein.OtherTitle.S01E01",
        ] {
            assert!(title_suffix_in_original_release_fit(
                &semantic_release_content_words(raw,&[]),&candidate).is_none(),
                "unmatched source words may not be ignored: {raw}");
        }
        let too_long=Aka{title:"Monster The Ed Gein Story Of Many Entirely Different Episodes".into(),
            ..candidate.clone()};
        assert!(title_suffix_in_original_release_fit(
            &semantic_release_content_words("Scene.Monster.the.Ed.Gein.S01E01",&[]),
            &too_long).is_none(),
            "require >=50% coverage and <=16 unmatched characters");
        assert!(longer_release_title_suffix_keys("Scene.Monster.S01E01",&[]).is_empty(),
            "an isolated generic title cannot justify new suffix discovery");
        assert!(!has_longer_title_evidence_in_release(
            "Scene Monster","Scene.Monster.S01E01",&candidate.title));
        assert!(longer_release_title_suffix_keys(
            "Scene.BLEACH.千年血戦篇.S01E01",&[]).contains(&"bleach".to_string()),
            "Unicode title words remain visible despite ASCII Tantivy keys");
    }

    #[test]
    fn suffix_recovery_keeps_non_latin_title_words_in_relevance(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO titles VALUES
                ('ttbleach','Bleach','bleach',2004,'series','US',1,0,'tvSeries'),
                ('ttjapan','BLEACH 千年血戦篇','bleach',2022,'series','JP',1,0,'tvSeries');
            INSERT INTO seasons VALUES('ttbleach',16),('ttjapan',4);
            INSERT INTO imdb_ratings VALUES('ttbleach',500000),('ttjapan',10);")
            .unwrap();
        let raw="Scene.BLEACH.千年血戦篇.S01E01";
        let hits=search(&db,"Scene BLEACH",None,true,1,raw,true,3).unwrap();
        assert_eq!(hits[0].imdb_id,"ttjapan",
            "the Japanese title makes the whole suffix specific: {hits:?}");
    }

    #[test]
    fn longest_suffix_in_original_release_beats_shorter_title_and_anime(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO titles VALUES
                ('tt2004','Monster','monster',2004,'series','JP',1,0,'tvSeries'),
                ('tt2025','Monster: The Ed Gein Story','monstertheedgeinstory',
                    2025,'series','US',0,7,'tvSeries'),
                ('ttshort','Monster The Ed Gein','monstertheedgein',
                    2025,'series','US',0,0,'tvSeries');
            INSERT INTO seasons VALUES('tt2004',1),('tt2025',3),('ttshort',3);
            INSERT INTO imdb_ratings VALUES('tt2004',500000),('tt2025',10),
                ('ttshort',1);")
            .unwrap();

        for raw in [
            "Scene.Monster.the.Ed.Gein.Story.S01E01",
            "Scene.Monster.the.Ed.Gein.Story.2025.S01E01",
        ]{
            let hits=search(&db,"Scene Monster the",None,true,1,raw,true,5).unwrap();
            assert_eq!(hits[0].imdb_id,"tt2025",
                "longest complete title in source suffix: {raw}: {hits:?}");
        }
        for raw in [
            "Scene.Monster.the.Ed.Gein.S01E01",
            "Scene.Monster.the.Ed.Gein.2025.S01E01",
            "Scene.Monster.the.Ed.Gein.1080p.WEB-DL",
        ]{
            let hits=search(&db,"Scene Monster the",None,true,1,raw,true,5).unwrap();
            assert_eq!(hits[0].imdb_id,"ttshort",
                "equal matched length: full title before partial: {raw}: {hits:?}");
        }
        // The original long candidate still matches when the full shorter
        // title isn't indexed, even when a more popular Monster exists.
        db.execute("DELETE FROM titles WHERE imdb_id='ttshort'",[]).unwrap();
        let hits=search(&db,"Scene Monster the",None,true,1,
            "Scene.Monster.the.Ed.Gein.S01E01",true,5).unwrap();
        assert_eq!(hits[0].imdb_id,"tt2025");

        // An exact full title is stronger than a shorter exact suffix:
        // rank by the length actually matched, not whether the word span
        // was recovered using the new suffix path.
        db.execute_batch("INSERT INTO titles VALUES
            ('ttoffice','The Office US','theofficeus',2005,'series','US',1,0,'tvSeries'),
            ('ttshortoffice','Office US','officeus',2010,'series','US',0,0,'tvSeries');
            INSERT INTO seasons VALUES('ttoffice',9),('ttshortoffice',9);
            INSERT INTO imdb_ratings VALUES('ttoffice',1),('ttshortoffice',900000);")
            .unwrap();
        let office=search(&db,"The Office US",None,true,1,
            "The.Office.US.S01E01",true,5).unwrap();
        assert_eq!(office[0].imdb_id,"ttoffice",
            "suffix discovery must not hijack a longer exact original title");
        let not_a_word=search(&db,"Scene Monster the",None,true,1,
            "Scene.Monster.the.Ed.Gein.Storyline.S01E01",true,5).unwrap();
        assert!(!not_a_word.iter().any(|m|m.imdb_id=="tt2025"),
            "a source word 'Storyline' cannot match a title word 'Story'");
    }

    #[test]
    fn original_torrent_is_suffix_of_longer_imdb_title_even_when_prefix_was_found(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO titles VALUES
                ('ttgein','Monster: The Ed Gein Story','monstertheedgeinstory',
                    2025,'series','US',0,9,'tvSeries'),
                ('ttshort','The Ed','theed',2025,'series','US',1,0,'tvSeries'),
                ('ttdahmer','Monster: The Jeffrey Dahmer Story',
                    'monsterthejeffreydahmerstory',2022,'series','US',0,1,'tvSeries');
            INSERT INTO seasons VALUES('ttgein',3),('ttshort',1),('ttdahmer',3);
            INSERT INTO imdb_ratings VALUES('ttgein',1),('ttshort',200000),
                ('ttdahmer',1000000);")
            .unwrap();
        for (raw,year) in [
            ("The.ed.gein.story.s01e01",None),
            ("The.ed.gein.story.2025.s01e01",Some(2025)),
            ("The.Ed.Gein.Story.S01E01.1080p.WEB-DL",None),
            ("Ed.Gein.Story.S01E01",None),
        ]{
            let parsed=matchlab_parser::parse_title(raw,false).unwrap();
            let parsed_title=parsed["title"].as_str().unwrap();
            let hits=search(&db,parsed_title,year,true,1,raw,true,5).unwrap();
            assert!(!hits.is_empty(),"no candidates: {raw}, parsed={parsed_title}");
            assert_eq!(hits[0].imdb_id,"ttgein",
                "longer IMDb-title suffix outranks shorter prefix and votes: {raw}, parser={parsed_title}: {hits:?}");
        }
        // The critical regression: an ALREADY FOUND exact/short prefix
        // must not prevent discovering the longer reversed-title suffix.
        // Verify both identities survive initial retrieval and are ranked
        // together rather than stopping on the first nonempty stage.
        let jointly_ranked=search(&db,"The Ed",None,true,1,
            "The.ed.gein.story.s01e01",true,10).unwrap();
        assert_eq!(jointly_ranked[0].imdb_id,"ttgein",
            "long reverse-title suffix must outrank an already found exact prefix");
        assert!(jointly_ranked.iter().any(|item|item.imdb_id=="ttshort"),
            "both prefix and suffix IMDb IDs must be gathered before ranking");
        // A complete matching IMDb title is stronger when the matched
        // source-word count ties a suffix of another IMDb identity.
        db.execute("INSERT INTO titles VALUES
            ('ttfull','The Ed Gein Story','theedgeinstory',2025,'series','US',1,0,'tvSeries')",
            []).unwrap();
        db.execute("INSERT INTO seasons VALUES('ttfull',1)",[]).unwrap();
        let full=search(&db,"The Ed Gein Story",None,true,1,
            "The.Ed.Gein.Story.S01E01",true,5).unwrap();
        assert_eq!(full[0].imdb_id,"ttfull",
            "complete exact title outranks a title missing its first word");

        for raw in [
            "The.Ed.Gein.Storyline.S01E01",
            "The.Ed.Gein.Other.S01E01",
            "Gein.Story.S01E01",
            "The.Ed.Gein.Story.Extra.S01E01",
        ]{
            let parsed=matchlab_parser::parse_title(raw,false).unwrap();
            let parsed_title=parsed["title"].as_str().unwrap();
            let hits=search(&db,parsed_title,None,true,1,raw,true,10).unwrap();
            assert!(!hits.iter().any(|h|h.imdb_id=="ttgein"),
                "full word, source coverage and metadata boundary must hold: {raw}: {hits:?}");
        }
    }

    #[test]
    fn imdb_title_suffix_has_same_coverage_guards_as_prefix(){
        let candidate=Aka{
            imdb_id:"ttgein".into(),title:"Monster: The Ed Gein Story".into(),
            clean:"monstertheedgeinstory".into(),year:2025,
            category:"series".into(),region:Some("US".into()),
            ordering:0,media_type:"tvSeries".into(),words:Default::default()
        };
        for raw in ["The.Ed.Gein.Story.S01E01",
                    "The.Ed.Gein.Story.2025.S01E01",
                    "The.Ed.Gein.Story.1080p.WEB-DL"]{
            let content=semantic_release_content_words(raw,&[]);
            let fit=release_is_imdb_title_suffix_fit(&content,&candidate)
                .expect("full source title is an IMDb title suffix");
            assert_eq!(fit.tier,0);
            assert_eq!(fit.edge,1);
            assert!(fit.longest_first<0);
            assert!(has_longer_title_evidence_in_release("The",raw,&candidate.title));
        }
        for raw in ["The.Ed.Gein.Storyline.S01E01",
                    "Gein.Story.S01E01",
                    "Scene.The.Ed.Gein.Story.S01E01",
                    "The.Ed.Gein.Story.Extras.S01E01"]{
            assert!(release_is_imdb_title_suffix_fit(
                &semantic_release_content_words(raw,&[]),&candidate).is_none(),
                "a random substring, weak suffix or unmatched word is invalid: {raw}");
        }
    }

    #[test]
    fn monster_dahmer_release_never_becomes_monster_2004_anime(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
                year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anidb_titles(anidb_id TEXT,clean_title TEXT);
            INSERT INTO titles VALUES('tt0434706','Monster','monster',2004,
                'series','JP',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt0434706',1);
            INSERT INTO anidb_titles VALUES('100','monster');
            INSERT INTO anime_series_map VALUES('tt0434706','100','100',0);").unwrap();
        let wrong=search(&db,"Monster The Jeffrey Dahmer Story",None,true,1,
            "monster.the.jeffrey.dahmer.story.s01.e01",true,10).unwrap();
        assert!(wrong.is_empty(),
            "an unrelated long live-action title must not return the 2004 Monster anime");
        let exact=search(&db,"Monster",None,true,1,"Monster.S01E01",true,10)
            .unwrap();
        assert_eq!(exact.len(),1);
        assert_eq!(exact[0].imdb_id,"tt0434706",
            "the exact anime title should still match normally");
    }
    #[test]
    fn lexical_alignment_ranks_whole_word_prefix_over_equal_suffix(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt1111111','Alpha Beta','alphabeta',2021,'movie','US',1,0,'movie'),
                ('tt2222222','Beta Gamma','betagamma',2021,'movie','US',1,0,'movie');
            INSERT INTO imdb_ratings VALUES('tt1111111',1),('tt2222222',90000);")
            .unwrap();
        let found=search(&db,"Alpha Beta Gamma",None,false,0,
            "Alpha.Beta.Gamma.2021.WEB-DL",false,10).unwrap();
        assert_eq!(found.len(),2);
        assert_eq!(found[0].imdb_id,"tt1111111",
            "equal-coverage whole-word prefix must beat suffix, not popularity");
    }
    #[test]
    fn a_year_inside_the_parsed_title_is_not_its_end(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            INSERT INTO titles VALUES
                ('tt0000001','Space','space',1985,'series','US',1,0,'tvSeries'),
                ('tt0000002','Space: 1999','space1999',1975,'series','US',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt0000001',2),('tt0000002',2);
            INSERT INTO imdb_ratings VALUES('tt0000001',90000),('tt0000002',10);").unwrap();
        let first=|title:&str|search(&db,title,None,true,1,"Space.1999.S01E01.1080p",true,10).unwrap()[0].imdb_id.clone();
        assert_eq!(first("Space 1999"),"tt0000002");
    }
    #[test]
    fn title_number_mistaken_for_parser_suffix_is_preserved(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            INSERT INTO titles VALUES
                ('tt0000123','Televisionseries1','televisionseries1',2020,
                 'series','US',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt0000123',10);").unwrap();
        for title in ["Televisionseries","Television"] {
            let hits=search(&db,title,None,true,1,
                "Televisionseries1.S01E02.1080p.WEB-DL",true,10).unwrap();
            assert_eq!(hits[0].imdb_id,"tt0000123","parser title: {title}");
        }
    }
    #[test]
    fn suffix_of_release_title_is_discovered_without_reverse_fallback(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt1111111','Beyond Dune','beyonddune',2021,'movie','US',1,0,'movie'),
                ('tt2222222','Mystery','mystery',2021,'movie','US',1,0,'movie');")
            .unwrap();
        let found=search(&db,"Mystery Beyond Dune",None,false,0,
            "Mystery.Beyond.Dune.2021.1080p",false,10).unwrap();
        assert_eq!(found.len(),1);
        assert_eq!(found[0].imdb_id,"tt1111111");
    }
    #[test]
    fn word_fragments_and_short_generic_titles_are_not_identity(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,
            year INTEGER,category TEXT,region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE imdb_ratings(imdb_id TEXT,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);
            INSERT INTO titles VALUES
                ('tt1111111','Dune','dune',2021,'movie','US',1,0,'movie'),
                ('tt2222222','Monster','monster',2004,'movie','US',1,0,'movie');")
            .unwrap();
        assert!(search(&db,"Duneland",None,false,0,"Duneland.2026",false,10)
            .unwrap().is_empty(),"a substring of a word cannot be an alias");
        assert!(search(&db,"Monster The Jeffrey Dahmer Story",None,false,0,
            "Monster.The.Jeffrey.Dahmer.Story",false,10).unwrap().is_empty(),
            "a short generic prefix cannot override an unrelated longer title");
    }

    #[test] fn imdb_exact_year_and_series_cap() {
        let db=Connection::open_in_memory().unwrap();
        db.create_scalar_function("reverse",1,
            rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC|rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |ctx|{let s:String=ctx.get(0)?;Ok(s.chars().rev().collect::<String>())}).unwrap();
        db.execute_batch("CREATE TABLE titles(
            imdb_id TEXT,title TEXT,clean_title TEXT,year INTEGER,category TEXT,
            region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,clean_title TEXT);
            INSERT INTO titles VALUES('tt1','Dune','dune',1984,'movie','US',1,0,'movie');
            INSERT INTO titles VALUES('tt2','Dune','dune',2021,'movie','US',1,0,'movie');
            INSERT INTO titles VALUES('tt3','Breaking Bad','breakingbad',2008,'series','US',1,0,'tvSeries');
            INSERT INTO seasons VALUES('tt3',5);").unwrap();
        let movies=search(&db,"Dune",Some(2021),false,0,"Dune.2021.1080p",false,20).unwrap();
        assert_eq!(movies[0].imdb_id,"tt2");
        let no_year=search(&db,"Dune",None,false,0,"Dune.1080p",false,20).unwrap();
        assert!(!no_year.is_empty(),"equally plausible titles must still return a candidate");
        assert_eq!(no_year[0].imdb_id,"tt1","stable ranking chooses the earlier title without a release year");

        let series=search(&db,"Breaking Bad",None,true,4,"Breaking.Bad.S04E02",true,20).unwrap();
        assert_eq!(series[0].imdb_id,"tt3");
        let rejected=search(&db,"Breaking Bad",None,true,9,"Breaking.Bad.S09E02",true,20).unwrap();
        assert!(rejected.is_empty());
    }
}

#[cfg(test)]
mod batch_eligibility_tests {
    use super::*;

    #[test]
    fn batched_season_gating_matches_individual_sql_across_chunk_boundaries(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE seasons(imdb_id TEXT,max_season INTEGER);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,
                trakt_season INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_season INTEGER);")
            .unwrap();
        let mut rows=Vec::new();
        for index in 0..310 {
            let id=format!("tt{index:07}");
            let max_season=if index%3==0{8}else{4};
            db.execute("INSERT INTO seasons VALUES (?1,?2)",
                params![&id,max_season]).unwrap();
            if index%7==0 {
                let anidb=format!("a{index}");
                db.execute("INSERT INTO anime_series_map VALUES(?1,?2,0)",
                    params![&id,&anidb]).unwrap();
                db.execute("INSERT INTO episode_map VALUES(?1,8)",
                    [&anidb]).unwrap();
            }
            let row=Aka{imdb_id:id,title:"Example".into(),clean:"example".into(),
                year:2020,category:"series".into(),region:None,
                ordering:0,media_type:"tvSeries".into(),words:Default::default()};
            rows.push(row.clone());
            // Multiple IMDb AKA rows must not cause duplicate eligibility SQL.
            if index%4==0 {rows.push(row);}
        }
        let expected=rows.iter()
            .filter(|row|eligible(&db,row,8).unwrap())
            .map(|row|row.imdb_id.clone()).collect::<Vec<_>>();
        let actual=filter_eligible(&db,rows,true,None,8).unwrap()
            .into_iter().map(|row|row.imdb_id).collect::<Vec<_>>();
        assert_eq!(actual,expected);
    }
}

#[cfg(test)]
mod shortlist_metadata_tests {
    use super::*;

    #[test]
    fn batched_ratings_and_anime_ids_match_scalar_enrichment_over_multiple_chunks(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE imdb_ratings(
                imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT,
                PRIMARY KEY(group_id,type,value));
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT);").unwrap();
        let mut ids=Vec::new();
        for n in 0..415 {
            let id=format!("tt{n:07}");
            ids.push(id.clone());
            if n%3==0 {
                db.execute("INSERT INTO imdb_ratings VALUES(?1,?2)",
                    params![&id,(n*137) as i64]).unwrap();
            }
            if n%4==0 {
                db.execute("INSERT INTO anime_ids VALUES(?1,'mal',?2)",
                    params![&id,format!("M{n}")]).unwrap();
            }
            if n%5==0 {
                db.execute("INSERT INTO anime_ids VALUES(?1,'anidb',?2)",
                    params![&id,format!("A{n:05}")]).unwrap();
                if n%25==0 {
                    db.execute("INSERT INTO anime_ids VALUES(?1,'anidb',?2)",
                        params![&id,format!("B{n:05}")]).unwrap();
                }
            }
            if n%7==0 {
                db.execute("INSERT INTO anime_series_map VALUES(?1,?2)",
                    params![&id,format!("fallback{n}")]).unwrap();
                if n%49==0 {
                    db.execute("INSERT INTO anime_series_map VALUES(?1,?2)",
                        params![&id,format!("other{n}")]).unwrap();
                }
            }
        }
        let batch=shortlist_metadata(&db,&ids).unwrap();
        assert_eq!(batch.len(),ids.len());
        for id in ids {
            let votes=db.query_row("SELECT num_votes FROM imdb_ratings WHERE imdb_id=?1",
                [&id],|r|r.get::<_,i64>(0)).optional().unwrap().unwrap_or(0);
            let mut expected=BTreeMap::new();
            let mut stmt=db.prepare("SELECT type,value FROM anime_ids WHERE group_id=?1")
                .unwrap();
            for row in stmt.query_map([&id],|r|
                Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).unwrap(){
                let (kind,value)=row.unwrap();
                expected.insert(kind,value);
            }
            if !expected.contains_key("anidb") {
                let mut stmt=db.prepare(
                    "SELECT DISTINCT anidb_id FROM anime_series_map WHERE imdb_id=?1")
                    .unwrap();
                let linked=stmt.query_map([&id],|r|r.get::<_,String>(0)).unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>().unwrap();
                if linked.len()==1 {
                    expected.insert("anidb".into(),linked[0].clone());
                }
            }
            assert_eq!(batch.get(&id),Some(&(votes,expected)),"{id}");
        }
    }

    /// A title the word filter accepts must never be skipped by its key.
    #[test]
    fn content_key_keeps_every_title_with_the_same_words(){
        for (release,title) in [("A B C","A B–and–C"),("A B and C","A B–and–C"),("Rock D'And X","Rock D'And X"),
            ("Kǿbe Show","Kǿbe Show"),("Best™ Show","Best™ Show"),("Rock an'd Roll","Rock an'd Roll"),
            ("Łódź Story","Łódź Story"),("Pokémon Ægir","Pokemon Ægir")]{
            assert_eq!(semantic_words(release),semantic_words(title));
            let key=clean_title(title);
            assert!(ascii_content_key(&semantic_words(release)).is_none_or(|content|
                crate::tantivy_search::may_share_content(key.as_bytes(),&content)),"{title}");
        }
        assert!(!crate::tantivy_search::may_share_content(b"dunelord",
            &ascii_content_key(&semantic_words("Dune Part")).unwrap()));
    }
    #[test]
    fn absent_ratings_table_preserves_zero_vote_fallback(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            INSERT INTO anime_ids VALUES
             ('tt0000001','anidb','11'),('tt0000002','anidb','12'),
             ('tt0000003','anidb','13'),('tt0000004','anidb','14'),
             ('tt0000005','anidb','15');").unwrap();
        let ids=(1..=5).map(|n|format!("tt{n:07}")).collect::<Vec<_>>();
        let batch=shortlist_metadata(&db,&ids).unwrap();
        assert!(batch.values().all(|(votes,ids)|*votes==0 && ids.contains_key("anidb")));
    }
}
