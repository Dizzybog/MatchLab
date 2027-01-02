//! Metadata as the answer key for how titles sit in release names.
//! A known title is written as a release name and read by the original
//! parser. When the reading differs, and hiding the title fixes it, the title
//! goes on the exception list. This runs on its own after every metadata
//! refresh, for the titles of IMDb, AniDB and the TMDB table. With machine
//! learning on, names from real requests are checked against IMDb the same way,
//! also when they were not matched, which adds translated titles.
use crate::title_normalization::clean_title;
use matchlab_parser::{parse_title_canonical,parse_with_title_exception,title_boundary,title_words,
    TitleBoundary,TitleException};
use rusqlite::{params,Connection,OptionalExtension};
use serde_json::{json,Map,Value};
use std::{path::{Path,PathBuf},sync::Mutex,time::Duration};
use unicode_normalization::UnicodeNormalization;

/// Keeps obscure works from claiming ordinary words in release names.
const MIN_VOTES:i64=10;
const MAX_WORDS:usize=12;
const MAX_ROWS:i64=100_000;
const SWEEP_BATCH:i64=250;
static STATUS:Mutex<Value>=Mutex::new(Value::Null);

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Work{pub imdb_id:String,pub title:String,pub year:i64,pub series:bool}
/// Where a title comes from. AniDB titles have no year and no vote count, and
/// are checked as "[Group] Title - 05".
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Source{Imdb,AniDb,Tmdb,Release}
impl Source{
    fn name(self)->&'static str{
        match self{Self::Imdb=>"imdb",Self::AniDb=>"anidb",Self::Tmdb=>"tmdb",Self::Release=>"release"}
    }
}

fn err(error:impl ToString)->String{error.to_string()}
pub fn open(metadata:&Path)->Result<Connection,String>{
    let db=Connection::open(metadata.with_file_name("matchlab_title_exceptions.sqlite3")).map_err(err)?;
    db.busy_timeout(Duration::from_secs(3)).map_err(err)?;
    db.execute_batch("PRAGMA journal_mode=WAL;PRAGMA synchronous=NORMAL;").map_err(err)?;
    init(&db)?;
    Ok(db)
}
fn init(db:&Connection)->Result<(),String>{
    db.execute_batch("CREATE TABLE IF NOT EXISTS title_sweep(
        source TEXT PRIMARY KEY,generation TEXT NOT NULL,after TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS title_exceptions(
        words TEXT NOT NULL,year INTEGER NOT NULL,series INTEGER NOT NULL,
        title TEXT NOT NULL,bare INTEGER NOT NULL,misread TEXT NOT NULL,
        source TEXT NOT NULL,updated_at INTEGER NOT NULL,
        PRIMARY KEY(words,year,series))").map_err(err)
}
fn series(media_type:&str)->Option<bool>{
    match media_type{
        "tvSeries"|"tvMiniSeries"=>Some(true),
        "movie"|"tvMovie"=>Some(false),
        _=>None,
    }
}
fn popular(meta:&Connection,imdb:&str)->Result<bool,String>{
    meta.query_row("SELECT 1 FROM imdb_ratings WHERE imdb_id=?1 AND num_votes>=?2",
        params![imdb,MIN_VOTES],|_|Ok(())).optional().map(|row|row.is_some()).map_err(err)
}
/// "Nick & Norah's" -> "Nick.and.Norahs", as releases write it.
fn release_spelling(title:&str)->Option<String>{
    let plain=title.replace('&'," and ").replace(['\'','’','`'],"").nfkd()
        .filter(|c|!unicode_normalization::char::is_combining_mark(*c)).collect::<String>();
    let name=plain.split(|c:char|!c.is_alphanumeric()).filter(|word|!word.is_empty())
        .collect::<Vec<_>>().join(".");
    (!name.is_empty()&&name.is_ascii()).then_some(name)
}
fn coordinates(parsed:&Map<String,Value>)->[Option<&Value>;2]{
    ["seasons","episodes"].map(|field|parsed.get(field)
        .filter(|value|value.as_array().is_none_or(|list|!list.is_empty())))
}
fn title_of(parsed:&Map<String,Value>)->&str{parsed.get("title").and_then(Value::as_str).unwrap_or_default()}

fn known(meta:&Connection,title:&str)->Result<bool,String>{
    Ok(!crate::tantivy_search::title_aliases_exact(meta,&clean_title(title))?.is_empty()
        ||!crate::tantivy_search::anime_aliases_exact(meta,title)?.is_empty())
}
/// The exception this work needs, with what the parser read instead.
fn exception_for(meta:&Connection,work:&Work,source:Source)->Result<Option<(TitleException,String)>,String>{
    let Some(name)=release_spelling(&work.title)else{return Ok(None)};
    let words=title_words(&name);
    // "11:14" from 2003 reads like a date, and "9.1080p" can be episode 9.
    if words.len()>MAX_WORDS||!name.bytes().any(|b|b.is_ascii_alphabetic()){return Ok(None);}
    let named=words.len()>1&&words.iter().any(|word|word.len()>1&&word.bytes().all(|b|b.is_ascii_alphabetic()));
    let key=clean_title(&name);
    let anime=source==Source::AniDb;
    let strong=if anime{" - 05 [1080p].mkv".to_owned()}
        else if work.series{".S01E01.1080p.WEB.h264-GRP".to_owned()}
        else{format!(".{}.1080p.BluRay.x264-GRP",work.year)};
    let write=|name:&str,suffix:&str|if anime{format!("[Group] {}{suffix}",name.replace('.'," "))}
        else{format!("{name}{suffix}")};
    let mut exception=TitleException{words,year:work.year,series:work.series,bare:false};
    let mut misread=None;
    for (suffix,bare) in [(strong.as_str(),false),(".1080p.BluRay.x264-GRP",true)]{
        if bare&&(anime||!named){continue;}
        let raw=write(&name,suffix);
        let (Ok(read),Ok(expected))=(parse_title_canonical(&raw,false),
            parse_title_canonical(&write("Plain.Words",suffix),false))else{return Ok(None)};
        let same_title=clean_title(title_of(&read))==key;
        if same_title&&coordinates(&read)==coordinates(&expected){continue;}
        // "The Voice UK" is "The Voice" from the UK: the matcher uses both.
        if read.get("country")!=expected.get("country"){continue;}
        // An anime season in the title places the episode ("Title 2 - 05"), and
        // "Body.Cam.1080p" can be a CAM copy of "Body": a reading that is a
        // season or a title itself stands there.
        if anime&&(coordinates(&read)[0].is_some()||read.contains_key("year")){continue;}
        if (bare||anime)&&!same_title&&(title_of(&read).is_empty()||known(meta,title_of(&read))?){continue;}
        exception.bare|=bare;
        let Some(fixed)=parse_with_title_exception(&raw,&exception).map_err(err)?else{return Ok(None)};
        if clean_title(title_of(&fixed))!=key||coordinates(&fixed)!=coordinates(&expected){return Ok(None);}
        misread.get_or_insert_with(||title_of(&read).to_owned());
    }
    Ok(misread.map(|misread|(exception,misread)))
}
/// Returns whether the list changed.
pub fn learn(db:&Connection,meta:&Connection,work:&Work,source:Source)->Result<bool,String>{
    let Some((exception,misread))=exception_for(meta,work,source)?else{
        let Some(name)=release_spelling(&work.title)else{return Ok(false)};
        // The parser reads it right by now. Anime is checked with other names
        // ("- 05"), so it and the other sources say nothing about each other.
        return db.execute("DELETE FROM title_exceptions WHERE words=?1 AND year=?2 AND series=?3
            AND (source='anidb')=?4",
            params![title_words(&name).join(" "),work.year,work.series,source==Source::AniDb]).map(|n|n>0).map_err(err);
    };
    db.execute("INSERT INTO title_exceptions(words,year,series,title,bare,misread,source,updated_at)
        SELECT ?1,?2,?3,?4,?5,?6,?7,strftime('%s','now')
        WHERE (SELECT COUNT(*) FROM title_exceptions)<?8
        ON CONFLICT(words,year,series) DO UPDATE SET title=excluded.title,bare=excluded.bare,
            misread=excluded.misread,source=excluded.source,updated_at=excluded.updated_at
        WHERE source='tmdb' OR excluded.source<>'tmdb' AND (title<>excluded.title OR bare<>excluded.bare
            OR misread<>excluded.misread)",
        params![exception.words.join(" "),work.year,work.series,work.title,exception.bare,misread,source.name(),MAX_ROWS])
        .map(|n|n>0).map_err(err)
}
/// The known work a release name starts with, when the parser read another
/// title or an episode the name does not have.
pub fn misread_work(meta:&Connection,raw:&str,parsed:&Value)->Result<Option<Work>,String>{
    let leaf=raw.rsplit(['/','\\']).next().unwrap_or(raw);
    let words=title_words(leaf);
    let read=title_words(parsed["title"].as_str().unwrap_or_default());
    // The longest title first: "Fantasia 2000 (1999)" before "Fantasia".
    for count in (1..words.len().min(MAX_WORDS+1)).rev(){
        let boundary=match title_boundary(&words[count]){
            Some(boundary@(TitleBoundary::Year(_)|TitleBoundary::Episode))=>boundary,
            _=>continue,
        };
        let phantom=matches!(boundary,TitleBoundary::Year(_))
            &&parsed["episodes"].as_array().is_some_and(|list|!list.is_empty());
        if words[..count]==read[..]&&!phantom{return Ok(None);}
        for alias in crate::tantivy_search::title_aliases_exact(meta,&clean_title(&words[..count].join(" ")))?{
            let Some(is_series)=series(&alias.media_type)else{continue};
            let year=i64::from(alias.year);
            let fits=match boundary{
                TitleBoundary::Year(named)=>(named-year).abs()<=1,
                _=>is_series,
            };
            if fits&&release_spelling(&alias.title).is_some_and(|name|title_words(&name)==words[..count])
                &&popular(meta,&alias.imdb_id)?{
                return Ok(Some(Work{imdb_id:alias.imdb_id,title:alias.title,year,series:is_series}));
            }
        }
    }
    Ok(None)
}
fn tmdb_works(meta:&Connection,id:&str)->Vec<Work>{
    crate::tmdb::aliases_by_id(meta,id).into_iter().filter(|alias|alias.ordering==0)
        .map(|alias|Work{imdb_id:alias.imdb_id,title:alias.title,year:i64::from(alias.year),
            series:alias.category=="series"}).collect()
}
/// Checks works TMDB just answered with, before the match that asked for them
/// parses its release again.
pub fn check_tmdb(metadata:&Path,ids:&[&str])->Result<(),String>{
    let meta=crate::open_db(&metadata.to_path_buf()).map_err(err)?;
    let db=open(metadata)?;
    let mut changed=false;
    for id in ids{
        for work in tmdb_works(&meta,id){changed|=learn(&db,&meta,&work,Source::Tmdb)?;}
    }
    if changed{publish(&db)?;}
    Ok(())
}
/// The next titles of a source after `after`, and where the following batch starts.
fn next_works(meta:&Connection,source:Source,after:&str)->Result<(Vec<Work>,Option<String>),String>{
    let mut last=None;
    let mut works=Vec::new();
    match source{
        Source::Imdb=>{
            let ids=meta.prepare_cached("SELECT imdb_id FROM imdb_ratings WHERE imdb_id>?1 AND num_votes>=?2
                ORDER BY imdb_id LIMIT ?3").map_err(err)?
                .query_map(params![after,MIN_VOTES,SWEEP_BATCH],|row|row.get::<_,String>(0)).map_err(err)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
            for alias in crate::tantivy_search::titles_by_ids(meta,&ids)?{
                // Ordering 0 is the work's main title; translated ones come from real names.
                if let Some(is_series)=series(&alias.media_type).filter(|_|alias.ordering==0&&alias.year>0){
                    works.push(Work{imdb_id:alias.imdb_id,title:alias.title,year:i64::from(alias.year),series:is_series});
                }
            }
            last=ids.into_iter().last();
        },
        Source::AniDb=>{
            let mut rows=meta.prepare_cached("SELECT rowid,anidb_id,title FROM anidb_titles t WHERE rowid>?1
                AND (title_type='main' OR title_type='official' AND language='en')
                AND NOT EXISTS(SELECT 1 FROM anidb_movies m WHERE m.anidb_id=t.anidb_id)
                ORDER BY rowid LIMIT ?2").map_err(err)?;
            let mut rows=rows.query(params![after.parse::<i64>().unwrap_or(0),SWEEP_BATCH]).map_err(err)?;
            while let Some(row)=rows.next().map_err(err)?{
                last=Some(row.get::<_,i64>(0).map_err(err)?.to_string());
                works.push(Work{imdb_id:String::new(),title:row.get(2).map_err(err)?,year:0,series:true});
            }
        },
        // The table grows as titles are searched: a work read again is checked again.
        Source::Tmdb=>{
            let (read_at,id)=after.split_once(' ').unwrap_or(("0",""));
            let mut rows=meta.prepare_cached("SELECT imdb_id,fetched_at FROM tmdb.works
                WHERE (fetched_at,imdb_id)>(?1,?2) ORDER BY fetched_at,imdb_id LIMIT ?3").map_err(err)?;
            let mut rows=rows.query(params![read_at.parse::<i64>().unwrap_or(0),id,SWEEP_BATCH]).map_err(err)?;
            while let Some(row)=rows.next().map_err(err)?{
                let id:String=row.get(0).map_err(err)?;
                last=Some(format!("{} {id}",row.get::<_,i64>(1).map_err(err)?));
                works.extend(tmdb_works(meta,&id));
            }
        },
        Source::Release=>{},
    }
    Ok((works,last))
}
/// Checks the next titles of a source: all of them once for each build and
/// metadata refresh. Returns whether the list changed and whether titles remain.
fn sweep(db:&mut Connection,meta:&Connection,source:Source)->Result<(bool,bool),String>{
    let refreshed:Option<String>=meta.query_row("SELECT updated_at FROM metadata_state WHERE source='full_refresh'",
        [],|row|row.get(0)).optional().map_err(err)?;
    let Some(refreshed)=refreshed else{return Ok((false,false))};
    let generation=format!("{}:{refreshed}",option_env!("MATCHLAB_BUILD_SHA").unwrap_or("dev"));
    let after:String=db.query_row("SELECT after FROM title_sweep WHERE source=?1 AND generation=?2",
        [source.name(),&generation],|row|row.get(0)).optional().map_err(err)?.unwrap_or_default();
    let (works,Some(last))=next_works(meta,source,&after)?else{return Ok((false,false))};
    let tx=db.transaction().map_err(err)?;
    let mut changed=false;
    for work in &works{changed|=learn(&tx,meta,work,source)?;}
    tx.execute("INSERT OR REPLACE INTO title_sweep VALUES(?1,?2,?3)",params![source.name(),generation,last]).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok((changed,true))
}
/// Whether the titles were checked once, by any build or metadata: AniDB's are
/// checked after all of IMDb's. TMDB's table starts empty and fills with use.
fn filled(db:&Connection)->bool{
    db.query_row("SELECT 1 FROM title_sweep WHERE source='anidb'",[],|_|Ok(())).is_ok()
}
/// Loads the saved list. Returns whether matching should wait for the first one;
/// a list that cannot be opened is not waited for.
pub fn load_or_wait(metadata:&Path)->bool{
    open(metadata).and_then(|db|{publish(&db)?;Ok(!filled(&db))}).unwrap_or_else(|error|{
        tracing::warn!(%error,"title exception list not loaded");
        false
    })
}
/// `round_done` is called after every round, also one that failed.
pub fn start(metadata:PathBuf,round_done:impl Fn()+Send+'static){
    let worker=std::thread::Builder::new().name("matchlab-title-exceptions".into()).spawn(move||{
        loop{
            let result=(||->Result<bool,String>{
                let mut db=open(&metadata)?;
                // Every round, so a list saved before an error is not left unused.
                publish(&db)?;
                // Matching waits for the first list, so nothing is slowed down by it.
                let pause=Duration::from_millis(if filled(&db){100}else{0});
                let mut changed=false;
                for source in [Source::Imdb,Source::AniDb,Source::Tmdb]{
                    if source==Source::Tmdb&&!crate::tmdb::enabled(){continue;}
                    loop{
                        // Opened for each batch: a refresh replaces the file.
                        let meta=crate::open_db(&metadata).map_err(err)?;
                        let (added,more)=sweep(&mut db,&meta,source)?;
                        drop(meta);
                        changed|=added;
                        if !more{break;}
                        std::thread::sleep(pause);
                    }
                }
                // Once per round: each new list empties the parse cache.
                if changed{publish(&db)?;}
                Ok(changed)
            })();
            match result{
                Ok(true)=>tracing::info!("title exception list updated"),
                Ok(false)=>{},
                Err(error)=>tracing::warn!(%error,"title exception check will be retried"),
            }
            round_done();
            std::thread::sleep(Duration::from_secs(300));
        }
    });
    if let Err(error)=worker{tracing::warn!(%error,"failed to start title exception check");}
}
pub fn publish(db:&Connection)->Result<(),String>{
    // TMDB's terms allow storing its data for at most six months.
    db.execute("DELETE FROM title_exceptions WHERE source='tmdb' AND updated_at<strftime('%s','now')-?1",
        [crate::tmdb::KEEP_SECONDS]).map_err(err)?;
    let rows=db.prepare("SELECT words,title,year,series,bare,misread,source FROM title_exceptions
        WHERE source<>'tmdb' OR ?1 ORDER BY updated_at DESC,words").map_err(err)?
        .query_map([crate::tmdb::enabled()],|row|Ok((TitleException{
            words:row.get::<_,String>(0)?.split(' ').map(str::to_owned).collect(),
            year:row.get(2)?,series:row.get(3)?,bare:row.get(4)?,
        },json!({"title":row.get::<_,String>(1)?,"year":row.get::<_,Option<i64>>(2)?.filter(|year|*year>0),
            "type":if row.get(3)?{"series"}else{"movie"},"misread_as":row.get::<_,String>(5)?,
            "source":row.get::<_,String>(6)?})))).map_err(err)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(err)?;
    if let Ok(mut status)=STATUS.lock(){
        *status=json!({"titles":rows.len(),"latest":rows.iter().take(50).map(|(_,shown)|shown).collect::<Vec<_>>()});
    }
    matchlab_parser::install_title_exceptions(rows.into_iter().map(|(item,_)|item).collect());
    Ok(())
}
/// `GET /api/title-exceptions`: the number of titles and the latest 50.
pub async fn status()->axum::Json<Value>{
    axum::Json(STATUS.lock().map(|status|status.clone()).unwrap_or_default())
}

#[cfg(test)]
mod tests{
    use super::*;
    fn metadata()->Connection{
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(imdb_id TEXT,title TEXT,clean_title TEXT,year INTEGER,category TEXT,
                region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,title_type TEXT,language TEXT);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anidb_movies(anidb_id TEXT PRIMARY KEY);
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,record_count INTEGER);
            INSERT INTO metadata_state VALUES('full_refresh','1',1);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,average_rating REAL,num_votes INTEGER);").unwrap();
        for (id,title,year,kind,votes) in [
            ("tt0000001","Body Cam",2020,"movie",9000),("tt0000002","Body",2015,"movie",9000),
            ("tt0000003","12 Years a Slave",2013,"movie",9000),("tt0000004","Web Therapy",2011,"tvSeries",9000),
            ("tt0000005","Open Season 3",2010,"movie",9000),("tt0000006","Inception",2010,"movie",9000),
            ("tt0000007","Stan Against Evil",2016,"tvSeries",9),
            ("tt0000008","9",2009,"movie",9000),("tt0000009","11:14",2003,"movie",9000)]{
            db.execute("INSERT INTO titles VALUES(?1,?2,?3,?4,?5,NULL,1,0,?6)",
                params![id,title,clean_title(title),year,if kind=="movie"{"movie"}else{"series"},kind]).unwrap();
            db.execute("INSERT INTO imdb_ratings VALUES(?1,8.0,?2)",params![id,votes]).unwrap();
        }
        db
    }
    fn learner()->Connection{
        let db=Connection::open_in_memory().unwrap();
        init(&db).unwrap();
        db
    }
    fn all(db:&mut Connection,meta:&Connection,source:Source)->bool{
        let mut changed=false;
        loop{match sweep(db,meta,source).unwrap(){(_,false)=>return changed,(added,_)=>changed|=added}}
    }
    fn listed(db:&Connection)->Vec<(String,bool)>{
        db.prepare("SELECT words,bare FROM title_exceptions ORDER BY words").unwrap()
            .query_map([],|row|Ok((row.get(0)?,row.get(1)?))).unwrap().map(Result::unwrap).collect()
    }
    #[test]
    fn sweep_lists_only_known_titles_the_parser_misreads(){
        let (meta,mut db)=(metadata(),learner());
        assert!(all(&mut db,&meta,Source::Imdb));
        // "Body.Cam.1080p" stays a CAM copy of "Body"; 12 years is no episode.
        assert_eq!(listed(&db),[("12 years a slave".to_owned(),true),("body cam".to_owned(),false),
            ("open season 3".to_owned(),true),("web therapy".to_owned(),false)]);
        assert!(!all(&mut db,&meta,Source::Imdb),"nothing new");
        // A refresh brings a new title and is checked again.
        meta.execute_batch("UPDATE metadata_state SET updated_at='2';
            UPDATE imdb_ratings SET num_votes=5000 WHERE imdb_id='tt0000007';").unwrap();
        assert!(all(&mut db,&meta,Source::Imdb));
        assert_eq!(listed(&db).len(),5);
    }
    #[test]
    fn anime_titles_keep_a_season_the_parser_reads(){
        let (meta,mut db)=(metadata(),learner());
        for (id,title) in [("1","Friendly Uncut"),("2","Plain Show 2"),("3","Plain Show"),("4","Ordinary Name")]{
            meta.execute("INSERT INTO anidb_titles VALUES(?1,?2,?3,'main','x-jat')",params![id,title,clean_title(title)]).unwrap();
        }
        assert!(all(&mut db,&meta,Source::AniDb));
        assert_eq!(listed(&db).into_iter().map(|(words,_)|words).collect::<Vec<_>>(),["friendly uncut"]);
    }
    #[test]
    fn a_number_that_starts_a_known_film_is_no_episode(){
        let meta=metadata();
        for (title,left) in [("12 Years a Slave",json!([])),("12 Unknown Words",json!([12]))]{
            let mut parsed=json!({"title":title,"seasons":[],"episodes":[12]});
            crate::drop_title_number_episode(&meta,&mut parsed).unwrap();
            assert_eq!(parsed["episodes"],left,"{title}");
        }
    }
    #[test]
    fn a_right_reading_removes_only_what_was_checked_the_same_way(){
        let (meta,db)=(metadata(),learner());
        let work=Work{imdb_id:String::new(),title:"Plain Show".into(),year:0,series:true};
        db.execute("INSERT INTO title_exceptions VALUES('plain show',0,1,'Plain Show',0,'Plain','anidb',0)",[]).unwrap();
        assert!(!learn(&db,&meta,&work,Source::Tmdb).unwrap());
        assert!(learn(&db,&meta,&work,Source::AniDb).unwrap());
    }
    #[test]
    fn a_work_tmdb_brings_later_is_checked_then(){
        let (meta,mut db)=(metadata(),learner());
        meta.execute_batch("ATTACH ':memory:' AS tmdb;
            CREATE TABLE tmdb.works(imdb_id TEXT PRIMARY KEY,series INTEGER,year INTEGER,max_season INTEGER,fetched_at INTEGER);
            CREATE TABLE tmdb.titles(imdb_id TEXT,title TEXT,clean_title TEXT,original INTEGER,ordering INTEGER);
            INSERT INTO tmdb.works VALUES('tt0000020',0,2022,0,100);
            INSERT INTO tmdb.titles VALUES('tt0000020','Ordinary Name','ordinaryname',1,0);").unwrap();
        assert!(!all(&mut db,&meta,Source::Tmdb));
        assert!(!filled(&db));
        all(&mut db,&meta,Source::AniDb);
        meta.execute_batch("INSERT INTO tmdb.works VALUES('tt0000021',0,2023,0,200);
            INSERT INTO tmdb.titles VALUES('tt0000021','Friendly Uncut','friendlyuncut',1,0);").unwrap();
        assert!(all(&mut db,&meta,Source::Tmdb));
        assert_eq!(listed(&db).into_iter().map(|(words,_)|words).collect::<Vec<_>>(),["friendly uncut"]);
    }
    #[test]
    fn a_real_release_name_is_checked_against_metadata(){
        let meta=metadata();
        let work=|raw:&str|misread_work(&meta,raw,&Value::Object(parse_title_canonical(raw,false).unwrap())).unwrap()
            .map(|work|work.imdb_id);
        assert_eq!(work("Films/Body.Cam.2020.1080p.WEB-DL.x264-GRP.mkv").as_deref(),Some("tt0000001"));
        assert_eq!(work("Web.Therapy.S02E04.720p.HDTV.x264-GRP").as_deref(),Some("tt0000004"));
        for raw in ["Inception.2010.1080p.BluRay.x264-GRP","Body.2015.1080p.WEB.x264-GRP",
            "Body.Cam.1080p.WEB.x264-GRP","Body.Cam.1999.1080p.WEB.x264-GRP",
            "Stan.Against.Evil.S01E01.1080p.WEB.h264-GRP"]{
            assert_eq!(work(raw),None,"{raw}");
        }
    }
}
