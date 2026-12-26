//! Ranked title candidates for free-text searches: GET or POST /search.
//! Unlike /match it may return several works, so callers can show them all.
use crate::{AppState, CachedQuery, imdb_matcher::clean_title, open_db, tantivy_search,
    title_normalization::{clean_words, is_non_latin_letter}};
use axum::{extract::{Query, State}, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

const DEFAULT_LIMIT:usize=5;
const MAX_LIMIT:usize=50;
/// "Up" or "It" would continue into thousands of unrelated titles.
const MIN_PREFIX_KEY:usize=4;
/// A complete title beats a longer one unless the longer is far better known.
const EXACT_WEIGHT:i64=10;
/// Longer titles this many times less known than the best hit are noise.
const PREFIX_CUTOFF:i64=1_000;

#[derive(Debug,Deserialize,Default)]
pub struct SearchRequest {
    #[serde(alias="q")]
    query:String,
    year:Option<i32>,
    /// "movie" or "series"; both when absent.
    #[serde(rename="type")]
    kind:Option<String>,
    limit:Option<usize>,
}

#[derive(Debug,Clone,Serialize)]
struct Hit {
    imdb_id:String,
    title:String,
    year:i32,
    #[serde(rename="type")]
    media_type:String,
    /// The IMDb or AniDB alias that matched the query.
    matched_title:String,
    exact:bool,
    #[serde(skip)]
    score:i64,
}

fn validate(request:&SearchRequest)->Result<usize,String>{
    let query=request.query.trim();
    if query.is_empty()||query.len()>512{
        return Err("query must contain 1–512 UTF-8 bytes".into());
    }
    if clean_title(query).is_empty(){
        return Err("query must contain a normalizable letter or digit".into());
    }
    if request.kind.as_deref().is_some_and(|kind|kind!="movie"&&kind!="series"){
        return Err("type must be movie or series".into());
    }
    let limit=request.limit.unwrap_or(DEFAULT_LIMIT);
    if limit==0||limit>MAX_LIMIT{
        return Err(format!("limit must be between 1 and {MAX_LIMIT}"));
    }
    Ok(limit)
}

/// "Dune 2021" -> ("Dune", 2021). The number may also belong to the title
/// ("Blade Runner 2049"), so the caller tries both readings.
fn trailing_year(query:&str)->Option<(&str,i32)>{
    let query=query.trim_end_matches([')',']',' ']);
    let split=query.len().checked_sub(4)?;
    let digits=query.get(split..)?;
    let title=query.get(..split)?;
    if !digits.bytes().all(|b|b.is_ascii_digit())
        ||title.chars().next_back().is_none_or(char::is_alphanumeric){return None;}
    let year=digits.parse().ok().filter(|year|(1880..=2100).contains(year))?;
    (!clean_title(title).is_empty()).then_some((title,year))
}

/// Some(true) when `alias` is the query, Some(false) when it continues the
/// query after a complete word: "Dune: Part Two", but never "Duneland".
fn covers(alias:&str,key:&str)->Option<bool>{
    let mut joined=String::new();
    let words=clean_words(alias);
    for (at,word) in words.iter().enumerate(){
        joined.push_str(word);
        if joined.len()>=key.len(){return (joined==key).then_some(at+1==words.len());}
    }
    None
}

fn foreign(title:&str)->bool{title.chars().any(is_non_latin_letter)}

fn collect(db:&rusqlite::Connection,query:&str,year:Option<i32>,kind:Option<&str>,
    hits:&mut HashMap<String,Hit>)->Result<(),String>{
    let key=clean_title(query);
    if key.is_empty(){return Ok(());}
    let mut keys=vec![key.clone()];
    // Searches often drop the leading article: "office", "dark knight".
    if !key.starts_with("the"){keys.push(format!("the{key}"));}
    for key in &keys{
        let prefix=key.len()>=MIN_PREFIX_KEY;
        for (row,matched) in tantivy_search::titles_for_search(db,key,prefix)?{
            let Some(whole)=covers(&matched,key) else{continue};
            // Keys drop other scripts, so "Spider-Man: Η επιστροφή" looks like "Spider-Man".
            let exact=whole&&(foreign(query)||!foreign(&matched));
            if row.media_type=="tvEpisode"||kind.is_some_and(|kind|kind!=row.category){continue;}
            // Releases and catalogues disagree by a year around New Year.
            let distance=year.map_or(0,|year|year.abs_diff(row.year));
            if distance>1{continue;}
            let votes:i64=db.query_row_cached(
                "SELECT num_votes FROM imdb_ratings WHERE imdb_id=?1",[&row.imdb_id],|r|r.get(0))
                .unwrap_or(0);
            let score=(votes+1)*if exact{EXACT_WEIGHT}else{1}/if distance==0{1}else{EXACT_WEIGHT};
            let hit=Hit{imdb_id:row.imdb_id.clone(),title:row.title,year:row.year,
                media_type:row.media_type,matched_title:matched,exact,score};
            match hits.get(&row.imdb_id){
                Some(old) if old.score>=score=>{},
                _=>{hits.insert(row.imdb_id,hit);},
            }
        }
    }
    Ok(())
}

fn search(db:&rusqlite::Connection,query:&str,year:Option<i32>,kind:Option<&str>,limit:usize)
    ->Result<Vec<Hit>,String>{
    let mut hits=HashMap::new();
    collect(db,query,year,kind,&mut hits)?;
    if year.is_none() && let Some((title,year))=trailing_year(query){
        collect(db,title,Some(year),kind,&mut hits)?;
    }
    let mut hits:Vec<_>=hits.into_values().collect();
    hits.sort_by(|a,b|b.score.cmp(&a.score).then_with(||a.imdb_id.cmp(&b.imdb_id)));
    let floor=hits.first().map_or(0,|best|best.score/PREFIX_CUTOFF);
    hits.retain(|hit|hit.exact||hit.score>=floor);
    hits.truncate(limit);
    // The matched row may be a translated alias; show the main title.
    let ids:Vec<_>=hits.iter().map(|hit|hit.imdb_id.clone()).collect();
    for row in tantivy_search::titles_by_ids(db,&ids)?{
        if row.original && let Some(hit)=hits.iter_mut().find(|hit|hit.imdb_id==row.imdb_id){
            hit.title=row.title;
        }
    }
    Ok(hits)
}

/// A pasted release name has no title that starts with it, so read its title.
fn search_or_parse(db:&rusqlite::Connection,request:&SearchRequest,limit:usize)->Result<Vec<Hit>,String>{
    let kind=request.kind.as_deref();
    let hits=search(db,&request.query,request.year,kind,limit)?;
    if !hits.is_empty(){return Ok(hits);}
    let parsed=crate::parse_cached(&request.query)?;
    let Some(title)=parsed["title"].as_str().filter(|title|*title!=request.query)
        else{return Ok(hits)};
    let year=request.year.or_else(||parsed["year"].as_i64().and_then(|year|year.try_into().ok()));
    search(db,title,year,kind,limit)
}

async fn respond(state:AppState,request:SearchRequest)->(StatusCode,Json<Value>){
    if !crate::matching_available(&state){return crate::indexing_response();}
    let limit=match validate(&request){
        Ok(limit)=>limit,
        Err(error)=>return (StatusCode::BAD_REQUEST,Json(json!({"error":error}))),
    };
    let Ok(permit)=state.match_slots.clone().acquire_owned().await else{
        return (StatusCode::SERVICE_UNAVAILABLE,Json(json!({"error":"search is unavailable"})));
    };
    let result=tokio::task::spawn_blocking(move||{
        let _permit=permit;
        let db=open_db(&state.db).map_err(|e|e.to_string())?;
        search_or_parse(&db,&request,limit)
    }).await.map_err(|e|e.to_string()).and_then(|result|result);
    match result{
        Ok(results)=>(StatusCode::OK,Json(json!({"results":results}))),
        Err(error)=>(StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":error}))),
    }
}

pub async fn get_search(State(state):State<AppState>,Query(request):Query<SearchRequest>)
    ->(StatusCode,Json<Value>){respond(state,request).await}
pub async fn post_search(State(state):State<AppState>,Json(request):Json<SearchRequest>)
    ->(StatusCode,Json<Value>){respond(state,request).await}

#[cfg(test)]
mod tests{
    use super::*;
    use rusqlite::Connection;

    fn catalogue()->Connection{
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(
            imdb_id TEXT,title TEXT,clean_title TEXT,year INTEGER,category TEXT,
            region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(
            anidb_id TEXT,title TEXT,clean_title TEXT,title_type TEXT,language TEXT);
            CREATE TABLE anime_series_map(
            imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER);
            INSERT INTO anidb_titles VALUES('9541','Shingeki no Kyojin','shingekinokyojin','main','x-jat');
            INSERT INTO anime_series_map VALUES('tt0000007','9541','',1);").unwrap();
        for (id,title,year,kind,original,votes) in [
            ("tt0000001","Dune",2021,"movie",1,900_000),
            ("tt0000001","Dune: Η αρχή",2021,"movie",0,900_000),
            ("tt0000002","Dune",1984,"movie",1,190_000),
            ("tt0000003","Dune: Part Two",2024,"movie",1,600_000),
            ("tt0000004","Duneland",2010,"movie",1,2_000_000),
            ("tt0000005","Dune",2000,"tvMiniSeries",1,27_000),
            ("tt0000006","Dune",2021,"tvEpisode",1,5_000_000),
            ("tt0000007","Attack on Titan",2013,"tvSeries",1,600_000),
            ("tt0000008","Blade Runner 2049",2017,"movie",1,700_000),
            ("tt0000009","The Quiet Place",2018,"movie",1,1_000),
            ("tt0000010","Dune: Fan Cut",2022,"movie",1,3),
            ("tt0000011","Paper House",2017,"tvSeries",1,500_000),
            ("tt0000011","Money Heist",2017,"tvSeries",0,500_000),
            ("tt0000012","Money Heist: Κορέα",2022,"tvSeries",1,900_000),
        ]{
            let category=if kind.contains("Series"){"series"}else{"movie"};
            db.execute("INSERT INTO titles VALUES(?1,?2,?3,?4,?5,'',?6,0,?7)",
                rusqlite::params![id,title,clean_title(title),year,category,original,kind]).unwrap();
            db.execute("INSERT OR IGNORE INTO imdb_ratings VALUES(?1,?2)",
                rusqlite::params![id,votes]).unwrap();
        }
        db
    }

    #[test]
    fn ranks_complete_titles_before_longer_ones(){
        let db=catalogue();
        let ids=|query:&str,year,kind,limit|search(&db,query,year,kind,limit).unwrap()
            .into_iter().map(|hit|hit.imdb_id[7..].to_owned()).collect::<Vec<_>>().join(" ");
        // Complete titles by votes, then longer titles; no other word that
        // starts with "dune", no episode, and no unknown fan cut.
        assert_eq!(ids("dune",None,None,5),"01 02 03 05");
        assert_eq!(ids("dune",None,None,2),"01 02");
        assert_eq!(ids("dune",None,Some("series"),5),"05");
        // The year is read from the text only when it is not the title.
        assert_eq!(ids("Dune (1984)",None,None,5),"02");
        assert_eq!(ids("Dune",Some(1984),None,5),"02");
        assert_eq!(ids("Blade Runner 2049",None,None,5),"08");
        // AniDB and IMDb alternate titles, and a dropped article.
        assert_eq!(ids("shingeki.no.kyojin",None,None,5),"07");
        assert_eq!(ids("quiet place",None,None,5),"09");
        assert_eq!(ids("nothing here",None,None,5),"");
        // The Greek part makes that alias longer than the query.
        let heist=search(&db,"money heist",None,None,5).unwrap();
        assert_eq!(heist[0].title,"Paper House");
        assert_eq!(heist[0].matched_title,"Money Heist");
        assert!(heist[0].exact&& !heist[1].exact);
    }

    #[test]
    fn reads_a_trailing_year_only_after_a_title(){
        assert_eq!(trailing_year("Dune 2021"),Some(("Dune ",2021)));
        assert_eq!(trailing_year("Dune (2021)"),Some(("Dune (",2021)));
        for query in ["2012","Dune2021","Room 1408","Løve","日本2021",""]{
            assert_eq!(trailing_year(query),None,"{query}");
        }
    }

    #[test]
    fn reads_the_title_of_a_pasted_release(){
        let db=catalogue();
        let request=SearchRequest{query:"Dune.1984.1080p.BluRay.x264-GROUP".into(),..Default::default()};
        let hits=search_or_parse(&db,&request,5).unwrap();
        assert_eq!(hits.iter().map(|hit|hit.imdb_id.as_str()).collect::<Vec<_>>(),["tt0000002"]);
    }

    #[test]
    fn rejects_unusable_input(){
        let request=|json:&str|validate(&serde_json::from_str(json).unwrap());
        assert_eq!(request(r#"{"q":"Dune"}"#),Ok(5));
        for bad in [r#"{"query":" "}"#,r#"{"query":"---"}"#,r#"{"query":"Dune","type":"game"}"#,
            r#"{"query":"Dune","limit":0}"#,r#"{"query":"Dune","limit":51}"#]{
            assert!(request(bad).is_err(),"{bad}");
        }
    }
}
