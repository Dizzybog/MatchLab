//! Optional TMDB lookups. A title the local metadata does not know is searched
//! at TMDB, and the works found extend that metadata from a table of their own;
//! the ordinary matching rules still decide. The episode dates place a release
//! that has a date and no episode.
use crate::{airdate::now,imdb_matcher::{clean_title,strict_year_matches},metadata_import::valid_imdb_id,
    tantivy_search::TitleAlias,title_normalization::latin_romanizations};
use rusqlite::{params,Connection,OptionalExtension};
use serde_json::Value;
use std::{collections::{HashSet,VecDeque},path::{Path,PathBuf},
    sync::{Condvar,Mutex,OnceLock},time::{Duration,Instant}};

const BASE:&str="https://api.themoviedb.org/3";
/// How long TMDB is left alone after a failure, so an outage or a rate limit
/// cannot hold up every match slot.
const PAUSE:Duration=Duration::from_secs(60);
/// Requests a second for the whole server. TMDB allows about 40.
const DEFAULT_RATE_LIMIT:u32=8;
/// Searches in line. When it is full a title is asked the next time it is seen.
const MAX_WAITING:usize=1000;
/// Works in line that no match waits for; the ones beyond this are not read.
const MAX_REST:usize=20_000;
/// Enough to use up the highest rate limit when TMDB takes its usual 0.1 s to answer.
const SEARCHES_AT_ONCE:usize=4;
const WORKS_AT_ONCE:usize=5;
/// How long a match waits for its search. StremThru gives a match 10 seconds.
const MAX_WAIT:Duration=Duration::from_secs(5);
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
pub fn enabled()->bool{
    #[cfg(test)]
    if TEST_TABLE.get(){return true;}
    TOKEN.get().is_some()
}
#[cfg(test)]
thread_local!{
    /// Matching on this thread uses the table, without a token to ask TMDB.
    pub static TEST_TABLE:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
}

/// Whether a match rests on TMDB's titles or episode dates.
pub fn is_source(selected:&Value)->bool{
    selected["match_source"].as_str().is_some_and(|source|source.starts_with("tmdb"))
}
/// Beside the metadata database, which every refresh replaces.
fn table_path(metadata:&Path)->PathBuf{metadata.with_file_name("matchlab_tmdb.sqlite3")}
fn open_table(metadata:&Path)->rusqlite::Result<Connection>{
    let db=Connection::open(table_path(metadata))?;
    db.busy_timeout(Duration::from_secs(3))?;
    // Matching reads while a search is stored.
    // Without a disk sync for each search: TMDB can be asked again.
    db.execute_batch("PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;
        CREATE TABLE IF NOT EXISTS works(imdb_id TEXT PRIMARY KEY,series INTEGER NOT NULL,
            year INTEGER NOT NULL,max_season INTEGER NOT NULL,fetched_at INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS titles(imdb_id TEXT NOT NULL,title TEXT NOT NULL,clean_title TEXT NOT NULL,
            original INTEGER NOT NULL,ordering INTEGER NOT NULL,PRIMARY KEY(imdb_id,title));
        CREATE INDEX IF NOT EXISTS titles_clean ON titles(clean_title);
        CREATE TABLE IF NOT EXISTS seasons(imdb_id TEXT NOT NULL,season INTEGER NOT NULL,
            episodes INTEGER NOT NULL,PRIMARY KEY(imdb_id,season));
        CREATE TABLE IF NOT EXISTS searches(query TEXT PRIMARY KEY,asked_at INTEGER NOT NULL);")?;
    Ok(db)
}
/// Title lookups on this metadata connection then also give TMDB's works, and
/// season queries see TMDB's seasons for series IMDb has none for: a temporary
/// view hides the table of the same name.
pub fn attach_table(db:&Connection,metadata:&Path)->rusqlite::Result<()>{
    open_table(metadata)?;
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
/// TMDB's works with this normalized title.
pub fn aliases_by_title(db:&Connection,key:&str)->Vec<TitleAlias>{lookup(db,"clean_title",key)}
/// TMDB's titles of this work.
pub fn aliases_by_id(db:&Connection,imdb:&str)->Vec<TitleAlias>{lookup(db,"imdb_id",imdb)}
fn lookup(db:&Connection,column:&str,value:&str)->Vec<TitleAlias>{
    // Learning, search and imports use connections without the table.
    if db.is_readonly("tmdb").is_err(){return Vec::new();}
    aliases(db,column,value).unwrap_or_else(|error|{
        tracing::warn!(%error,"could not read the TMDB table");
        Vec::new()
    })
}

/// Whether the table has a work with this title, and if so whether every such
/// work was read recently.
pub fn known(metadata:&Path,title:&str)->Option<bool>{
    known_in(&open_table(metadata).ok()?,title).ok().flatten()
}
fn known_in(db:&Connection,title:&str)->rusqlite::Result<Option<bool>>{
    let oldest:Option<i64>=db.query_row("SELECT MIN(w.fetched_at) FROM titles t JOIN works w ON w.imdb_id=t.imdb_id
        WHERE t.clean_title=?1",[clean_title(title)],|row|row.get(0))?;
    Ok(oldest.map(|at|now()-at<FRESH_SECONDS))
}
#[derive(Clone,Debug,PartialEq,Eq,Hash)]
pub struct Search{
    pub title:String,
    /// Only used for a film: a series' release often has the season's year.
    pub year:Option<i32>,
    /// `None` searches films and series.
    pub series:Option<bool>,
}
impl Search{
    fn key(&self)->String{format!("{:?}:{:?}:{}",self.series,self.year,self.title.to_lowercase())}
}
/// Searches waiting for a worker or being answered, and the signal that one ended.
static OPEN:(Mutex<Option<HashSet<Search>>>,Condvar)=(Mutex::new(None),Condvar::new());

/// Searches TMDB in the background and stores the works it finds. Waits at most
/// `MAX_WAIT`; a longer search still ends in the table for the next time. False
/// when the title was asked in the last seven days or the wait was too short.
pub fn learn(metadata:&Path,search:Search)->bool{
    let Some(token)=TOKEN.get()else{return false};
    if open_table(metadata).and_then(|db|asked(&db,&search.key())).unwrap_or(true){return false;}
    static WORKERS:std::sync::Once=std::sync::Once::new();
    WORKERS.call_once(||for worker in 0..SEARCHES_AT_ONCE{
        // Only one reads the rest, so a new search finds the others free.
        std::thread::spawn(move||loop{answer_next(token,worker==0)});
    });
    let mut open=OPEN.0.lock().unwrap_or_else(|poison|poison.into_inner());
    // The files of one torrent ask for the same title: one search answers them all.
    if open.get_or_insert_default().insert(search.clone()){
        let mut line=lock_line();
        if line.searches.len()>=MAX_WAITING{
            open.get_or_insert_default().remove(&search);
            return false;
        }
        line.searches.push_back((metadata.to_owned(),search.clone()));
        LINE.1.notify_all();
    }
    let (_open,wait)=OPEN.1.wait_timeout_while(open,MAX_WAIT,
        |open|open.as_ref().is_some_and(|open|open.contains(&search))).unwrap_or_else(|poison|poison.into_inner());
    !wait.timed_out()
}
struct Line{
    /// Searches a match waits for, and how many of them are being answered.
    searches:VecDeque<(PathBuf,Search)>,answering:usize,
    /// Works to read when there are none, so they never use up a search's requests.
    rest:VecDeque<(PathBuf,Found)>,
}
static LINE:(Mutex<Line>,Condvar)=(Mutex::new(Line{searches:VecDeque::new(),answering:0,rest:VecDeque::new()}),Condvar::new());
fn lock_line()->std::sync::MutexGuard<'static,Line>{LINE.0.lock().unwrap_or_else(|poison|poison.into_inner())}
fn answer_next(token:&str,reads_rest:bool){
    let mut line=LINE.1.wait_while(lock_line(),|line|line.searches.is_empty()
        &&!(reads_rest&&line.answering==0&&!line.rest.is_empty()))
        .unwrap_or_else(|poison|poison.into_inner());
    let search=line.searches.pop_front();
    let rest=if search.is_none(){line.rest.pop_front()}else{line.answering+=1;None};
    drop(line);
    // A panic must not leave the search open, nor end the worker.
    let done=std::panic::catch_unwind(||->Result<(),String>{match (&search,&rest){
        (Some((metadata,search)),_)=>{
            let others=answer(token,metadata,search)?;
            let mut line=lock_line();
            line.rest.extend(others.into_iter().map(|result|(metadata.clone(),result)));
            line.rest.truncate(MAX_REST);
            Ok(())
        }
        (_,Some((metadata,result)))=>read(token,metadata,None,std::slice::from_ref(result)),
        _=>Ok(()),
    }});
    if let Ok(Err(error))=done{tracing::debug!(%error,"TMDB works not stored");}
    if let Some((_,search))=&search{
        lock_line().answering-=1;
        LINE.1.notify_all();
        close(search);
    }
}
fn close(search:&Search){
    if let Some(open)=OPEN.0.lock().unwrap_or_else(|poison|poison.into_inner()).as_mut(){open.remove(search);}
    OPEN.1.notify_all();
}
/// Stores the works that visibly have this title and returns the others, to be
/// read when nobody waits. Without such a work any of them may have the title as
/// a translation, so all are read now.
fn answer(token:&str,metadata:&Path,search:&Search)->Result<Vec<Found>,String>{
    let found=unless_paused(||find(search,|path,query|get(token,path,query)))?;
    let (mut now,mut later):(Vec<_>,Vec<_>)=found.into_iter().partition(|result|result.same_title);
    if now.is_empty(){std::mem::swap(&mut now,&mut later);}
    read(token,metadata,Some(search),&now)?;
    Ok(later)
}
fn read(token:&str,metadata:&Path,search:Option<&Search>,results:&[Found])->Result<(),String>{
    let works=unless_paused(||{
        let mut works=Vec::new();
        for some in results.chunks(WORKS_AT_ONCE){
            works.extend(std::thread::scope(|scope|some.iter()
                .map(|result|scope.spawn(||work(result,|path,query|get(token,path,query)))).collect::<Vec<_>>()
                .into_iter().map(|one|one.join().unwrap_or_else(|_|Err("TMDB answer not read".into())))
                .collect::<Result<Vec<_>,_>>())?.into_iter().flatten());
        }
        Ok(works)
    })?;
    // One at a time: SQLite lets a waiting writer fail, which would lose its works.
    static WRITING:Mutex<()>=Mutex::new(());
    let _writing=WRITING.lock().unwrap_or_else(|poison|poison.into_inner());
    open_table(metadata).and_then(|mut db|store(&mut db,search.map(Search::key).as_deref(),&works))
        .map_err(|e|e.to_string())?;
    let ids=works.iter().map(|work|work.imdb_id.as_str()).collect::<Vec<_>>();
    // The works are stored: without this check they only keep the normal reading.
    if let Err(error)=crate::title_exceptions::check_tmdb(metadata,&ids){
        tracing::debug!(%error,"TMDB titles will be checked later");
    }
    Ok(())
}
fn asked(db:&Connection,query:&str)->rusqlite::Result<bool>{
    Ok(db.query_row("SELECT 1 FROM searches WHERE query=?1 AND asked_at>?2",
        params![query,now()-FRESH_SECONDS],|_|Ok(())).optional()?.is_some())
}
fn store(db:&mut Connection,query:Option<&str>,works:&[Work])->rusqlite::Result<()>{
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
    if let Some(query)=query{tx.execute("INSERT OR REPLACE INTO searches VALUES(?1,?2)",params![query,now])?;}
    tx.execute("DELETE FROM searches WHERE asked_at<=?1",[now-FRESH_SECONDS])?;
    // Only the old works' rows: looking through all titles takes long in a large table.
    for table in ["titles","seasons","works"]{
        tx.execute(&format!("DELETE FROM {table} WHERE imdb_id IN (SELECT imdb_id FROM works WHERE fetched_at<=?1)"),
            [now-KEEP_SECONDS])?;
    }
    tx.commit()
}

/// Every dated episode of a series as (date, season, episode). Empty when TMDB
/// does not know the series.
pub fn airdates(imdb:&str)->Result<Vec<(String,i64,i64)>,String>{
    let token=TOKEN.get().ok_or("no TMDB token")?;
    unless_paused(||episodes(imdb,|path,query|get(token,path,query)))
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

/// Puts the caller in line and returns when it may ask: at once while fewer than
/// `limit` requests started in the last second.
fn next_request(line:&Mutex<VecDeque<Instant>>,now:Instant,limit:u32)->Instant{
    let mut line=line.lock().unwrap_or_else(|poison|poison.into_inner());
    let full=line.len()>=limit as usize;
    let turn=if full{line.pop_front().map_or(now,|first|now.max(first+Duration::from_secs(1)))}else{now};
    line.push_back(turn);
    turn
}

fn get(token:&str,path:&str,query:&[(&str,&str)])->Result<Value,String>{
    static CLIENT:OnceLock<reqwest::blocking::Client>=OnceLock::new();
    let client=CLIENT.get_or_init(||reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10)).user_agent("MatchLab")
        .build().expect("valid TMDB client"));
    static LINE:Mutex<VecDeque<Instant>>=Mutex::new(VecDeque::new());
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

#[derive(Debug)]
struct Found{series:bool,id:i64,same_title:bool}
#[derive(Debug,PartialEq)]
struct Work{
    imdb_id:String,series:bool,year:i32,
    /// Main title, original title, then the others; the flag marks the original.
    titles:Vec<(String,bool)>,
    /// Regular seasons with their number of episodes.
    seasons:Vec<(i64,i64)>,
}
fn find(search:&Search,get:impl Fn(&str,&[(&str,&str)])->Result<Value,String>)->Result<Vec<Found>,String>{
    let key=clean_title(&search.title);
    if !key.chars().any(char::is_alphabetic){return Ok(Vec::new());}
    let year_text=search.year.filter(|_|search.series==Some(false)).map(|year|year.to_string());
    let mut query=vec![("query",search.title.as_str())];
    if let Some(year)=&year_text{query.push(("year",year));}
    let kind=match search.series{Some(true)=>"tv",Some(false)=>"movie",None=>"multi"};
    // shortcut: only TMDB's first page, its 20 best results; read more pages if works are missed.
    let found=get(&format!("search/{kind}"),&query)?;
    Ok(found["results"].as_array().into_iter().flatten().filter_map(|result|{
        let series=match result["media_type"].as_str().unwrap_or(kind){"tv"=>true,"movie"=>false,_=>return None};
        // TMDB also lists a film under the years of its later releases. A film of
        // another year cannot match, so it is not worth a request.
        if !series&&search.year.is_some_and(|year|!strict_year_matches(year,year_of(result))){return None;}
        let same_title=["name","original_name","title","original_title"].iter()
            .any(|field|result[*field].as_str().is_some_and(|title|clean_title(title)==key));
        Some(Found{series,id:result["id"].as_i64()?,same_title})
    }).collect())
}
fn year_of(work:&Value)->i32{
    ["release_date","first_air_date"].iter()
        .find_map(|date|work[*date].as_str()?.get(..4)?.parse().ok()).unwrap_or(0)
}
/// The work with all its titles, or `None` when TMDB has no IMDb ID for it.
fn work(result:&Found,get:impl Fn(&str,&[(&str,&str)])->Result<Value,String>)->Result<Option<Work>,String>{
    let series=result.series;
    let (kind,name,original)=if series{("tv","name","original_name")}else{("movie","title","original_title")};
    let work=get(&format!("{kind}/{}",result.id),
        &[("append_to_response","external_ids,alternative_titles,translations")])?;
    let Some(imdb_id)=work["external_ids"]["imdb_id"].as_str().filter(|id|valid_imdb_id(id))else{return Ok(None)};
    let text=|value:&Value|value.as_str().unwrap_or_default().to_owned();
    let mut titles=vec![(text(&work[name]),false),(text(&work[original]),true)];
    titles.extend(work["alternative_titles"][if series{"results"}else{"titles"}].as_array()
        .into_iter().flatten().map(|entry|(text(&entry["title"]),false)));
    titles.extend(work["translations"]["translations"].as_array()
        .into_iter().flatten().map(|entry|(text(&entry["data"][name]),false)));
    let seasons=work["seasons"].as_array().into_iter().flatten().filter_map(|season|
        Some((season["season_number"].as_i64()?,season["episode_count"].as_i64()?)))
        .filter(|(season,episodes)|*season>0&&*episodes>0).collect();
    Ok(Some(Work{imdb_id:imdb_id.to_owned(),series,year:year_of(&work),titles,seasons}))
}

#[cfg(test)]
mod tests{
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    fn search(title:&str,year:Option<i32>,series:Option<bool>)->(Vec<Work>,Vec<String>){
        let asked=RefCell::new(Vec::new());
        let get=|path:&str,query:&[(&str,&str)]|{
            asked.borrow_mut().push(path.to_owned());
            Ok(match path{
                "search/movie"=>{
                    assert_eq!(query,[("query",title),("year","2014")]);
                    json!({"results":[
                        {"id":2,"title":"Noah","original_title":"Noah","release_date":"1998-10-11"},
                        {"id":1,"title":"Noah","original_title":"Noah","release_date":"2014-03-20"}]})
                }
                "search/tv"=>json!({"results":(5..=24).map(|id|json!({"id":id})).collect::<Vec<_>>()}),
                "search/multi"=>json!({"results":[{"id":1,"media_type":"movie","release_date":"2014-03-20"},
                    {"id":3,"media_type":"person"},{"id":5,"media_type":"tv","first_air_date":"2017-05-02"}]}),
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
        };
        let found=find(&Search{title:title.into(),year,series},get).unwrap();
        // Only a title that the search result shows is known to be the same.
        assert!(found.iter().all(|result|result.same_title==(result.id==1&&title=="Noah"&&series.is_some())));
        let works=found.iter().filter_map(|result|work(result,get).unwrap()).collect();
        (works,asked.into_inner())
    }

    #[test]
    fn a_search_reads_every_work_but_no_film_of_another_year(){
        let (films,asked)=search("Noah",Some(2014),Some(false));
        assert_eq!((films.len(),films[0].imdb_id.as_str(),films[0].year),(1,"tt1959490",2014));
        assert_eq!(asked,["search/movie","movie/1"]);
        let (series,asked)=search("La Casa de Papel",None,Some(true));
        assert_eq!((series.len(),asked.len()),(1,21),"only one has an IMDb ID");
        assert_eq!(series[0].seasons,[(1,13),(2,9)]);
        // Neither a film nor a series by name: both, but no people.
        let (both,asked)=search("Noah",None,None);
        assert_eq!(both.iter().map(|work|work.series).collect::<Vec<_>>(),[false,true]);
        assert_eq!(asked,["search/multi","movie/1","tv/5"]);
        assert!(search("1923",None,Some(true)).1.is_empty(),"only a number is not a title");
    }

    #[test]
    fn the_table_is_overwritten_and_forgets_old_data(){
        let folder=std::env::temp_dir().join(format!("matchlab-tmdb-table-{}",std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let mut db=open_table(&folder.join("metadata.sqlite3")).unwrap();
        let mut works=search("La Casa de Papel",None,Some(true)).0;
        store(&mut db,Some("q"),&works).unwrap();
        for title in ["Money Heist","la.casa.de.papel","Haus des Geldes","Бумажный дом","Bumazhnyy dom"]{
            assert_eq!(known_in(&db,title).unwrap(),Some(true),"{title}");
        }
        assert_eq!(known_in(&db,"Money").unwrap(),None);
        assert!(asked(&db,"q").unwrap()&&!asked(&db,"other").unwrap());
        // New data replaces the old titles and seasons.
        works[0].titles.pop();works[0].titles.pop();works[0].seasons.pop();
        store(&mut db,Some("q"),&works).unwrap();
        assert_eq!(known_in(&db,"Haus des Geldes").unwrap(),None);
        let count=|db:&Connection,table:&str|db.query_row(&format!("SELECT count(*) FROM {table}"),[],|row|row.get::<_,i64>(0)).unwrap();
        assert_eq!((count(&db,"works"),count(&db,"seasons")),(1,1));
        // After a week it is asked about again, after half a year it is gone.
        db.execute("UPDATE works SET fetched_at=?1",[now()-FRESH_SECONDS]).unwrap();
        db.execute("UPDATE searches SET asked_at=?1",[now()-FRESH_SECONDS]).unwrap();
        assert_eq!(known_in(&db,"Money Heist").unwrap(),Some(false));
        assert!(!asked(&db,"q").unwrap());
        db.execute("UPDATE works SET fetched_at=?1",[now()-KEEP_SECONDS]).unwrap();
        store(&mut db,Some("other"),&[]).unwrap();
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
    fn a_second_never_holds_more_requests_than_the_limit(){
        let (line,now)=(Mutex::new(VecDeque::new()),Instant::now());
        let waits=(0..17).map(|_|(next_request(&line,now,8)-now).as_secs()).collect::<Vec<_>>();
        assert_eq!(waits,[vec![0;8],vec![1;8],vec![2]].concat());
        // An idle line does not make the next request wait.
        let later=now+Duration::from_secs(9);
        assert_eq!(next_request(&line,later,8),later);
        assert_eq!([None,Some(""),Some(" 20 ")].map(parse_rate_limit),[Ok(8),Ok(8),Ok(20)]);
        for invalid in ["0","41","-1","fast"]{assert!(parse_rate_limit(Some(invalid)).is_err());}
    }

    #[test]
    fn a_failed_request_is_an_error_and_not_an_unknown_title(){
        assert!(find(&Search{title:"Noah".into(),year:None,series:None},|_,_|Err("timeout".into())).is_err());
    }
}
