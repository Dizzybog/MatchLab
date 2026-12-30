//! Optional TMDB lookups. The title search is for a release the local metadata
//! does not know: TMDB only names an IMDb ID, the ordinary matching rules still
//! decide. The episode dates place a release that has a date and no episode.
use crate::{imdb_matcher::{clean_title,strict_year_matches},metadata_import::valid_imdb_id,query_cache::QueryCache};
use serde_json::Value;
use std::{sync::{Mutex,OnceLock},time::{Duration,Instant}};

const BASE:&str="https://api.themoviedb.org/3";
/// How long TMDB is left alone after a failure, so an outage or a rate limit
/// cannot hold up every match slot.
const PAUSE:Duration=Duration::from_secs(60);
/// Requests a second for the whole server. TMDB allows about 40.
const DEFAULT_RATE_LIMIT:u32=8;
/// Results whose translated titles are read when no main title is equal.
const MAX_DETAILS:usize=5;
static TOKEN:OnceLock<String>=OnceLock::new();
static RATE_LIMIT:OnceLock<u32>=OnceLock::new();

pub fn configure(token:Option<String>,rate_limit:Option<&str>)->Result<(),String>{
    let _=RATE_LIMIT.set(parse_rate_limit(rate_limit)?);
    if let Some(token)=token.map(|raw|raw.trim().to_owned()).filter(|raw|!raw.is_empty()){
        let _=TOKEN.set(token);
    }
    Ok(())
}
fn parse_rate_limit(raw:Option<&str>)->Result<u32,String>{
    match raw.map(str::trim).filter(|raw|!raw.is_empty()){
        None=>Ok(DEFAULT_RATE_LIMIT),
        Some(raw)=>raw.parse().ok().filter(|limit|(1..=40).contains(limit))
            .ok_or_else(||"MATCHLAB_TMDB_RATE_LIMIT must be between 1 and 40".into()),
    }
}
pub fn enabled()->bool{TOKEN.get().is_some()}

/// The IMDb ID of the only film or series with exactly this title, or `None`
/// when TMDB is off, unreachable, unsure or does not know the title.
pub fn imdb_id(title:&str,year:Option<i32>,series:bool)->Option<String>{
    // shortcut: answers live in memory, store them on disk if restarts cost too many calls.
    static ANSWERS:OnceLock<QueryCache<Option<String>>>=OnceLock::new();
    let token=TOKEN.get()?;
    let year=year.filter(|_|!series);
    ANSWERS.get_or_init(||QueryCache::new(20_000,Duration::from_secs(7*24*3600)))
        .get_or_compute(format!("{series}:{year:?}:{}",title.to_lowercase()),
            ||unless_paused(||find(title,year,series,|path,query|get(token,path,query))),
            |_|true).ok().flatten()
}

/// Every dated episode of a series as (date, season, episode), or `None` when
/// TMDB is off. Empty when TMDB does not know the series.
pub fn airdates(imdb:&str)->Option<Result<Vec<(String,i64,i64)>,String>>{
    let token=TOKEN.get()?;
    Some(unless_paused(||episodes(imdb,|path,query|get(token,path,query))))
}

fn unless_paused<T>(ask:impl FnOnce()->Result<T,String>)->Result<T,String>{
    static PAUSED_UNTIL:Mutex<Option<Instant>>=Mutex::new(None);
    let paused=||PAUSED_UNTIL.lock().unwrap_or_else(|poison|poison.into_inner());
    if paused().is_some_and(|until|Instant::now()<until){return Err("TMDB is paused".into());}
    ask().inspect_err(|error|{
        *paused()=Some(Instant::now()+PAUSE);
        tracing::info!(%error,"TMDB request failed; paused for a minute");
    })
}

/// Puts the caller in line for the next free request time and returns it.
fn next_request(line:&Mutex<Option<Instant>>,now:Instant,limit:u32)->Instant{
    let mut last=line.lock().unwrap_or_else(|poison|poison.into_inner());
    let turn=last.map_or(now,|last|now.max(last+Duration::from_secs(1)/limit));
    *last=Some(turn);
    turn
}

fn get(token:&str,path:&str,query:&[(&str,&str)])->Result<Value,String>{
    static CLIENT:OnceLock<reqwest::blocking::Client>=OnceLock::new();
    let client=CLIENT.get_or_init(||reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10)).user_agent("MatchLab")
        .build().expect("valid TMDB client"));
    static LINE:Mutex<Option<Instant>>=Mutex::new(None);
    let now=Instant::now();
    let limit=RATE_LIMIT.get().copied().unwrap_or(DEFAULT_RATE_LIMIT);
    std::thread::sleep(next_request(&LINE,now,limit)-now);
    // The address holds the title, which does not belong in a log.
    let response=client.get(format!("{BASE}/{path}")).query(query).bearer_auth(token)
        .send().map_err(|e|e.without_url().to_string())?;
    match response.status().as_u16(){
        404=>return Ok(Value::Null),
        401=>return Err("MATCHLAB_TMDB_TOKEN was rejected; use the API Read Access Token".into()),
        _=>{}
    }
    let body=response.error_for_status().and_then(|ok|ok.text())
        .map_err(|e|e.without_url().to_string())?;
    serde_json::from_str(&body).map_err(|e|e.to_string())
}

fn episodes(imdb:&str,get:impl Fn(&str,&[(&str,&str)])->Result<Value,String>)
    ->Result<Vec<(String,i64,i64)>,String>{
    if !valid_imdb_id(imdb){return Ok(Vec::new());}
    let found=get(&format!("find/{imdb}"),&[("external_source","imdb_id")])?;
    let Some(id)=found["tv_results"][0]["id"].as_i64()else{return Ok(Vec::new())};
    let path=format!("tv/{id}");
    let series=get(&path,&[])?;
    // Season 0 holds specials, often on the same date as a real episode.
    let seasons=series["seasons"].as_array().into_iter().flatten()
        .filter_map(|season|season["season_number"].as_i64()).filter(|season|*season>0)
        .map(|season|format!("season/{season}")).collect::<Vec<_>>();
    let mut dated=Vec::new();
    // A daily show has large seasons, so ask for a few at a time.
    for some in seasons.chunks(5){
        let answer=get(&path,&[("append_to_response",&some.join(","))])?;
        for episode in some.iter().filter_map(|season|answer[season]["episodes"].as_array()).flatten(){
            if let (Some(date),Some(season),Some(number))=(episode["air_date"].as_str(),
                episode["season_number"].as_i64(),episode["episode_number"].as_i64())
                &&date.len()==10&&number>0{dated.push((date.to_owned(),season,number));}
        }
    }
    Ok(dated)
}

fn find(title:&str,year:Option<i32>,series:bool,
    get:impl Fn(&str,&[(&str,&str)])->Result<Value,String>,
)->Result<Option<String>,String>{
    let key=clean_title(title);
    if !key.chars().any(char::is_alphabetic){return Ok(None);}
    let same=|value:&Value|value.as_str().is_some_and(|name|clean_title(name)==key);
    let (kind,name,original)=if series{("tv","name","original_name")}
        else{("movie","title","original_title")};
    let year_text=year.map(|year|year.to_string());
    let mut query=vec![("query",title)];
    if let Some(year)=&year_text{query.push(("year",year));}
    let found=get(&format!("search/{kind}"),&query)?;
    // TMDB also lists a film under the years of its later releases.
    let results=found["results"].as_array().into_iter().flatten().filter(|work|
        year.is_none_or(|year|work["release_date"].as_str().and_then(|date|date.get(..4))
            .and_then(|date|date.parse().ok()).is_some_and(|date|strict_year_matches(year,date))))
        .collect::<Vec<_>>();
    let details=|work:&Value|match work["id"].as_i64(){
        Some(id)=>get(&format!("{kind}/{id}"),
            &[("append_to_response","external_ids,alternative_titles,translations")]),
        None=>Ok(Value::Null),
    };
    let named=results.iter().filter(|work|same(&work[name])||same(&work[original])).collect::<Vec<_>>();
    let work=match named.as_slice(){
        [only]=>Some(details(only)?),
        // The search also finds translated titles, but does not show them.
        []=>{
            let mut matching=Vec::new();
            for work in results.iter().take(MAX_DETAILS){
                let work=details(work)?;
                let other=&work["alternative_titles"][if series{"results"}else{"titles"}];
                if other.as_array().into_iter().flatten().any(|entry|same(&entry["title"]))
                    ||work["translations"]["translations"].as_array().into_iter().flatten()
                        .any(|entry|same(&entry["data"][name])){matching.push(work);}
            }
            if matching.len()==1{matching.pop()}else{None}
        }
        _=>None,
    };
    Ok(work.and_then(|work|work["external_ids"]["imdb_id"].as_str()
        .filter(|id|valid_imdb_id(id)).map(str::to_owned)))
}

#[cfg(test)]
mod tests{
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn answer(title:&str,year:Option<i32>,series:bool)->(Option<String>,usize){
        let calls=RefCell::new(0);
        let found=find(title,year,series,|path,query|{
            *calls.borrow_mut()+=1;
            Ok(match path{
                "search/movie"=>{
                    assert_eq!(query,[("query",title),("year","2014")]);
                    json!({"results":[
                        {"id":1,"title":"Noah","original_title":"Noah","release_date":"2014-03-20"},
                        {"id":2,"title":"Noah","original_title":"Noah","release_date":"1998-10-11"},
                        {"id":3,"title":"Twin","original_title":"A","release_date":"2014-01-01"},
                        {"id":4,"title":"Twin","original_title":"B","release_date":"2013-01-01"}]})
                }
                "search/tv"=>json!({"results":[
                    {"id":5,"name":"Money Heist","original_name":"La casa de papel"},
                    {"id":6,"name":"Other","original_name":"Other"}]}),
                "movie/1"=>json!({"external_ids":{"imdb_id":"tt1959490"}}),
                "tv/5"=>json!({"external_ids":{"imdb_id":"tt6468322"},
                    "alternative_titles":{"results":[{"title":"The Paper House"}]},
                    "translations":{"translations":[{"data":{"name":"Haus des Geldes"}}]}}),
                "tv/6"=>json!({"external_ids":{"imdb_id":null},
                    "translations":{"translations":[{"data":{"name":"Autre"}}]}}),
                other=>panic!("unexpected request {other}"),
            })
        }).unwrap();
        (found,calls.into_inner())
    }

    #[test]
    fn only_one_work_with_exactly_this_title_counts(){
        let id=|id:&str|Some(id.to_owned());
        assert_eq!(answer("Noah",Some(2014),false),(id("tt1959490"),2));
        // Two works share the title.
        assert_eq!(answer("Twin",Some(2014),false),(None,1));
        // Original, translated and alternative titles count as much.
        assert_eq!(answer("La Casa de Papel",None,true),(id("tt6468322"),2));
        assert_eq!(answer("Haus des Geldes",None,true),(id("tt6468322"),3));
        assert_eq!(answer("The.Paper.House",None,true),(id("tt6468322"),3));
        // Part of a title does not, nor does a work without an IMDb ID.
        assert_eq!(answer("Money",None,true).0,None);
        assert_eq!(answer("Autre",None,true).0,None);
        assert_eq!(answer("1923",None,true),(None,0));
    }

    #[test]
    fn every_regular_season_gives_its_dated_episodes(){
        let asked=RefCell::new(Vec::new());
        let get=|path:&str,query:&[(&str,&str)]|{
            asked.borrow_mut().push(format!("{path} {}",query.first().map_or("",|(_,value)|value)));
            let season=|n:i64|json!({"episodes":[
                {"air_date":format!("20{:02}-01-20",10+n),"season_number":n,"episode_number":45},
                {"air_date":null,"season_number":n,"episode_number":46},
                {"air_date":"","season_number":n,"episode_number":47}]});
            Ok(match (path,query){
                ("find/tt0115147",_)=>json!({"tv_results":[{"id":2224}]}),
                ("tv/2224",[])=>json!({"seasons":(0..=6).map(|n|json!({"season_number":n})).collect::<Vec<_>>()}),
                ("tv/2224",_)=>(1..=6).map(|n|(format!("season/{n}"),season(n))).collect::<serde_json::Map<_,_>>().into(),
                _=>json!({"tv_results":[]}),
            })
        };
        let dated=episodes("tt0115147",get).unwrap();
        assert_eq!((dated.len(),&dated[0],&dated[5]),
            (6,&("2011-01-20".into(),1,45),&("2016-01-20".into(),6,45)));
        assert_eq!(*asked.borrow(),["find/tt0115147 imdb_id","tv/2224 ",
            "tv/2224 season/1,season/2,season/3,season/4,season/5","tv/2224 season/6"]);
        assert_eq!(episodes("tt0000001",get).unwrap(),[]);
    }

    #[test]
    fn requests_are_spread_to_the_rate_limit(){
        let (line,now)=(Mutex::new(None),Instant::now());
        let waits=(0..9).map(|_|(next_request(&line,now,8)-now).as_millis()).collect::<Vec<_>>();
        assert_eq!(waits,[0,125,250,375,500,625,750,875,1000]);
        // An idle line does not make the next request wait.
        let later=now+Duration::from_secs(9);
        assert_eq!(next_request(&line,later,8),later);
        assert_eq!(next_request(&line,later,20)-later,Duration::from_millis(50));
        assert_eq!([None,Some(""),Some(" 20 ")].map(parse_rate_limit),[Ok(8),Ok(8),Ok(20)]);
        for invalid in ["0","41","-1","fast"]{assert!(parse_rate_limit(Some(invalid)).is_err());}
    }

    #[test]
    fn a_failed_request_is_an_error_and_not_an_unknown_title(){
        assert!(find("Noah",Some(2014),false,|_,_|Err("timeout".into())).is_err());
    }
}
