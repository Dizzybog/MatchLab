//! Optional TMDB lookups. A title the local metadata does not know is searched
//! at TMDB, and the works found extend that metadata from a table of their own;
//! the ordinary matching rules still decide. The episode dates place a release
//! that has a date and no episode.
use crate::{airdate::now,imdb_matcher::{clean_title,strict_year_matches},metadata_import::valid_imdb_id,
    query_cache::QueryCache,tantivy_search::TitleAlias,title_normalization::latin_romanizations};
use rusqlite::{params,Connection,OptionalExtension};
use serde_json::Value;
use std::{cell::Cell,path::{Path,PathBuf},sync::{Mutex,OnceLock},time::{Duration,Instant}};

const BASE:&str="https://api.themoviedb.org/3";
/// How long TMDB is left alone after a failure, so an outage or a rate limit
/// cannot hold up every match slot.
const PAUSE:Duration=Duration::from_secs(60);
/// Requests a second for the whole server. TMDB allows about 40.
const DEFAULT_RATE_LIMIT:u32=8;
/// Works kept from one search: each costs a request for its IMDb ID and titles.
const MAX_WORKS:usize=5;
/// A search is not repeated, and a work's seasons count as current, this long.
const FRESH_SECONDS:i64=7*24*3600;
/// TMDB's terms allow storing its data for at most six months.
pub const KEEP_SECONDS:i64=180*24*3600;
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

thread_local!{
    // Set only for the duration of with_table on this thread.
    static TABLE_IN_USE:Cell<bool>=const{Cell::new(false)};
}
/// Matching inside `f` also sees the works in the TMDB table.
pub fn with_table<T>(f:impl FnOnce()->T)->T{
    struct Restore(bool);
    impl Drop for Restore{
        fn drop(&mut self){TABLE_IN_USE.with(|used|used.set(self.0));}
    }
    let _restore=Restore(TABLE_IN_USE.with(|used|used.replace(true)));
    f()
}
/// Whether a match rests on TMDB's titles or episode dates.
pub fn is_source(selected:&Value)->bool{
    selected["match_source"].as_str().is_some_and(|source|source.starts_with("tmdb"))
}
pub fn table_in_use()->bool{TABLE_IN_USE.with(Cell::get)}

/// Beside the metadata database, which every refresh replaces.
fn table_path(metadata:&Path)->PathBuf{metadata.with_file_name("matchlab_tmdb.sqlite3")}
fn open_table(metadata:&Path)->rusqlite::Result<Connection>{
    let db=Connection::open(table_path(metadata))?;
    db.busy_timeout(Duration::from_secs(3))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS works(imdb_id TEXT PRIMARY KEY,series INTEGER NOT NULL,
            year INTEGER NOT NULL,max_season INTEGER NOT NULL,fetched_at INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS titles(imdb_id TEXT NOT NULL,title TEXT NOT NULL,clean_title TEXT NOT NULL,
            original INTEGER NOT NULL,ordering INTEGER NOT NULL,PRIMARY KEY(imdb_id,title));
        CREATE INDEX IF NOT EXISTS titles_clean ON titles(clean_title);
        CREATE TABLE IF NOT EXISTS seasons(imdb_id TEXT NOT NULL,season INTEGER NOT NULL,
            episodes INTEGER NOT NULL,PRIMARY KEY(imdb_id,season));
        CREATE TABLE IF NOT EXISTS searches(query TEXT PRIMARY KEY,asked_at INTEGER NOT NULL);")?;
    Ok(db)
}
/// Season queries on this metadata connection then also see TMDB's seasons, for
/// series IMDb has none for: a temporary view hides the table of the same name.
pub fn attach_table(db:&Connection,metadata:&Path)->rusqlite::Result<()>{
    db.execute("ATTACH ?1 AS tmdb",[table_path(metadata).to_string_lossy()])?;
    db.execute_batch("CREATE TEMP VIEW seasons AS SELECT imdb_id,max_season FROM main.seasons
        UNION ALL SELECT imdb_id,max_season FROM tmdb.works w WHERE max_season>0
            AND NOT EXISTS(SELECT 1 FROM main.seasons m WHERE m.imdb_id=w.imdb_id);
        CREATE TEMP VIEW season_episodes AS
            SELECT imdb_id,season,episode_count,max_episode FROM main.season_episodes
        UNION ALL SELECT imdb_id,season,episodes,episodes FROM tmdb.seasons s
            WHERE NOT EXISTS(SELECT 1 FROM main.season_episodes m WHERE m.imdb_id=s.imdb_id);")
}
fn aliases(db:&Connection,column:&str,value:&str)->rusqlite::Result<Vec<TitleAlias>>{
    db.prepare_cached(&format!("SELECT t.imdb_id,t.title,t.clean_title,w.year,w.series,t.original,t.ordering
        FROM tmdb.titles t JOIN tmdb.works w ON w.imdb_id=t.imdb_id WHERE t.{column}=?1 ORDER BY t.ordering"))?
        .query_map([value],|row|{
            let series=row.get::<_,bool>(4)?;
            Ok(TitleAlias{imdb_id:row.get(0)?,title:row.get(1)?,clean:row.get(2)?,year:row.get(3)?,
                category:if series{"series"}else{"movie"}.into(),region:None,original:row.get(5)?,
                ordering:row.get(6)?,media_type:if series{"tvSeries"}else{"movie"}.into()})
        })?.collect()
}
/// TMDB's works with this normalized title; none outside `with_table`.
pub fn aliases_by_title(db:&Connection,key:&str)->Result<Vec<TitleAlias>,String>{
    if !table_in_use(){return Ok(Vec::new());}
    aliases(db,"clean_title",key).map_err(|e|e.to_string())
}
/// TMDB's titles of this work; none outside `with_table`.
pub fn aliases_by_id(db:&Connection,imdb:&str)->Result<Vec<TitleAlias>,String>{
    if !table_in_use(){return Ok(Vec::new());}
    aliases(db,"imdb_id",imdb).map_err(|e|e.to_string())
}

/// Whether the table has a work with this title, and if so whether every such
/// work was read recently.
pub fn known(metadata:&Path,title:&str,series:bool)->Option<bool>{
    known_in(&open_table(metadata).ok()?,title,series).ok().flatten()
}
fn known_in(db:&Connection,title:&str,series:bool)->rusqlite::Result<Option<bool>>{
    let oldest:Option<i64>=db.query_row("SELECT MIN(w.fetched_at) FROM titles t JOIN works w ON w.imdb_id=t.imdb_id
        WHERE t.clean_title=?1 AND w.series=?2",params![clean_title(title),series],|row|row.get(0))?;
    Ok(oldest.map(|at|now()-at<FRESH_SECONDS))
}
/// Searches TMDB for the title and stores the works it finds. False when it was
/// asked in the last seven days, is unreachable or gave nothing to store.
pub fn learn(metadata:&Path,title:&str,year:Option<i32>,series:bool)->bool{
    // The files of one torrent ask at the same time: one of them does.
    static ASKING:OnceLock<QueryCache<bool>>=OnceLock::new();
    let Some(token)=TOKEN.get()else{return false};
    let year=year.filter(|_|!series);
    let query=format!("{series}:{year:?}:{}",title.to_lowercase());
    ASKING.get_or_init(||QueryCache::new(1_000,Duration::from_secs(60)))
        .get_or_compute(query.clone(),||{
            let mut db=open_table(metadata).map_err(|e|e.to_string())?;
            if asked(&db,&query).map_err(|e|e.to_string())?{return Ok(false);}
            let works=unless_paused(||find(title,year,series,|path,query|get(token,path,query)))?;
            store(&mut db,&query,&works).inspect_err(|error|
                tracing::warn!(%error,"could not store TMDB titles")).map_err(|e|e.to_string())?;
            Ok(!works.is_empty())
        },|_|true).unwrap_or(false)
}
fn asked(db:&Connection,query:&str)->rusqlite::Result<bool>{
    Ok(db.query_row("SELECT 1 FROM searches WHERE query=?1 AND asked_at>?2",
        params![query,now()-FRESH_SECONDS],|_|Ok(())).optional()?.is_some())
}
fn store(db:&mut Connection,query:&str,works:&[Work])->rusqlite::Result<()>{
    let (tx,now)=(db.transaction()?,now());
    for work in works{
        for table in ["titles","seasons"]{
            tx.execute(&format!("DELETE FROM {table} WHERE imdb_id=?1"),[&work.imdb_id])?;
        }
        tx.execute("INSERT OR REPLACE INTO works VALUES(?1,?2,?3,?4,?5)",params![work.imdb_id,work.series,
            work.year,work.seasons.iter().map(|(season,_)|*season).max().unwrap_or(0),now])?;
        for (ordering,(title,original)) in work.titles.iter().enumerate(){
            // As in the IMDb import, the main and the original title are both number 0.
            let ordering=ordering.saturating_sub(1);
            for title in std::iter::once(title.clone()).chain(latin_romanizations(title)){
                let key=clean_title(&title);
                if !key.is_empty(){
                    tx.execute("INSERT OR IGNORE INTO titles VALUES(?1,?2,?3,?4,?5)",
                        params![work.imdb_id,title,key,original,ordering as i64])?;
                }
            }
        }
        for (season,episodes) in &work.seasons{
            tx.execute("INSERT OR IGNORE INTO seasons VALUES(?1,?2,?3)",params![work.imdb_id,season,episodes])?;
        }
    }
    tx.execute("INSERT OR REPLACE INTO searches VALUES(?1,?2)",params![query,now])?;
    tx.execute("DELETE FROM searches WHERE asked_at<=?1",[now-FRESH_SECONDS])?;
    tx.execute("DELETE FROM works WHERE fetched_at<=?1",[now-KEEP_SECONDS])?;
    for table in ["titles","seasons"]{
        tx.execute(&format!("DELETE FROM {table} WHERE imdb_id NOT IN (SELECT imdb_id FROM works)"),[])?;
    }
    tx.commit()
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

#[derive(Debug,PartialEq)]
struct Work{
    imdb_id:String,series:bool,year:i32,
    /// Main title, original title, then the others; the flag marks the original.
    titles:Vec<(String,bool)>,
    /// Regular seasons with their number of episodes.
    seasons:Vec<(i64,i64)>,
}
fn find(title:&str,year:Option<i32>,series:bool,
    get:impl Fn(&str,&[(&str,&str)])->Result<Value,String>,
)->Result<Vec<Work>,String>{
    let key=clean_title(title);
    if !key.chars().any(char::is_alphabetic){return Ok(Vec::new());}
    let (kind,name,original,date)=if series{("tv","name","original_name","first_air_date")}
        else{("movie","title","original_title","release_date")};
    let year_of=|work:&Value|work[date].as_str().and_then(|date|date.get(..4))
        .and_then(|year|year.parse::<i32>().ok()).unwrap_or(0);
    let year_text=year.map(|year|year.to_string());
    let mut query=vec![("query",title)];
    if let Some(year)=&year_text{query.push(("year",year));}
    let found=get(&format!("search/{kind}"),&query)?;
    // TMDB also lists a film under the years of its later releases.
    let mut results=found["results"].as_array().into_iter().flatten()
        .filter(|work|year.is_none_or(|year|strict_year_matches(year,year_of(work)))).collect::<Vec<_>>();
    // Works that visibly have this title first; the rest may have it as a translation.
    results.sort_by_key(|work|![name,original].iter().any(|field|
        work[*field].as_str().is_some_and(|title|clean_title(title)==key)));
    let mut works=Vec::new();
    for id in results.iter().take(MAX_WORKS).filter_map(|work|work["id"].as_i64()){
        let work=get(&format!("{kind}/{id}"),
            &[("append_to_response","external_ids,alternative_titles,translations")])?;
        let Some(imdb_id)=work["external_ids"]["imdb_id"].as_str().filter(|id|valid_imdb_id(id))else{continue};
        let text=|value:&Value|value.as_str().unwrap_or_default().to_owned();
        let mut titles=vec![(text(&work[name]),false),(text(&work[original]),true)];
        titles.extend(work["alternative_titles"][if series{"results"}else{"titles"}].as_array()
            .into_iter().flatten().map(|entry|(text(&entry["title"]),false)));
        titles.extend(work["translations"]["translations"].as_array()
            .into_iter().flatten().map(|entry|(text(&entry["data"][name]),false)));
        let seasons=work["seasons"].as_array().into_iter().flatten().filter_map(|season|
            Some((season["season_number"].as_i64()?,season["episode_count"].as_i64()?)))
            .filter(|(season,episodes)|*season>0&&*episodes>0).collect();
        works.push(Work{imdb_id:imdb_id.to_owned(),series,year:year_of(&work),titles,seasons});
    }
    Ok(works)
}

#[cfg(test)]
mod tests{
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn search(title:&str,year:Option<i32>,series:bool)->(Vec<Work>,Vec<String>){
        let asked=RefCell::new(Vec::new());
        let works=find(title,year,series,|path,query|{
            asked.borrow_mut().push(path.to_owned());
            Ok(match path{
                "search/movie"=>{
                    assert_eq!(query,[("query",title),("year","2014")]);
                    json!({"results":[
                        {"id":2,"title":"Noah","original_title":"Noah","release_date":"1998-10-11"},
                        {"id":1,"title":"Noah","original_title":"Noah","release_date":"2014-03-20"}]})
                }
                "search/tv"=>json!({"results":[{"id":6,"name":"Other"},{"id":7,"name":"Other"},{"id":8},
                    {"id":9},{"id":10},{"id":5,"name":"Money Heist","original_name":"La casa de papel"}]}),
                "movie/1"=>json!({"title":"Noah","release_date":"2014-03-20",
                    "external_ids":{"imdb_id":"tt1959490"}}),
                "tv/5"=>json!({"name":"Money Heist","original_name":"La casa de papel","first_air_date":"2017-05-02",
                    "external_ids":{"imdb_id":"tt6468322"},
                    "alternative_titles":{"results":[{"title":"Бумажный дом"}]},
                    "translations":{"translations":[{"data":{"name":"Haus des Geldes"}},{"data":{"name":""}}]},
                    "seasons":[{"season_number":0,"episode_count":3},{"season_number":1,"episode_count":13},
                        {"season_number":2,"episode_count":9},{"season_number":3,"episode_count":0}]}),
                _=>json!({"external_ids":{"imdb_id":null}}),
            })
        }).unwrap();
        (works,asked.into_inner())
    }

    #[test]
    fn a_search_reads_five_works_and_only_films_of_the_right_year(){
        let (films,asked)=search("Noah",Some(2014),false);
        assert_eq!((films.len(),films[0].imdb_id.as_str(),films[0].year),(1,"tt1959490",2014));
        assert_eq!(asked,["search/movie","movie/1"]);
        // The sixth result has the title, so it is read first; the rest have no IMDb ID.
        let (series,asked)=search("La Casa de Papel",None,true);
        assert_eq!((series.len(),asked.len(),asked[1].as_str()),(1,6,"tv/5"));
        assert_eq!(series[0].seasons,[(1,13),(2,9)]);
        assert!(search("1923",None,true).1.is_empty(),"only a number is not a title");
    }

    #[test]
    fn the_table_is_overwritten_and_forgets_old_data(){
        let folder=std::env::temp_dir().join(format!("matchlab-tmdb-table-{}",std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let mut db=open_table(&folder.join("metadata.sqlite3")).unwrap();
        let mut works=search("La Casa de Papel",None,true).0;
        store(&mut db,"q",&works).unwrap();
        for title in ["Money Heist","la.casa.de.papel","Haus des Geldes","Бумажный дом","Bumazhnyy dom"]{
            assert_eq!(known_in(&db,title,true).unwrap(),Some(true),"{title}");
        }
        assert_eq!(known_in(&db,"Money Heist",false).unwrap(),None,"a series is not a film");
        assert_eq!(known_in(&db,"Money",true).unwrap(),None);
        assert!(asked(&db,"q").unwrap()&&!asked(&db,"other").unwrap());
        // New data replaces the old titles and seasons.
        works[0].titles.pop();works[0].titles.pop();works[0].seasons.pop();
        store(&mut db,"q",&works).unwrap();
        assert_eq!(known_in(&db,"Haus des Geldes",true).unwrap(),None);
        let count=|db:&Connection,table:&str|db.query_row(&format!("SELECT count(*) FROM {table}"),[],|row|row.get::<_,i64>(0)).unwrap();
        assert_eq!((count(&db,"works"),count(&db,"seasons")),(1,1));
        // After a week it is asked about again, after half a year it is gone.
        db.execute("UPDATE works SET fetched_at=?1",[now()-FRESH_SECONDS]).unwrap();
        db.execute("UPDATE searches SET asked_at=?1",[now()-FRESH_SECONDS]).unwrap();
        assert_eq!(known_in(&db,"Money Heist",true).unwrap(),Some(false));
        assert!(!asked(&db,"q").unwrap());
        db.execute("UPDATE works SET fetched_at=?1",[now()-KEEP_SECONDS]).unwrap();
        store(&mut db,"other",&[]).unwrap();
        assert_eq!(["works","titles","seasons","searches"].map(|table|count(&db,table)),[0,0,0,1]);
        drop(db);
        std::fs::remove_dir_all(&folder).unwrap();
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
