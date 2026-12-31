//! Keyless Cinemeta airdate lookup, adapted from Comet's episode index approach.
//! With a TMDB token, TMDB's dates lead and Cinemeta fills in the missing ones.
//! The cache is separate from the atomically replaced IMDb metadata database.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::{collections::HashSet,io::Read,path::{Path,PathBuf},time::{SystemTime,UNIX_EPOCH,Duration}};

const TTL:i64=7*24*3600;
/// A source without dates for a series, or one that failed, is asked again sooner.
const EMPTY_TTL:i64=24*3600;
const FAILED_TTL:i64=3600;
const MAX_BYTES:usize=16*1024*1024;

fn cache_path(metadata:&Path)->PathBuf{
    // Its own file, so turning TMDB on or off takes effect at once.
    metadata.with_file_name(if crate::tmdb::enabled(){"matchlab_airdates_tmdb.sqlite3"}
        else{"matchlab_airdates.sqlite3"})
}
pub(crate) fn now()->i64{SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64}
fn open_cache(path:&Path)->Result<Connection,String>{
    let conn=Connection::open(cache_path(path)).map_err(|e|e.to_string())?;
    conn.busy_timeout(Duration::from_secs(3)).map_err(|e|e.to_string())?;
    // Without a disk sync for each save: on a slow disk, other matches gave up
    // waiting for the lock. The dates can be asked for again.
    conn.execute_batch("PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;
        CREATE TABLE IF NOT EXISTS episode_airdates(
        imdb_id TEXT NOT NULL,air_date TEXT NOT NULL,season INTEGER NOT NULL,episode INTEGER NOT NULL,
        PRIMARY KEY(imdb_id,air_date,season,episode));
        CREATE TABLE IF NOT EXISTS episode_airdate_refresh(imdb_id TEXT PRIMARY KEY,refreshed_at INTEGER NOT NULL);
        -- With TMDB: when Cinemeta was asked about a date TMDB lacks.
        CREATE TABLE IF NOT EXISTS cinemeta_refresh(imdb_id TEXT PRIMARY KEY,refreshed_at INTEGER NOT NULL);
        -- The (imdb_id,air_date,season,episode) PRIMARY KEY already
        -- covers the lookup; remove the redundant index on existing caches.
        DROP INDEX IF EXISTS episode_airdates_lookup;")
        .map_err(|e|e.to_string())?;
    Ok(conn)
}
/// Preserve the difference between a missing exact airdate and an
/// ambiguous one. An ambiguous exact date must never trigger a fallback.
#[derive(Debug,PartialEq,Eq)]
enum DateLookup {
    Missing,
    Unique(i64,i64),
    Ambiguous,
}

fn lookup_exact(conn:&Connection,id:&str,date:&str)->Result<DateLookup,String>{
    let mut stmt=conn.prepare_cached("SELECT DISTINCT season,episode FROM episode_airdates
        WHERE imdb_id=?1 AND air_date=?2 LIMIT 2").map_err(|e|e.to_string())?;
    let rows=stmt.query_map(params![id,date],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?)))
        .map_err(|e|e.to_string())?;
    let values=rows.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string())?;
    Ok(match values.as_slice() {
        []=>DateLookup::Missing,
        [(season,episode)]=>DateLookup::Unique(*season,*episode),
        _=>DateLookup::Ambiguous,
    })
}

/// Match the requested date first. Only if *no* episode aired on that date,
/// check the preceding and following calendar days for timezone differences.
/// Accept a fallback only if both adjacent days together identify exactly
/// one distinct season/episode. Returns the actual metadata airdate to expose
/// the offset in diagnostics without altering the torrent release date.
fn lookup_with_day_tolerance(
    conn:&Connection,id:&str,date:&str,
)->Result<Option<(i64,i64,String)>,String>{
    match lookup_exact(conn,id,date)? {
        DateLookup::Unique(season,episode)=>
            return Ok(Some((season,episode,date.to_owned()))),
        DateLookup::Ambiguous=>return Ok(None),
        DateLookup::Missing=>(),
    }
    // SQLite date modifiers handle month/year rollovers and leap days while
    // preserving the primary-key prefix lookup for the IMDb series.
    let mut stmt=conn.prepare_cached("SELECT season,episode,MIN(air_date)
        FROM episode_airdates
        WHERE imdb_id=?1
          AND air_date IN (date(?2,'-1 day'),date(?2,'+1 day'))
        GROUP BY season,episode LIMIT 2").map_err(|e|e.to_string())?;
    let rows=stmt.query_map(params![id,date],|r|Ok((
        r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?)))
        .map_err(|e|e.to_string())?;
    let matches=rows.collect::<Result<Vec<_>,_>>().map_err(|e|e.to_string())?;
    Ok(if matches.len()==1{Some(matches[0].clone())}else{None})
}
fn normalize_date(s:&str)->Option<&str>{
    let date=s.split('T').next()?;
    let parts:Vec<_>=date.split('-').collect();
    if parts.len()==3&&parts[0].len()==4&&parts[1].len()==2&&parts[2].len()==2
        &&parts.iter().all(|p|p.bytes().all(|c|c.is_ascii_digit())){Some(date)}else{None}
}
fn read_response(body:impl Read)->Result<Vec<u8>,String>{
    // Content-Length may be absent or inaccurate. Bound the actual stream
    // before allocating the full payload, retaining one byte to detect excess.
    let mut bytes=Vec::new();
    body.take(MAX_BYTES as u64+1).read_to_end(&mut bytes)
        .map_err(|e|e.to_string())?;
    if bytes.len()>MAX_BYTES{return Err("Cinemeta response too large".into());}
    Ok(bytes)
}
fn fetch(id:&str)->Result<Vec<(String,i64,i64)>,String>{
    if !id.starts_with("tt")||!id[2..].bytes().all(|c|c.is_ascii_digit()){return Err("invalid IMDb ID".into());}
    let url=format!("https://v3-cinemeta.strem.io/meta/series/{id}.json");
    let client=reqwest::blocking::Client::builder().https_only(true).timeout(Duration::from_secs(8))
        .build().map_err(|e|e.to_string())?;
    let response=client.get(url).send().map_err(|e|e.to_string())?
        .error_for_status().map_err(|e|e.to_string())?;
    if response.content_length().is_some_and(|n|n>MAX_BYTES as u64){return Err("Cinemeta response too large".into());}
    let bytes=read_response(response)?;
    let json:Value=serde_json::from_slice(&bytes).map_err(|e|e.to_string())?;
    // Cinemeta answers without videos for a series it does not know.
    let videos=json.pointer("/meta/videos").and_then(Value::as_array).into_iter().flatten();
    let mut out=Vec::new();
    for video in videos{
        let Some(season)=video["season"].as_i64() else{continue;};
        let Some(episode)=video.get("episode").or_else(||video.get("number")).and_then(Value::as_i64)else{continue;};
        let date=["released","firstAired","air_date","first_aired"].iter()
            .find_map(|key|video.get(*key).and_then(Value::as_str).and_then(normalize_date));
        if let Some(date)=date{
            if season>=0&&episode>0{out.push((date.to_string(),season,episode));}
        }
    }
    Ok(out)
}
thread_local!{
    // Each blocking worker keeps its airdate connection: opening it and
    // re-running the schema DDL cost more than a cached date lookup.
    static CACHE_DB:std::cell::RefCell<Option<(PathBuf,Connection)>>=
        const{std::cell::RefCell::new(None)};
}
pub fn resolve(metadata:&Path,id:&str,date:&str)->Result<Option<(i64,i64,String)>,String>{
    let path=cache_path(metadata);
    let mut db=match CACHE_DB.with(|slot|slot.borrow_mut().take()){
        Some((cached,db)) if cached==path=>db,
        _=>open_cache(metadata)?,
    };
    let result=resolve_with(&mut db,id,date,crate::tmdb::enabled().then_some(crate::tmdb::airdates),fetch);
    CACHE_DB.with(|slot|*slot.borrow_mut()=Some((path,db)));
    result
}
type Answer=Result<Vec<(String,i64,i64)>,String>;
fn resolve_with(db:&mut Connection,id:&str,date:&str,tmdb:Option<fn(&str)->Answer>,
    cinemeta:impl FnOnce(&str)->Answer)->Result<Option<(i64,i64,String)>,String>{
    let sql=|error:rusqlite::Error|error.to_string();
    if let Some(tmdb)=tmdb{
        if due(db,"episode_airdate_refresh",id).map_err(sql)?{
            save(db,"TMDB","episode_airdate_refresh",id,tmdb(id)).map_err(sql)?;
        }
        // The sources can number a series differently, so Cinemeta is only asked
        // about, and only counts on, a date where TMDB has no episode at all.
        if lookup_exact(db,id,date)?==DateLookup::Missing&&due(db,"cinemeta_refresh",id).map_err(sql)?{
            save(db,"Cinemeta","cinemeta_refresh",id,cinemeta(id)).map_err(sql)?;
        }
    }else if due(db,"episode_airdate_refresh",id).map_err(sql)?{
        save(db,"Cinemeta","episode_airdate_refresh",id,cinemeta(id)).map_err(sql)?;
    }
    lookup_with_day_tolerance(db,id,date)
}
fn due(db:&Connection,table:&str,id:&str)->rusqlite::Result<bool>{
    let asked:Option<i64>=db.query_row(&format!("SELECT refreshed_at FROM {table} WHERE imdb_id=?1"),
        [id],|row|row.get(0)).optional()?;
    Ok(asked.is_none_or(|at|now()-at>=TTL))
}
/// The leading source replaces the stored dates; Cinemeta's fill-in only adds
/// dates that have no episode. Without new dates the stored ones stay.
fn save(db:&mut Connection,source:&str,table:&str,id:&str,answer:Answer)->rusqlite::Result<()>{
    let (rows,ttl)=match answer{
        Ok(rows)=>{
            tracing::debug!(imdb_id=%id,source,episodes=rows.len(),"episode dates read");
            let ttl=if rows.is_empty(){EMPTY_TTL}else{TTL};
            (rows,ttl)
        }
        Err(error)=>{
            tracing::debug!(imdb_id=%id,source,%error,"episode dates not read");
            (Vec::new(),FAILED_TTL)
        }
    };
    // Reading before writing: a deferred transaction fails at once when another match saves meanwhile.
    let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if table=="episode_airdate_refresh"&&!rows.is_empty(){
        tx.execute("DELETE FROM episode_airdates WHERE imdb_id=?1",[id])?;
        tx.execute("DELETE FROM cinemeta_refresh WHERE imdb_id=?1",[id])?;
    }
    {
        let taken=tx.prepare("SELECT DISTINCT air_date FROM episode_airdates WHERE imdb_id=?1")?
            .query_map([id],|row|row.get::<_,String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut insert=tx.prepare("INSERT OR IGNORE INTO episode_airdates VALUES(?1,?2,?3,?4)")?;
        for (air_date,season,episode) in rows.iter().filter(|(date,..)|!taken.contains(date)){
            insert.execute(params![id,air_date,season,episode])?;
        }
    }
    tx.execute(&format!("INSERT OR REPLACE INTO {table} VALUES(?1,?2)"),params![id,now()-TTL+ttl])?;
    // TMDB's terms limit how long its data may be kept.
    for table in ["episode_airdates","cinemeta_refresh","episode_airdate_refresh"]{
        tx.execute(&format!("DELETE FROM {table} WHERE imdb_id IN
            (SELECT imdb_id FROM episode_airdate_refresh WHERE refreshed_at<=?1)"),[now()-crate::tmdb::KEEP_SECONDS])?;
    }
    tx.commit()
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn cinemeta_is_only_asked_about_dates_tmdb_lacks(){
        let folder=std::env::temp_dir().join(format!("matchlab-airdate-sources-{}",std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let mut db=open_cache(&folder.join("metadata.sqlite3")).unwrap();
        let row=|date:&str,season,episode|(date.to_owned(),season,episode);
        let not_asked:fn(&str)->Answer=|_|panic!("must not be asked");
        let tmdb:fn(&str)->Answer=|_|Ok(vec![("2022-01-20".into(),27,44)]);
        let nothing:fn(&str)->Answer=|_|Ok(Vec::new());
        let failed:fn(&str)->Answer=|_|Err("down".into());
        let cinemeta=|_:&str|Ok(vec![row("2022-01-20",1,1),row("2022-01-25",27,46)]);
        // TMDB has the date: Cinemeta is left alone.
        assert_eq!(resolve_with(&mut db,"tt1","2022-01-20",Some(tmdb),not_asked).unwrap(),Some((27,44,"2022-01-20".into())));
        // It fills another date, but does not touch TMDB's, and both are kept.
        assert_eq!(resolve_with(&mut db,"tt1","2022-01-25",Some(not_asked),cinemeta).unwrap(),Some((27,46,"2022-01-25".into())));
        assert_eq!(resolve_with(&mut db,"tt1","2022-01-20",Some(not_asked),not_asked).unwrap(),Some((27,44,"2022-01-20".into())));
        assert_eq!(resolve_with(&mut db,"tt1","2022-03-01",Some(not_asked),not_asked).unwrap(),None);
        // No dates are remembered for a day, a failure for an hour.
        for (id,answer,wait) in [("tt2",nothing,EMPTY_TTL),("tt3",failed,FAILED_TTL)]{
            for sources in [(answer,answer),(not_asked,not_asked)]{
                assert_eq!(resolve_with(&mut db,id,"2022-01-20",Some(sources.0),sources.1).unwrap(),None);
            }
            for table in ["episode_airdate_refresh","cinemeta_refresh"]{
                assert!(!due(&db,table,id).unwrap());
                db.execute(&format!("UPDATE {table} SET refreshed_at=refreshed_at-?1 WHERE imdb_id=?2"),params![wait,id]).unwrap();
                assert!(due(&db,table,id).unwrap());
            }
        }
        // TMDB's later answer replaces what Cinemeta filled in meanwhile.
        assert!(resolve_with(&mut db,"tt3","2022-01-20",Some(failed),cinemeta).unwrap()==Some((1,1,"2022-01-20".into())));
        db.execute("UPDATE episode_airdate_refresh SET refreshed_at=0 WHERE imdb_id='tt3'",[]).unwrap();
        assert_eq!(resolve_with(&mut db,"tt3","2022-01-20",Some(tmdb),not_asked).unwrap(),Some((27,44,"2022-01-20".into())));
        // Without TMDB Cinemeta leads.
        assert_eq!(resolve_with(&mut db,"tt4","2022-01-25",None,cinemeta).unwrap(),Some((27,46,"2022-01-25".into())));
        drop(db);
        std::fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn matches_save_episode_dates_at_the_same_time(){
        let folder=std::env::temp_dir().join(format!("matchlab-airdate-writers-{}",std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path=folder.join("metadata.sqlite3");
        drop(open_cache(&path).unwrap());
        std::thread::scope(|scope|for writer in 0..4{
            let path=&path;
            scope.spawn(move||{
                let mut db=open_cache(path).unwrap();
                for series in 0..15{
                    let rows=(1..200).map(|episode|(format!("2022-01-{:02}",episode%28+1),1,episode)).collect();
                    save(&mut db,"Cinemeta","cinemeta_refresh",&format!("tt{writer}{series}"),Ok(rows)).unwrap();
                }
            });
        });
        std::fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn response_limit_applies_without_content_length(){
        let mut body=std::io::repeat(b' ');
        assert_eq!(read_response(&mut body).unwrap_err(),"Cinemeta response too large");
        let boundary=std::io::repeat(b' ').take(MAX_BYTES as u64);
        assert_eq!(read_response(boundary).unwrap().len(),MAX_BYTES);
    }
    #[test]
    fn oversized_response_stops_reading_after_one_excess_byte(){
        let mut body=std::io::Cursor::new(vec![b' ';MAX_BYTES+2]);
        assert!(read_response(&mut body).is_err());
        assert_eq!(body.position(),MAX_BYTES as u64+1);
    }
    #[test]
    fn airdate_lookup_uses_primary_key_after_legacy_index_removal(){
        let folder=std::env::temp_dir().join(format!(
            "matchlab-airdate-index-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&folder).unwrap();
        let metadata=folder.join("metadata.sqlite3");
        {
            let db=open_cache(&metadata).unwrap();
            db.execute_batch("CREATE INDEX episode_airdates_lookup
                ON episode_airdates(imdb_id,air_date);
                INSERT INTO episode_airdates VALUES('tt1','2022-01-20',27,45);").unwrap();
        }
        let db=open_cache(&metadata).unwrap();
        let indexes={
            let mut stmt=db.prepare("PRAGMA index_list('episode_airdates')").unwrap();
            let rows=stmt.query_map([],|r|r.get::<_,String>(1)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        assert_eq!(indexes.len(),1);
        assert!(indexes[0].starts_with("sqlite_autoindex_episode_airdates"));
        let plan:String=db.query_row(
            "EXPLAIN QUERY PLAN SELECT DISTINCT season,episode
             FROM episode_airdates WHERE imdb_id='tt1' AND air_date='2022-01-20' LIMIT 2",
            [],|r|r.get(3)).unwrap();
        assert!(plan.contains("COVERING INDEX sqlite_autoindex_episode_airdates"),"{plan}");
        assert_eq!(lookup_with_day_tolerance(&db,"tt1","2022-01-20").unwrap(),Some((27,45,"2022-01-20".into())));
        drop(db);
        std::fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn exact_airdate_precedes_timezone_fallback_and_never_overrides_ambiguity(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE episode_airdates(
            imdb_id TEXT,air_date TEXT,season INTEGER,episode INTEGER,
            PRIMARY KEY(imdb_id,air_date,season,episode));
            INSERT INTO episode_airdates VALUES('tt1','2024-09-15',22,10);
            INSERT INTO episode_airdates VALUES('tt1','2024-09-16',22,11);
            INSERT INTO episode_airdates VALUES('tt1','2024-09-17',22,12);
            INSERT INTO episode_airdates VALUES('tt2','2024-09-16',5,1);
            INSERT INTO episode_airdates VALUES('tt2','2024-09-16',5,2);
            INSERT INTO episode_airdates VALUES('tt2','2024-09-17',5,3);").unwrap();
        assert_eq!(lookup_with_day_tolerance(&db,"tt1","2024-09-16").unwrap(),
            Some((22,11,"2024-09-16".into())),
            "a precise airdate always beats both adjacent days");
        assert_eq!(lookup_with_day_tolerance(&db,"tt2","2024-09-16").unwrap(),None,
            "ambiguous exact dates must not fall back to one adjacent episode");
    }

    #[test]
    fn neighboring_day_match_requires_one_unambiguous_episode(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE episode_airdates(
            imdb_id TEXT,air_date TEXT,season INTEGER,episode INTEGER,
            PRIMARY KEY(imdb_id,air_date,season,episode));
            INSERT INTO episode_airdates VALUES('tt1','2024-09-17',22,7);
            INSERT INTO episode_airdates VALUES('tt2','2024-09-15',1,10);
            INSERT INTO episode_airdates VALUES('tt2','2024-09-17',1,11);
            INSERT INTO episode_airdates VALUES('tt3','2024-09-15',1,10);
            INSERT INTO episode_airdates VALUES('tt3','2024-09-17',1,10);
            INSERT INTO episode_airdates VALUES('tt4','2025-01-01',1,1);
            INSERT INTO episode_airdates VALUES('tt5','2024-02-29',1,2);").unwrap();
        assert_eq!(lookup_with_day_tolerance(&db,"tt1","2024-09-16").unwrap(),
            Some((22,7,"2024-09-17".into())),
            "Jimmy Kimmel-style one-day-later metadata");
        assert_eq!(lookup_with_day_tolerance(&db,"tt1","2024-09-18").unwrap(),
            Some((22,7,"2024-09-17".into())),
            "also accept a one-day-earlier airdate");
        assert_eq!(lookup_with_day_tolerance(&db,"tt1","2024-09-15").unwrap(),None,
            "never match two days away");
        assert_eq!(lookup_with_day_tolerance(&db,"tt2","2024-09-16").unwrap(),None,
            "distinct episodes on opposite adjacent dates are ambiguous");
        assert_eq!(lookup_with_day_tolerance(&db,"tt3","2024-09-16").unwrap(),
            Some((1,10,"2024-09-15".into())),
            "duplicate metadata for the same episode on adjacent dates is safe");
        assert_eq!(lookup_with_day_tolerance(&db,"tt4","2024-12-31").unwrap(),
            Some((1,1,"2025-01-01".into())),"year boundary");
        assert_eq!(lookup_with_day_tolerance(&db,"tt5","2024-02-28").unwrap(),
            Some((1,2,"2024-02-29".into())),"leap day");
        assert_eq!(lookup_with_day_tolerance(&db,"tt5","2024-03-01").unwrap(),
            Some((1,2,"2024-02-29".into())),"leap day previous");
        assert_eq!(lookup_with_day_tolerance(&db,"tt999","2024-09-16").unwrap(),None);
    }

    #[test]fn ambiguous_dates_do_not_choose_first(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE episode_airdates(imdb_id TEXT,air_date TEXT,season INTEGER,episode INTEGER);
            INSERT INTO episode_airdates VALUES('tt1','2022-01-20',27,45);
            INSERT INTO episode_airdates VALUES('tt1','2022-01-20',27,46);").unwrap();
        assert_eq!(lookup_with_day_tolerance(&db,"tt1","2022-01-20").unwrap(),None);
    }
}
