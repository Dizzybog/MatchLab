//! Native IMDb metadata ingestion. Accepts locally downloaded IMDb TSV/TSV.GZ files.
//! Builds a staging SQLite database and publishes it only after a complete import.
use std::{error::Error,fs::{self,File},io::{Read,BufReader},path::Path,time::{SystemTime,UNIX_EPOCH,Instant}};
use rusqlite::{params,Connection};
use crate::imdb_matcher::clean_title as clean;

fn reader(path:&Path)->Result<csv::Reader<Box<dyn Read>>,Box<dyn Error>>{
    let file=File::open(path)?;
    let input:Box<dyn Read>=if path.extension().is_some_and(|e|e=="gz"){
        Box::new(flate2::read::GzDecoder::new(BufReader::new(file)))
    }else{Box::new(BufReader::new(file))};
    Ok(csv::ReaderBuilder::new().delimiter(b'\t').quoting(false).flexible(true).from_reader(input))
}
fn log_progress(source:&str,processed:u64,started:Instant){
    let elapsed=started.elapsed().as_secs_f64().max(0.001);
    tracing::info!(source,processed,elapsed_seconds=elapsed,rows_per_second=(processed as f64/elapsed).round() as u64,"metadata import progress");
}
fn col(headers:&csv::StringRecord,name:&str)->Result<usize,Box<dyn Error>>{
    headers.iter().position(|h|h==name).ok_or_else(||format!("missing TSV header: {name}").into())
}

/// Only individual, syntactically valid IMDb title IDs may enter the anime
/// crosswalk. Anime-Lists deliberately permits comma-separated movie IDs.
pub(crate) fn valid_imdb_id(value:&str)->bool{
    value.strip_prefix("tt").is_some_and(|digits|
        (7..=10).contains(&digits.len()) && digits.bytes().all(|byte|byte.is_ascii_digit()))
}
// Import-time mapping overrides need an AniDB-id lookup. Create this index
// immediately before Anime-Lists ingestion, not during the IMDb title load.
fn prepare_episode_import_index(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("CREATE INDEX IF NOT EXISTS episode_lookup_idx
        ON episode_map(anidb_id,anidb_season,start,end);")
}

// The remaining secondary indexes serve relational lookups and Tantivy's
// AniDB alias join. Build them in the disposable staging database after bulk
// inserts, and before ANALYZE / integrity verification / index publication.
fn finish_relational_indexes(db:&Connection)->rusqlite::Result<()>{
    db.execute_batch("
        CREATE INDEX IF NOT EXISTS anime_series_by_anidb
            ON anime_series_map(anidb_id);
        CREATE INDEX IF NOT EXISTS episode_by_tvdb
            ON episode_map(tvdb_id,tvdb_season,offset,start);
        CREATE INDEX IF NOT EXISTS episode_by_anidb_order
            ON episode_map(anidb_id,tvdb_season,offset,start);")
}

// Standalone 'import-imdb' keeps a fully indexed database. The full refresh
// pipeline delays secondary index building until after each data source.
pub fn import_imdb(target:&Path,basics:&Path,akas:&Path,episodes:&Path)->Result<u64,Box<dyn Error>>{
    import_imdb_with_index_plan(target,basics,akas,episodes,true,None)
}
/// IMDb IDs with at least one rating vote. Without a ratings file, none.
fn voted_ids(ratings:Option<&Path>)->Result<std::collections::HashSet<String>,Box<dyn Error>>{
    let mut voted=std::collections::HashSet::new();
    let Some(ratings)=ratings else{return Ok(voted)};
    let mut input=reader(ratings)?;
    let headers=input.headers()?.clone();
    let (id,votes)=(col(&headers,"tconst")?,col(&headers,"numVotes")?);
    for row in input.records(){
        let r=row?;
        if r.len()!=headers.len(){continue;}
        if r.get(votes).and_then(|v|v.parse::<i64>().ok()).is_some_and(|v|v>0){
            voted.insert(r.get(id).unwrap_or("").to_owned());
        }
    }
    Ok(voted)
}
/// Films and series are always imported. Shorts, videos and single episodes
/// are imported only when IMDb users have voted on them.
fn imported_type(kind:&str,voted:bool)->bool{
    matches!(kind,"movie"|"tvMovie"|"tvSpecial"|"tvSeries"|"tvMiniSeries")
        || (voted && matches!(kind,"short"|"tvShort"|"video"|"tvEpisode"))
}
fn import_imdb_with_index_plan(
    target:&Path,basics:&Path,akas:&Path,episodes:&Path,complete_indexes:bool,
    ratings:Option<&Path>,
)->Result<u64,Box<dyn Error>>{
    let voted=voted_ids(ratings)?;
    let parent=target.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stamp=SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let stage=parent.join(format!(".matchlab-{}-{stamp}.sqlite3",std::process::id()));
    let result=(||->Result<u64,Box<dyn Error>>{
        let mut db=Connection::open(&stage)?;
        db.execute_batch("PRAGMA journal_mode=DELETE;
            CREATE TABLE titles(imdb_id TEXT NOT NULL,title TEXT NOT NULL,clean_title TEXT NOT NULL,
                year INTEGER NOT NULL,category TEXT NOT NULL,region TEXT,
                original INTEGER NOT NULL DEFAULT 0,ordering INTEGER NOT NULL DEFAULT 0,
                type TEXT NOT NULL DEFAULT '',
                PRIMARY KEY(imdb_id,clean_title,year,region,ordering));
            CREATE TABLE seasons(imdb_id TEXT PRIMARY KEY,max_season INTEGER NOT NULL);
            CREATE TABLE imdb_ratings(imdb_id TEXT PRIMARY KEY,num_votes INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE season_episodes(imdb_id TEXT NOT NULL,season INTEGER NOT NULL,
                episode_count INTEGER NOT NULL,max_episode INTEGER NOT NULL,
                PRIMARY KEY(imdb_id,season));
            CREATE TABLE anime_ids(group_id TEXT NOT NULL,type TEXT NOT NULL,value TEXT NOT NULL,
                PRIMARY KEY(group_id,type,value));
            CREATE TABLE anime_series_map(imdb_id TEXT NOT NULL,anidb_id TEXT NOT NULL,
                tvdb_id TEXT NOT NULL DEFAULT '',trakt_season INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE episode_map(anidb_id TEXT NOT NULL,tvdb_id TEXT NOT NULL,
                anidb_season INTEGER NOT NULL,tvdb_season INTEGER NOT NULL,
                start INTEGER NOT NULL,end INTEGER NOT NULL,offset INTEGER NOT NULL DEFAULT 0,
                map TEXT NOT NULL DEFAULT '');
            CREATE TABLE anidb_titles(anidb_id TEXT NOT NULL,title TEXT NOT NULL,
                clean_title TEXT NOT NULL,title_type TEXT NOT NULL,language TEXT NOT NULL,
                PRIMARY KEY(anidb_id,clean_title,title_type,language));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT NOT NULL,row_count INTEGER NOT NULL);")?;
        let tx=db.transaction()?;
        let mut count=0u64;
        {
            let mut input=reader(basics)?;
            let h=input.headers()?.clone();
            let mut malformed_rows=0u64;
            let (id,kind,primary,original,year)=(col(&h,"tconst")?,col(&h,"titleType")?,
                col(&h,"primaryTitle")?,col(&h,"originalTitle")?,col(&h,"startYear")?);
            let mut insert=tx.prepare_cached("INSERT OR IGNORE INTO titles VALUES(?1,?2,?3,?4,?5,'',?6,0,?7)")?;
            let started=Instant::now();
            let mut processed=0u64;
            tracing::info!(source="imdb_basics","metadata import started");
            for row in input.records(){
                processed+=1;
                if processed%1_000_000==0{log_progress("imdb_basics",processed,started);}
                let r=row?;
                if r.len()!=h.len() {
                    malformed_rows+=1;
                    continue;
                }
                let t=r.get(kind).unwrap_or("");
                let id=r.get(id).unwrap_or("");
                if !imported_type(t,voted.contains(id)){continue}
                let yr=r.get(year).unwrap_or("").parse::<i32>().unwrap_or(0);
                let category=if t=="tvSeries"||t=="tvMiniSeries"{"series"}else{"movie"};
                let primary_title=r.get(primary).unwrap_or("");
                for (title,is_original) in [(primary_title,0),(r.get(original).unwrap_or(""),1)]{
                    // IMDb frequently repeats the primary title verbatim as
                    // originalTitle. The second row would be ignored by the
                    // existing composite PK, but normalization and a SQLite
                    // INSERT were still executed for every duplicate.
                    if is_original==1 && title==primary_title {continue;}
                    let key=clean(title);
                    if !key.is_empty(){
                        insert.execute(params![id,title,key,yr,category,is_original,t])?;
                    }
                }
                count+=1;
            }
            if malformed_rows>0 {tracing::debug!(source="imdb_basics",malformed_rows,"skipped malformed metadata TSV records");}
            log_progress("imdb_basics",processed,started);
        }
        if count==0{return Err("IMDb basics contained no supported titles".into())}
        {
            let mut input=reader(akas)?;
            let h=input.headers()?.clone();
            let mut malformed_rows=0u64;
            let (id,ordering,title,region,original)=(col(&h,"titleId")?,col(&h,"ordering")?,
                col(&h,"title")?,col(&h,"region")?,col(&h,"isOriginalTitle")?);
            let mut insert=tx.prepare_cached("INSERT OR IGNORE INTO titles
                SELECT imdb_id,?2,?3,year,category,?4,?5,?6,type FROM titles
                WHERE imdb_id=?1 AND ordering=0 AND region='' LIMIT 1")?;
            let started=Instant::now();
            let mut processed=0u64;
            tracing::info!(source="imdb_akas","metadata import started");
            for row in input.records(){
                processed+=1;
                if processed%1_000_000==0{log_progress("imdb_akas",processed,started);}
                let r=row?;
                if r.len()!=h.len() {
                    malformed_rows+=1;
                    continue;
                }
                let title=r.get(title).unwrap_or("");
                let key=clean(title);
                if key.is_empty(){continue}
                let reg=r.get(region).unwrap_or("");
                let reg=if reg==r"\N"{""}else{reg};
                let (id,is_original)=(r.get(id).unwrap_or(""),i32::from(r.get(original)==Some("1")));
                let ordering=r.get(ordering).unwrap_or("0").parse::<i64>().unwrap_or(0);
                insert.execute(params![id,title,key,reg,is_original,ordering])?;
                // Releases spell Cyrillic, Greek and Korean titles in Latin letters,
                // and not always the way IMDb's own Latin akas do ("Konec" vs "Konets").
                for latin in crate::title_normalization::latin_romanizations(title){
                    let latin_key=clean(&latin);
                    if !latin_key.is_empty() && latin_key!=key{
                        insert.execute(params![id,latin,latin_key,reg,is_original,ordering])?;
                    }
                }
            }
            if malformed_rows>0 {tracing::debug!(source="imdb_akas",malformed_rows,"skipped malformed metadata TSV records");}
            log_progress("imdb_akas",processed,started);
        }
        {
            let mut input=reader(episodes)?;
            let h=input.headers()?.clone();
            let mut malformed_rows=0u64;
            let mut outlier_episode_rows=0u64;
            let (parent,season,episode)=(col(&h,"parentTconst")?,col(&h,"seasonNumber")?,col(&h,"episodeNumber")?);
            let mut insert=tx.prepare_cached("INSERT INTO seasons(imdb_id,max_season)
                SELECT ?1,?2 WHERE EXISTS(SELECT 1 FROM titles
                WHERE imdb_id=?1 AND type IN ('tvSeries','tvMiniSeries'))
                ON CONFLICT(imdb_id) DO UPDATE SET max_season=max(max_season,excluded.max_season)")?;
            let mut insert_episode=tx.prepare_cached("INSERT INTO season_episodes(imdb_id,season,episode_count,max_episode)
                SELECT ?1,?2,1,?3 WHERE EXISTS(SELECT 1 FROM titles
                WHERE imdb_id=?1 AND type IN ('tvSeries','tvMiniSeries'))
                ON CONFLICT(imdb_id,season) DO UPDATE SET
                    episode_count=episode_count+1,
                    max_episode=max(max_episode,excluded.max_episode)")?;
            let started=Instant::now();
            let mut processed=0u64;
            tracing::info!(source="imdb_episodes","metadata import started");
            for row in input.records(){
                processed+=1;
                if processed%1_000_000==0{log_progress("imdb_episodes",processed,started);}
                let r=row?;
                if r.len()!=h.len() {
                    malformed_rows+=1;
                    continue;
                }
                let se=r.get(season).unwrap_or("").parse::<i64>().unwrap_or(0);
                if se>9999{
                    outlier_episode_rows+=1;
                    continue;
                }
                if se>0{
                    let parent_id=r.get(parent).unwrap_or("");
                    insert.execute(params![parent_id,se])?;
                    let ep=r.get(episode).unwrap_or("").parse::<i64>().unwrap_or(0);
                    // IMDb episode numbers are user-contributed and can include
                    // extreme outliers. StremThru's SID supports at most 99999.
                    // Skip the bad observation, not the other episodes in its season.
                    if ep>99999{outlier_episode_rows+=1;}
                    else if ep>0{insert_episode.execute(params![parent_id,se,ep])?;}
                }
            }
            if malformed_rows>0 {tracing::debug!(source="imdb_episodes",malformed_rows,"skipped malformed metadata TSV records");}
            if outlier_episode_rows>0{
                tracing::debug!(source="imdb_episodes",outlier_episode_rows,
                    "ignored episode coordinates outside SID bounds");
            }
            log_progress("imdb_episodes",processed,started);
        }
        let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
        tx.execute("INSERT INTO metadata_state VALUES('imdb',?1,?2)",params![now,count])?;
        // Do not mark full_refresh: anime datasets must also be imported and validated.
        tx.commit()?;
        if complete_indexes {
            // The standalone CLI still produces a complete relational index
            // layout, despite having no anime rows yet.
            prepare_episode_import_index(&db)?;
            finish_relational_indexes(&db)?;
            db.execute_batch("ANALYZE;")?;
        }
        drop(db);
        fs::rename(&stage,target)?;
        Ok(count)
    })();
    if result.is_err(){let _=fs::remove_file(&stage);}
    result
}

/// Import IMDb title.ratings.tsv.gz into the staging SQLite database.
pub fn import_ratings(db_path:&Path,ratings:&Path)->Result<u64,Box<dyn Error>>{
    let mut db=Connection::open(db_path)?;
    let tx=db.transaction()?;
    let mut input=reader(ratings)?;
    let headers=input.headers()?.clone();
    let (id,votes)=(col(&headers,"tconst")?,col(&headers,"numVotes")?);
    let mut insert=tx.prepare_cached("INSERT OR REPLACE INTO imdb_ratings(imdb_id,num_votes)
        SELECT ?1,?2 WHERE EXISTS(SELECT 1 FROM titles WHERE imdb_id=?1)")?;
    let mut count=0u64;
    for row in input.records(){
        let r=row?;
        if r.len()!=headers.len(){continue;}
        let Some(votes)=r.get(votes).and_then(|v|v.parse::<i64>().ok()) else {continue};
        if votes<0{continue;}
        count+=insert.execute(params![r.get(id).unwrap_or(""),votes])? as u64;
    }
    drop(insert);
    if count==0{return Err("IMDb ratings contained no matching titles".into());}
    let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
    tx.execute("INSERT OR REPLACE INTO metadata_state VALUES('imdb_ratings',?1,?2)",
        params![now,count])?;
    tx.commit()?;
    Ok(count)
}

/// Import a locally downloaded animeApi v3 TSV into an existing staging database.
/// Never publish a partially imported anime dataset.
pub fn import_animeapi(db_path:&Path,source:&Path)->Result<u64,Box<dyn Error>>{
    let mut db=Connection::open(db_path)?;
    let tx=db.transaction()?;
    let mut input=reader(source)?;
    let headers=input.headers()?.clone();
            let mut malformed_rows=0u64;
    let imdb=col(&headers,"imdb")?;
    let anidb=col(&headers,"anidb")?;
    let tvdb=col(&headers,"thetvdb")?;
    let trakt=col(&headers,"trakt_season")?;
    let mut links=tx.prepare_cached("INSERT OR IGNORE INTO anime_series_map VALUES(?1,?2,?3,?4)")?;
    let mut identities=tx.prepare_cached("INSERT OR IGNORE INTO anime_ids VALUES(?1,?2,?3)")?;
    let mut count=0u64;
    let started=Instant::now();
            let mut processed=0u64;
            tracing::info!(source="animeapi","metadata import started");
            for row in input.records(){
                processed+=1;
                if processed%1_000_000==0{log_progress("animeapi",processed,started);}
        let r=row?;
                if r.len()!=headers.len() {
                    malformed_rows+=1;
                    continue;
                }
        let id=r.get(imdb).unwrap_or("").trim();
        let aid=r.get(anidb).unwrap_or("").trim();
        if !valid_imdb_id(id) || aid.parse::<u64>().unwrap_or(0)==0 {continue;}
        let tv=r.get(tvdb).unwrap_or("").trim();
        let tv=if tv.parse::<u64>().unwrap_or(0)>0 {tv}else{""};
        let may_invalid=headers.iter().position(|h|h=="trakt_may_invalid")
            .and_then(|i|r.get(i)).is_some_and(|v|v.eq_ignore_ascii_case("true"));
        let season=if may_invalid {0}else{r.get(trakt).unwrap_or("").parse::<i64>().unwrap_or(0)};
        links.execute(params![id,aid,tv,season])?;
        identities.execute(params![id,"anidb",aid])?;
        for (column,source) in [("thetvdb","tvdb"),("myanimelist","mal"),
            ("anilist","anilist"),("kitsu","kitsu")]{
            if let Some(value)=headers.iter().position(|h|h==column).and_then(|i|r.get(i)){
                let value=value.trim();
                if !value.is_empty() && value!="0" && value!="unknown"{
                    identities.execute(params![id,source,value])?;
                }
            }
        }
        count+=1;
    }
    drop(links);
    drop(identities);
    if malformed_rows>0 {tracing::debug!(source="animeapi",malformed_rows,"skipped malformed metadata TSV records");}
            log_progress("animeapi",processed,started);
    if count==0{return Err("animeApi contained no valid IMDb/AniDB links".into());}
    let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
    tx.execute("INSERT OR REPLACE INTO metadata_state VALUES('animeapi',?1,?2)",
        params![now,count])?;
    tx.commit()?;
    Ok(count)
}

/// Import AniDB's official compressed title aliases into an existing staging DB.
/// The XML is processed incrementally to keep memory usage bounded.
pub fn import_anidb_titles(db_path:&Path,source:&Path)->Result<u64,Box<dyn Error>>{
    use quick_xml::{Reader,events::Event};
    let file=File::open(source)?;
    let input:Box<dyn Read>=if source.extension().is_some_and(|e|e=="gz"){
        Box::new(flate2::read::GzDecoder::new(BufReader::new(file)))
    }else{Box::new(BufReader::new(file))};
    // Text is not trimmed per event: quick-xml delivers "Sun &amp; Moon" as
    // the text "Sun ", a reference and the text " Moon". Trimming each piece
    // would give "Sun&Moon"; the whole title is trimmed once instead.
    let mut xml=Reader::from_reader(BufReader::new(input));
    let mut db=Connection::open(db_path)?;
    let tx=db.transaction()?;
    let mut insert=tx.prepare_cached("INSERT OR IGNORE INTO anidb_titles VALUES(?1,?2,?3,?4,?5)")?;
    let mut buf=Vec::new();
    let mut anime_id=String::new();
    let mut title_type=String::new();
    let mut language=String::new();
    let mut inside_title=false;
    let mut title_text=String::new();
    let mut count=0u64;
    let started=Instant::now();
    tracing::info!(source="anidb_titles","metadata import started");
    loop {
        match xml.read_event_into(&mut buf)? {
            Event::Start(ref e) if e.name().as_ref()==b"anime"=>{
                anime_id.clear();
                for attr in e.attributes().flatten(){
                    if attr.key.as_ref()==b"aid"{
                        anime_id=attr.unescape_value()?.into_owned();
                    }
                }
            },
            Event::Start(ref e) if e.name().as_ref()==b"title"=>{
                inside_title=true;
                title_text.clear();
                title_type.clear();
                language.clear();
                for attr in e.attributes().flatten(){
                    let key=attr.key.as_ref();
                    let value=attr.unescape_value()?.into_owned();
                    if key==b"type"{title_type=value;}
                    else if key==b"lang" || key==b"xml:lang"{language=value;}
                }
            },
            Event::Text(ref e) if inside_title=>{
                let decoded=String::from_utf8_lossy(e.as_ref());
                title_text.push_str(&quick_xml::escape::unescape(&decoded)?);
            },
            // "&amp;", "&#38;": one title, not two ("Pocket Monsters Sun &
            // Moon" was stored as "Pocket Monsters Sun" and "Moon").
            Event::GeneralRef(ref e) if inside_title=>{
                if let Some(character)=e.resolve_char_ref()?{
                    title_text.push(character);
                }else{
                    let name=String::from_utf8_lossy(e.as_ref()).into_owned();
                    match quick_xml::escape::resolve_predefined_entity(&name) {
                        Some(resolved)=>title_text.push_str(resolved),
                        None=>{title_text.push('&');title_text.push_str(&name);title_text.push(';');},
                    }
                }
            },
            Event::End(ref e) if e.name().as_ref()==b"title"=>{
                inside_title=false;
                let title=title_text.trim();
                let key=clean(title);
                if anime_id.parse::<u64>().unwrap_or(0)>0 && !key.is_empty()
                    && matches!(title_type.as_str(),"main"|"official"|"syn"|"synonym"|"short"){
                    insert.execute(params![anime_id,title,key,title_type,language])?;
                    count+=1;
                    if count%100_000==0{log_progress("anidb_titles",count,started);}
                }
            },
            Event::End(ref e) if e.name().as_ref()==b"anime"=>anime_id.clear(),
            Event::Eof=>break,
            _=>{}
        }
        buf.clear();
    }
    log_progress("anidb_titles",count,started);
    drop(insert);
    if count==0{return Err("AniDB titles contained no usable aliases".into());}
    let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
    tx.execute("INSERT OR REPLACE INTO metadata_state VALUES('anidb_titles',?1,?2)",
        params![now,count])?;
    tx.commit()?;
    Ok(count)
}

/// Stream Anime-Lists mappings into the existing staging database.
/// Explicit XML mapping entries are retained; AniBridge refinement and
/// implicit part-boundary inference are handled separately.
pub fn import_animelists(db_path:&Path,source:&Path)->Result<u64,Box<dyn Error>>{
    import_animelists_reader(db_path,BufReader::new(File::open(source)?))
}

/// Version of the metadata pipeline: episode mappings (Anime-Lists, AniBridge,
/// generic inference) and title keys (v2: non-Latin-only titles are kept). A stable fingerprint in metadata_state lets the startup
/// scheduler rebuild an older volume once when this pipeline changes,
/// without redownloading the catalog on every image upgrade or restart.
pub(crate) const MAPPING_PIPELINE_REVISION:&str="native-script-title-keys-v2";
pub(crate) fn bundled_animelists_override_marker()->String{
    let mut hash=0xcbf29ce484222325u64;
    for byte in MAPPING_PIPELINE_REVISION.as_bytes()
        .iter().chain(b"generic-implicit-animelists-v1") {
        hash=(hash^u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    format!("animelists_override_{hash:016x}")
}
fn import_animelists_reader<R:std::io::BufRead>(
    db_path:&Path,source:R,
)->Result<u64,Box<dyn Error>>{
    use quick_xml::{Reader,events::Event};
    use rusqlite::OptionalExtension;
    let mut xml=Reader::from_reader(source);
    xml.config_mut().trim_text(true);
    let mut db=Connection::open(db_path)?;
    let tx=db.transaction()?;
    let mut insert=tx.prepare_cached("INSERT INTO episode_map VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?;
    let mut links=tx.prepare_cached("INSERT OR IGNORE INTO anime_series_map VALUES(?1,?2,?3,0)")?;
    // Anime-Lists marks a film with tvdbid="movie": the only evidence that an
    // AniDB work without an IMDb title is a movie.
    tx.execute_batch("CREATE TABLE IF NOT EXISTS anidb_movies(anidb_id TEXT PRIMARY KEY)")?;
    let mut movies=tx.prepare_cached("INSERT OR IGNORE INTO anidb_movies VALUES(?1)")?;
    let mut buf=Vec::new();
    let (mut aid,mut tvdb,mut imdb)=(String::new(),String::new(),String::new());
    let mut last_parts:std::collections::HashMap<(String,i64),(String,i64)>=std::collections::HashMap::new();
    let mut valid=false;
    let mut pending:Option<(i64,i64,i64,i64,i64,String)>=None;
    let mut count=0u64;
    let mut invalid_imdb_ids=0u64;
    let mut multi_imdb_entries=0u64;
    let started=Instant::now();
    let mut last_logged=0u64;
    let source_name="animelists";
    tracing::info!(source=source_name,"metadata import started");
    loop{
        let event=xml.read_event_into(&mut buf)?;
        let empty_mapping=matches!(&event,Event::Empty(e) if e.name().as_ref()==b"mapping");
        match event{
            Event::Start(ref e) if e.name().as_ref()==b"anime"=>{
                aid.clear();tvdb.clear();imdb.clear();
                let (mut default_season,mut default_offset)=(None,0i64);
                for a in e.attributes(){
                    let a=a?;
                    let value=a.unescape_value()?.into_owned();
                    match a.key.as_ref(){
                        b"anidbid"=>aid=value,
                        b"tvdbid"=>tvdb=value,
                        b"imdbid"=>imdb=value,
                        b"defaulttvdbseason"=>default_season=if value=="a"{Some(-1)}else{value.parse().ok()},
                        b"episodeoffset"=>default_offset=value.parse().unwrap_or(0),
                        _=>{}
                    }
                }
                if aid.parse::<u64>().unwrap_or(0)>0 && tvdb.eq_ignore_ascii_case("movie"){
                    movies.execute(params![aid])?;
                }
                valid=aid.parse::<u64>().unwrap_or(0)>0 && tvdb.parse::<u64>().unwrap_or(0)>0;
                if valid{
                    // A single AniDB entry may represent several films or OVAs,
                    // with a comma-separated IMDb list. Never store that CSV
                    // as one IMDb title ID, and never arbitrarily select its
                    // first entry: each valid association stays independent.
                    let mut imported_imdb_ids=0u64;
                    for imdb_id in imdb.split(',').map(str::trim).filter(|id|!id.is_empty()){
                        if valid_imdb_id(imdb_id){
                            links.execute(params![imdb_id,aid,tvdb])?;
                            imported_imdb_ids+=1;
                        }else{
                            invalid_imdb_ids+=1;
                        }
                    }
                    if imported_imdb_ids>1{multi_imdb_entries+=1;}
                    if let Some(season)=default_season{
                        let mut start=if season == -1{1}else{0};
                        if season>0 {
                            let key=(tvdb.clone(),season);
                            if let Some((previous_aid,previous_offset))=last_parts.get(&key){
                                // A second AniDB entry in the same TVDB season starts a new part.
                                // Bound the preceding part by the difference in absolute offsets.
                                tx.execute("UPDATE episode_map SET start=CASE WHEN start=0 THEN 1 ELSE start END,
                                    end=CASE WHEN end=0 THEN max(0,?1-offset) ELSE end END
                                    WHERE anidb_id=?2 AND tvdb_id=?3 AND anidb_season=1 AND tvdb_season=?4",
                                    params![default_offset,previous_aid,tvdb,season])?;
                                let _=previous_offset;
                                start=1;
                            }
                            last_parts.insert(key,(aid.clone(),default_offset));
                        }
                        insert.execute(params![aid,tvdb,1,season,start,0,default_offset,""])?;
                        count+=1;
                    }
                }
            },
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref()==b"mapping"=>{
                if !valid{buf.clear();continue;}
                let (mut ani,mut tv,mut start,mut end,mut offset)=(None,None,0i64,0i64,0i64);
                let mut has_start=false;
                let mut has_end=false;
                let mut has_offset=false;
                for a in e.attributes(){
                    let a=a?;
                    let value=a.unescape_value()?.into_owned();
                    match a.key.as_ref(){
                        b"anidbseason"=>ani=value.parse::<i64>().ok(),
                        b"tvdbseason"=>tv=value.parse::<i64>().ok(),
                        b"start"=>{start=value.parse().unwrap_or(0);has_start=true;},
                        b"end"=>{end=value.parse().unwrap_or(0);has_end=true;},
                        b"offset"=>{offset=value.parse().unwrap_or(0);has_offset=true;},
                        _=>{}
                    }
                }
                if let (Some(ani),Some(tv))=(ani,tv){
                    if ani==0||ani==1{
                        let existing:Option<(i64,i64,i64)>=tx.query_row(
                            "SELECT start,end,offset FROM episode_map WHERE anidb_id=?1 AND tvdb_id=?2 AND anidb_season=?3 AND tvdb_season=?4 ORDER BY rowid DESC LIMIT 1",
                            params![aid,tvdb,ani,tv],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))
                        ).optional()?;
                        if let Some((old_start,old_end,old_offset))=existing{
                            tx.execute("DELETE FROM episode_map WHERE anidb_id=?1 AND tvdb_id=?2 AND anidb_season=?3 AND tvdb_season=?4",
                                params![aid,tvdb,ani,tv])?;
                            if !has_start{start=old_start;}
                            if !has_end{end=old_end;}
                            if !has_offset{offset=old_offset;}
                            count=count.saturating_sub(1);
                        }
                        if empty_mapping{
                            insert.execute(params![aid,tvdb,ani,tv,start,end,offset,""])?;
                            count+=1;
                        }else{
                            pending=Some((ani,tv,start,end,offset,String::new()));
                        }
                    }
                }
            },
            Event::Text(ref e) if pending.is_some()=>{
                let decoded=String::from_utf8_lossy(e.as_ref());
                let value=quick_xml::escape::unescape(&decoded)?;
                if let Some(ref mut mapping)=pending{mapping.5.push_str(&value);}
            },
            Event::End(ref e) if e.name().as_ref()==b"mapping"=>{
                if let Some((ani,tv,start,end,offset,mapping))=pending.take(){
                    insert.execute(params![aid,tvdb,ani,tv,start,end,offset,mapping.trim()])?;
                    count+=1;
                }
            },
            Event::Eof=>{
                if valid || pending.is_some() {
                    return Err("truncated Anime-Lists XML: unclosed anime or mapping".into());
                }
                break;
            },
            Event::End(ref e) if e.name().as_ref()==b"anime"=>{
                if pending.is_some(){return Err("unclosed Anime-Lists mapping".into());}
                valid=false;
            },
            _=>{}
        }
        if count>0 && count/100_000>last_logged/100_000 {
            log_progress("animelists",count,started);
            last_logged=count;
        }
        buf.clear();
    }
    log_progress("animelists",count,started);
    if multi_imdb_entries>0{
        tracing::info!(source="animelists",multi_imdb_entries,
            "imported multi-IMDb entries as separate title associations");
    }
    if invalid_imdb_ids>0{
        tracing::debug!(source="animelists",invalid_imdb_ids,
            "ignored malformed IMDb identifiers during Anime-Lists import");
    }
    drop(insert);drop(links);drop(movies);
    if count==0{return Err("Anime-Lists contained no episode mappings".into());}
    let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
    tx.execute("INSERT OR REPLACE INTO metadata_state VALUES(?1,?2,?3)",
        params![source_name,now,count])?;
    tx.commit()?;
    Ok(count)
}

/// Materialize conservative, generic Anime-Lists default-numbering rules at
/// metadata refresh, never in the hot matching path. Explicit and finite
/// upstream/override rows always take precedence.
///
/// Two independently supported cases:
/// - Unique, directly IMDb-linked AniDB work + a weak season-specific default
///   => bound that SAME default to observed, contiguous IMDb episode coverage.
/// - A unique directly linked AniDB work with defaulttvdbseason="a" (stored
///   as tvdb_season=-1) => split its absolute ordinal across consecutive,
///   complete IMDb seasons only where no competing per-season mapping exists.
///
/// A missing AniDB↔IMDb link, an indirect sibling, incomplete IMDb counts,
/// conflicting TVDB season ownership or a partial/explicit mapping are NOT
/// grounds for fabricating a mapping. Never infer an AniDB ID from text.
pub(crate) fn infer_implicit_animelists_crosswalks(
    db_path:&Path,
)->Result<u64,Box<dyn Error>>{
    use std::collections::{BTreeMap,BTreeSet};
    let mut db=Connection::open(db_path)?;
    // These indices pay for themselves during a full import. Queries below
    // are grouped by (IMDb,TVDB), not by every torrent episode.
    db.execute_batch("CREATE INDEX IF NOT EXISTS anime_series_by_imdb_tvdb
        ON anime_series_map(imdb_id,tvdb_id);
        CREATE INDEX IF NOT EXISTS anime_inference_by_tvdb
        ON anime_series_map(tvdb_id,imdb_id);
        CREATE INDEX IF NOT EXISTS episode_inference_by_tvdb
        ON episode_map(tvdb_id,anidb_season,tvdb_season);")?;
    let tx=db.transaction()?;
    let families={
        let mut stmt=tx.prepare("SELECT DISTINCT imdb_id,tvdb_id
            FROM anime_series_map WHERE tvdb_id<>'' ORDER BY imdb_id,tvdb_id")?;
        let rows=stmt.query_map([],|row|Ok((
            row.get::<_,String>(0)?,row.get::<_,String>(1)?
        )))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut updated=0u64;
    let mut ambiguous=0u64;
    for (imdb,tvdb) in families{
        // Two different IMDb title IDs may share a TVDB family even if
        // their AniDB works have the same aliases. No arithmetic can
        // establish which IMDb episode ordering applies to that family.
        let imdb_owners:i64=tx.query_row(
            "SELECT COUNT(DISTINCT imdb_id) FROM anime_series_map
             WHERE tvdb_id=?1",[&tvdb],|r|r.get(0))?;
        if imdb_owners!=1 {ambiguous+=1;continue;}
        let direct:BTreeSet<String>={
            let mut stmt=tx.prepare("SELECT DISTINCT anidb_id FROM anime_series_map
                WHERE imdb_id=?1 AND tvdb_id=?2")?;
            let rows=stmt.query_map(params![&imdb,&tvdb],|r|r.get(0))?;
            rows.collect::<rusqlite::Result<BTreeSet<_>>>()?
        };
        let seasons:BTreeMap<i64,(i64,i64)>={
            let mut stmt=tx.prepare("SELECT season,episode_count,max_episode
                FROM season_episodes WHERE imdb_id=?1 AND season>0
                ORDER BY season")?;
            let rows=stmt.query_map([&imdb],|r|Ok((
                r.get::<_,i64>(0)?,(
                    r.get::<_,i64>(1)?,r.get::<_,i64>(2)?)
            )))?;
            rows.collect::<rusqlite::Result<BTreeMap<_,_>>>()?
        };
        if direct.is_empty()||seasons.is_empty(){continue;}
        // This table preserves original upstream source rows; only a weak
        // open-ended default is eligible for conversion into a finite row.
        let maps:Vec<(String,i64,i64,i64,i64,String)>={
            let mut stmt=tx.prepare("SELECT anidb_id,tvdb_season,start,end,offset,map
                FROM episode_map WHERE tvdb_id=?1 AND anidb_season=1")?;
            let rows=stmt.query_map([&tvdb],|r|Ok((
                r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?
            )))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        // For an absolute AniDB work, derive coordinates only through a
        // contiguous prefix of IMDb seasons with no gaps or unknown bounds.
        let split_or_cour:i64=tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM anime_series_map
             WHERE imdb_id=?1 AND tvdb_id=?2
               AND trakt_season NOT IN (0,1))",
            params![&imdb,&tvdb],|row|row.get(0))?;
        let absolute_id=if direct.len()==1 && split_or_cour==0 {
            let id=direct.iter().next().unwrap();
            let abs=maps.iter().filter(|(aid,s,start,end,offset,map)|
                aid==id && *s==-1 && *start<=1 && *end<=0
                && *offset==0 && map.trim().is_empty()).count();
            (abs==1).then_some(id.as_str())
        }else{None};
        let (mut next_season,mut absolute_start)=(1i64,1i64);
        for (season,(count,max)) in seasons{
            let complete=count==max && max>0 && max<=99_999;
            let continuous=season==next_season && complete;
            // Never let a missing or outlier IMDb season shift every later
            // AniDB absolute episode. The season-local direct fallback may
            // still work independently when the first season has gaps.
            let current_start=if continuous{Some(absolute_start)}else{None};
            if continuous {
                absolute_start=absolute_start.saturating_add(max);
                next_season+=1;
            }else{
                next_season=-99_999;
            }
            if !complete{continue;}
            let owners:Vec<_>=maps.iter()
                .filter(|(_,s,_,_,_,_)|*s==season).collect();
            if owners.len()==1{
                let (aid,_,start,end,offset,map)=owners[0];
                // A defaulttvdbseason="N" indicates a LOCAL AniDB part.
                // Only a direct animeApi/Anime-Lists IMDb link proves that
                // this AniDB work belongs to the selected IMDb title.
                if direct.contains(aid)&& *start<=1 && *end<=0 && *offset==0
                    && map.trim().is_empty() && max<=99_999
                {
                    updated+=tx.execute("UPDATE episode_map SET start=1,end=?3
                        WHERE anidb_id=?1 AND tvdb_id=?2 AND anidb_season=1
                          AND tvdb_season=?4 AND start=?5 AND end=?6
                          AND offset=0 AND TRIM(map)=''",
                        params![aid,&tvdb,max,season,start,end])? as u64;
                }
            }else if owners.len()>1{
                ambiguous+=1;
            }else if let (Some(aid),Some(first))=(absolute_id,current_start){
                // Absolute source metadata explicitly says this AniDB work
                // spans TVDB seasons. There must be NO competing source
                // ownership for this TVDB season, even an unbounded sibling.
                let Some(last)=first.checked_add(max-1)else{continue};
                if first<=0 || last>99_999{continue;}
                // Crosswalk rows are authored in AniDB ordinal coordinates.
                // Example: 2023 S2E5 with preceding season of 28 episodes:
                // AniDB E33, TVDB S2E5, offset -28.
                updated+=tx.execute("INSERT INTO episode_map(
                    anidb_id,tvdb_id,anidb_season,tvdb_season,start,end,offset,map)
                    VALUES(?1,?2,1,?3,?4,?5,?6,'')",
                    params![aid,&tvdb,season,first,last,1-first])? as u64;
            }
        }
    }
    let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
    tx.execute("INSERT OR REPLACE INTO metadata_state VALUES(
        'animelists_inferred',?1,?2)",params![now,updated])?;
    tx.commit()?;
    tracing::info!(updated,ambiguous,
        "generic Anime-Lists crosswalk inference completed");
    Ok(updated)
}

/// One AniBridge episode range: AniDB ordinal episodes `[start,end]` map to
/// TVDB `season`, starting at `tvdb_start`. `end==0` is open-ended.
#[derive(Clone,Debug,PartialEq)]
struct BridgeRange{season:i64,start:i64,end:i64,tvdb_start:i64,tvdb_end:i64}

/// "12", "1-13" or the open-ended "41-".
fn bridge_range(raw:&str)->Option<(i64,i64)>{
    let raw=raw.trim();
    match raw.split_once('-') {
        None=>{let n=raw.parse().ok()?;(n>0).then_some((n,n))},
        Some((a,""))=>{let a=a.parse().ok()?;(a>0).then_some((a,0))},
        Some((a,b))=>{
            let (a,b)=(a.parse().ok()?,b.parse().ok()?);
            (a>0&&b>=a).then_some((a,b))
        },
    }
}

/// Parse AniBridge's regular-episode mappings (`anidb:ID:R`) to TVDB seasons:
/// AniDB id -> TVDB id -> ranges. Specials, other providers and ranges of
/// unequal length (one AniDB episode split over two TVDB episodes) are left
/// to Anime-Lists.
fn parse_anibridge(json:&serde_json::Value)
    ->std::collections::BTreeMap<String,std::collections::BTreeMap<String,Vec<BridgeRange>>>{
    let mut out:std::collections::BTreeMap<String,std::collections::BTreeMap<String,Vec<BridgeRange>>>
        =Default::default();
    let Some(entries)=json.as_object() else{return out};
    for (source,targets) in entries {
        let mut parts=source.split(':');
        let (Some("anidb"),Some(aid),Some("R"),None)=(parts.next(),parts.next(),parts.next(),parts.next())
            else{continue};
        if aid.is_empty()||!aid.bytes().all(|b|b.is_ascii_digit()){continue;}
        let Some(targets)=targets.as_object() else{continue};
        for (target,ranges) in targets {
            let mut t=target.split(':');
            let (Some("tvdb_show"),Some(tvdb),Some(scope),None)=(t.next(),t.next(),t.next(),t.next())
                else{continue};
            let Some(season)=scope.strip_prefix('s').and_then(|n|n.parse::<i64>().ok())else{continue};
            if season<=0||season>9_999||!tvdb.bytes().all(|b|b.is_ascii_digit()){continue;}
            let Some(ranges)=ranges.as_object() else{continue};
            for (anidb_range,tvdb_range) in ranges {
                let (Some((start,end)),Some((tvdb_start,tvdb_end)))=(
                    bridge_range(anidb_range),tvdb_range.as_str().and_then(bridge_range))
                    else{continue};
                // Equal length, or both open-ended.
                if (end==0)!=(tvdb_end==0) || (end>0 && end-start!=tvdb_end-tvdb_start){continue;}
                out.entry(aid.to_owned()).or_default().entry(tvdb.to_owned()).or_default()
                    .push(BridgeRange{season,start,end,tvdb_start,tvdb_end});
            }
        }
    }
    for families in out.values_mut(){
        for ranges in families.values_mut(){ranges.sort_by_key(|r|(r.start,r.season));}
    }
    out
}

/// One AniDB episode mapped to two places.
fn ranges_overlap(ranges:&[BridgeRange])->bool{
    let mut sorted:Vec<_>=ranges.iter().map(|r|(r.start,if r.end==0{i64::MAX}else{r.end})).collect();
    sorted.sort();
    sorted.windows(2).any(|w|w[1].0<=w[0].1)
}

/// Replace Anime-Lists' regular episode rows with AniBridge's daily updated,
/// validated and bounded ranges, then derive what the bundled exceptions
/// used to supply by hand:
/// - the absolute episode offset of a later AniDB work in a TVDB family
///   (Bleach: Thousand-Year Blood War starts at absolute 367), from the
///   lengths of the preceding TVDB seasons;
/// - IMDb's own season split when IMDb divides the same run more finely
///   than TVDB (Black Clover: TVDB S1 1-170 is IMDb S1-S4), so the episode
///   coordinates are the IMDb ones Stremio uses. A coarser IMDb split
///   (merged seasons) or a single IMDb season keeps the TVDB seasons.
/// Anime-Lists stays the source for every work AniBridge does not map and
/// for all specials, IMDb links and absolute rows AniBridge cannot replace.
pub fn import_anibridge(db_path:&Path,source:&Path)->Result<u64,Box<dyn Error>>{
    let started=Instant::now();
    let json:serde_json::Value=serde_json::from_reader(BufReader::new(File::open(source)?))?;
    let mappings=parse_anibridge(&json);
    drop(json);
    if mappings.is_empty(){return Err("AniBridge contained no TVDB episode mappings".into());}
    apply_anibridge(db_path,&mappings,started)
}

fn apply_anibridge(db_path:&Path,
    mappings:&std::collections::BTreeMap<String,std::collections::BTreeMap<String,Vec<BridgeRange>>>,
    started:Instant)->Result<u64,Box<dyn Error>>{
    use std::collections::{BTreeMap,BTreeSet};
    // TVDB season lengths, as far as AniBridge's bounded ranges reach.
    let mut lengths:BTreeMap<&str,BTreeMap<i64,i64>>=BTreeMap::new();
    for families in mappings.values(){
        for (tvdb,ranges) in families{
            for r in ranges.iter().filter(|r|r.tvdb_end>0){
                let len=lengths.entry(tvdb.as_str()).or_default().entry(r.season).or_insert(0);
                *len=(*len).max(r.tvdb_end);
            }
        }
    }
    let mut db=Connection::open(db_path)?;
    db.execute_batch("CREATE INDEX IF NOT EXISTS episode_map_by_anidb_tvdb
        ON episode_map(anidb_id,tvdb_id);")?;
    let tx=db.transaction()?;
    // IMDb season lengths for a TVDB family owned by exactly one IMDb title.
    let imdb_seasons=|tvdb:&str|->rusqlite::Result<Option<Vec<i64>>>{
        let owners:Vec<String>={
            let mut stmt=tx.prepare_cached("SELECT DISTINCT imdb_id FROM anime_series_map WHERE tvdb_id=?1")?;
            let rows=stmt.query_map([tvdb],|r|r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let [imdb]=owners.as_slice() else{return Ok(None)};
        let mut stmt=tx.prepare_cached("SELECT season,episode_count,max_episode FROM season_episodes
            WHERE imdb_id=?1 AND season>0 ORDER BY season")?;
        let rows=stmt.query_map([imdb],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out=Vec::new();
        for (index,(season,count,max)) in rows.into_iter().enumerate(){
            if season!=index as i64+1||count!=max||max<=0{return Ok(None);}
            out.push(max);
        }
        Ok(Some(out))
    };
    // For each TVDB family, cumulative season starts (absolute episode of
    // each season's first episode) and, when IMDb refines it, IMDb's split.
    let mut starts:BTreeMap<&str,BTreeMap<i64,i64>>=BTreeMap::new();
    let mut imdb_split:BTreeMap<&str,Vec<i64>>=BTreeMap::new();
    for (tvdb,seasons) in &lengths{
        let mut next=1i64;
        let mut cumulative=BTreeMap::new();
        let mut boundaries=BTreeSet::new();
        for (index,(season,len)) in seasons.iter().enumerate(){
            if *season!=index as i64+1{break;}
            cumulative.insert(*season,next);
            next+=len;
            boundaries.insert(next-1);
        }
        let total=next-1;
        if let Some(imdb)=imdb_seasons(tvdb)?
            && imdb.len()>=2 && cumulative.len()==seasons.len()
            && imdb.iter().sum::<i64>()==total
        {
            let mut imdb_bounds=BTreeSet::new();
            let mut sum=0;
            for len in &imdb{sum+=len;imdb_bounds.insert(sum);}
            if boundaries.is_subset(&imdb_bounds)&&boundaries!=imdb_bounds{
                imdb_split.insert(*tvdb,imdb);
            }
        }
        starts.insert(*tvdb,cumulative);
    }
    // Absolute numbering: order each family's works by their TVDB position
    // and count AniDB episodes (fansub absolute numbers follow AniDB, which
    // keeps a few episodes TVDB lacks). A work must start exactly where the
    // previous one ends on TVDB, or a missing work would shift every later
    // offset; the chain stops at the first gap, overlap or open end.
    let mut skipped=0u64;
    let mut by_family:BTreeMap<&str,Vec<(i64,i64,&str,i64)>>=BTreeMap::new();
    for (aid,families) in mappings{
        for (tvdb,ranges) in families{
            if ranges_overlap(ranges){continue;}
            let Some(starts)=starts.get(tvdb.as_str()) else{continue};
            let position=|r:&BridgeRange|starts.get(&r.season).map(|s|s+r.tvdb_start-1);
            let positions:Option<Vec<(i64,i64)>>=ranges.iter()
                .map(|r|position(r).map(|p|(p,p+(r.end-r.start).max(0)))).collect();
            let Some(positions)=positions else{continue};
            // Where this work's episode 1 and last episode fall on TVDB,
            // even when AniBridge leaves the first episodes unmapped.
            let min_start=ranges.iter().map(|r|r.start).min().unwrap_or(1);
            let first=positions.iter().map(|p|p.0).min().unwrap_or(0)-(min_start-1);
            let last=positions.iter().map(|p|p.1).max().unwrap_or(0);
            // An open-ended work has no known episode count.
            let count=if ranges.iter().any(|r|r.end==0){0}else{ranges.iter().map(|r|r.end).max().unwrap_or(0)};
            by_family.entry(tvdb.as_str()).or_default().push((first,last,aid.as_str(),count));
        }
    }
    // A TVDB season shared by AniDB works with different Trakt seasons is
    // split into cours by the crosswalk (Spy x Family S1: Trakt S1 + S2).
    // An absolute offset for such a cour would resolve through that split
    // even where IMDb keeps both cours in one season, so it gets none.
    let mut split_seasons:BTreeSet<(String,i64)>=BTreeSet::new();
    {
        let mut trakt:BTreeMap<(String,i64),BTreeSet<i64>>=BTreeMap::new();
        let mut stmt=tx.prepare_cached("SELECT DISTINCT trakt_season FROM anime_series_map
            WHERE anidb_id=?1 AND tvdb_id=?2 AND trakt_season>0")?;
        for (aid,families) in mappings{
            for (tvdb,ranges) in families{
                let seasons:Vec<i64>=stmt.query_map(params![aid,tvdb],|r|r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for r in ranges{
                    trakt.entry((tvdb.clone(),r.season)).or_default().extend(seasons.iter().copied());
                }
            }
        }
        for (key,values) in trakt{if values.len()>1{split_seasons.insert(key);}}
    }
    let mut absolute_offsets:BTreeMap<(&str,&str),i64>=BTreeMap::new();
    for (tvdb,works) in &mut by_family{
        works.sort();
        let (mut offset,mut expected,mut previous)=(0i64,1i64,0i64);
        for (first,last,aid,count) in works.iter(){
            // TVDB and AniDB may disagree by an episode or two per work
            // (Pokémon); a larger gap means a work is missing.
            let tolerance=3+previous/50;
            if (first-expected).abs()>tolerance {break;}
            if offset>0{absolute_offsets.insert((*tvdb,*aid),offset);}
            // An open-ended work starts at a known offset but ends nowhere.
            if *count<=0 {break;}
            offset+=count;
            expected=last+1;
            previous=*count;
        }
    }
    let mut delete_regular=tx.prepare_cached("DELETE FROM episode_map
        WHERE anidb_id=?1 AND tvdb_id=?2 AND anidb_season=1 AND tvdb_season<>-1")?;
    // The work owning the earliest TVDB episode of each season.
    let mut season_firsts:BTreeMap<(&str,i64),(&str,i64)>=BTreeMap::new();
    for (aid,families) in mappings{
        for (tvdb,ranges) in families{
            for r in ranges{
                let entry=season_firsts.entry((tvdb.as_str(),r.season)).or_insert((aid.as_str(),r.tvdb_start));
                if r.tvdb_start<entry.1{*entry=(aid.as_str(),r.tvdb_start);}
            }
        }
    }
    let mut delete_absolute=tx.prepare_cached("DELETE FROM episode_map
        WHERE anidb_id=?1 AND tvdb_id=?2 AND anidb_season=1 AND tvdb_season=-1")?;
    let mut insert=tx.prepare_cached("INSERT INTO episode_map VALUES(?1,?2,1,?3,?4,?5,?6,'')")?;
    let (mut works,mut rows,mut absolute,mut split)=(0u64,0u64,0u64,0u64);
    for (aid,families) in mappings{
        for (tvdb,ranges) in families{
            // Contradictory ranges (one AniDB episode in two places) keep
            // the Anime-Lists rows.
            if ranges_overlap(ranges){skipped+=1;continue;}
            // AniBridge sometimes starts a work after episode 1 (Pokémon
            // Diamond and Pearl from episode 49, TVDB S10E48) when the work
            // still begins its TVDB season: no other work has an earlier
            // episode there, and the AniDB and TVDB counts differ by at most
            // a few episodes. The leading episodes then map one to one, up
            // to AniBridge's first TVDB episode.
            let first=&ranges[0];
            let fill=(first.start>1 && first.tvdb_start>1
                && (0..=3).contains(&(first.start-first.tvdb_start))
                && !imdb_split.contains_key(tvdb.as_str())
                && season_firsts.get(&(tvdb.as_str(),first.season))
                    .is_none_or(|(owner,_)|owner==aid))
                .then_some(first.tvdb_start-1);
            delete_regular.execute(params![aid,tvdb])?;
            if let Some(end)=fill {
                insert.execute(params![aid,tvdb,first.season,1,end,0])?;
                rows+=1;
            }
            works+=1;
            let season_starts=starts.get(tvdb.as_str());
            let refined=imdb_split.get(tvdb.as_str());
            for r in ranges{
                let absolute=season_starts.and_then(|s|s.get(&r.season)).map(|s|s+r.tvdb_start-1);
                match (refined,absolute){
                    (Some(imdb),Some(abs)) if r.end>0 => {
                        // Split the range at IMDb season boundaries.
                        let (mut ep,mut season_start)=(r.start,1i64);
                        for (index,len) in imdb.iter().enumerate(){
                            let season_end=season_start+len-1;
                            let lo=abs+(ep-r.start);
                            let hi=abs+(r.end-r.start);
                            if lo<=season_end && lo>=season_start {
                                let last=hi.min(season_end);
                                let count=last-lo;
                                insert.execute(params![aid,tvdb,index as i64+1,ep,ep+count,
                                    lo-season_start+1-ep])?;
                                rows+=1;split+=1;
                                ep+=count+1;
                                if ep>r.end{break;}
                            }
                            season_start=season_end+1;
                        }
                    },
                    _=>{
                        insert.execute(params![aid,tvdb,r.season,r.start,r.end,r.tvdb_start-r.start])?;
                        rows+=1;
                    },
                }
            }
            let in_split=ranges.iter().any(|r|split_seasons.contains(&(tvdb.clone(),r.season)));
            if let Some(offset)=absolute_offsets.get(&(tvdb.as_str(),aid.as_str())).filter(|_|!in_split) {
                delete_absolute.execute(params![aid,tvdb])?;
                insert.execute(params![aid,tvdb,-1,1,0,offset])?;
                absolute+=1;
            }
        }
    }
    drop((delete_regular,delete_absolute,insert));
    let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
    tx.execute("INSERT OR REPLACE INTO metadata_state VALUES('anibridge',?1,?2)",params![now,rows])?;
    tx.commit()?;
    tracing::info!(works,rows,absolute,imdb_split=split,skipped,
        elapsed_seconds=started.elapsed().as_secs_f64(),"AniBridge episode mappings applied");
    Ok(rows)
}

/// Build all metadata in a disposable database, validate each required dataset,
/// then atomically replace the live SQLite file only after success.
/// Inputs are local files so callers can download and verify sources independently.
pub fn refresh_from_files(
    target:&Path,basics:&Path,akas:&Path,episodes:&Path,
    animeapi:&Path,animelists:&Path,anidb_titles:&Path,
)->Result<(u64,u64,u64,u64),Box<dyn Error>>{
    refresh_from_files_with_ratings(target,basics,akas,episodes,
        animeapi,animelists,anidb_titles,None,None)
}
#[allow(clippy::too_many_arguments)]
pub fn refresh_from_files_with_ratings(
    target:&Path,basics:&Path,akas:&Path,episodes:&Path,
    animeapi:&Path,animelists:&Path,anidb_titles:&Path,ratings:Option<&Path>,
    anibridge:Option<&Path>,
)->Result<(u64,u64,u64,u64),Box<dyn Error>>{
    let parent=target.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stamp=SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let stage=parent.join(format!(".matchlab-full-{}-{stamp}.sqlite3",std::process::id()));
    let result=(||{
        tracing::info!("metadata refresh: importing IMDb datasets");
        let imdb=import_imdb_with_index_plan(&stage,basics,akas,episodes,false,ratings)?;
        if let Some(ratings)=ratings {import_ratings(&stage,ratings)?;}
        tracing::info!("metadata refresh: importing animeApi");
        let links=import_animeapi(&stage,animeapi)?;
        // Anime-Lists applies mapping overrides using anidb_id and season.
        // This index must exist before those UPDATE/DELETE operations;
        // deferring it until the very end would risk quadratic scans.
        {
            let db=Connection::open(&stage)?;
            let started=Instant::now();
            prepare_episode_import_index(&db)?;
            tracing::info!(elapsed_seconds=started.elapsed().as_secs_f64(),
                "metadata refresh: created episode import index");
        }
        tracing::info!("metadata refresh: importing Anime-Lists");
        let episodes_count=import_animelists(&stage,animelists)?;
        // AniBridge is a refinement of Anime-Lists: without it (download
        // failure or disabled) the refresh keeps the Anime-Lists mappings.
        if let Some(anibridge)=anibridge {
            tracing::info!("metadata refresh: applying AniBridge episode mappings");
            match import_anibridge(&stage,anibridge) {
                Ok(rows)=>tracing::info!(rows,"metadata refresh: applied AniBridge episode mappings"),
                Err(error)=>tracing::warn!(%error,"metadata refresh: AniBridge skipped, keeping Anime-Lists mappings"),
            }
        }
        let inferred=infer_implicit_animelists_crosswalks(&stage)?;
        tracing::info!(inferred,"metadata refresh: generically bounded implicit anime episode mappings");
        {
            // Record which mapping pipeline built this snapshot, with or
            // without AniBridge, so startup does not rebuild it again.
            let db=Connection::open(&stage)?;
            let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
            db.execute("INSERT OR REPLACE INTO metadata_state VALUES(?1,?2,0)",
                params![bundled_animelists_override_marker(),now])?;
        }
        tracing::info!("metadata refresh: importing AniDB titles");
        let aliases=import_anidb_titles(&stage,anidb_titles)?;
        if imdb==0||links==0||episodes_count==0||aliases==0{
            return Err("incomplete metadata: refusing to replace live database".into());
        }
        {
            let db=Connection::open(&stage)?;
            tracing::info!("metadata refresh: building final SQLite relation indexes");
            let index_started=Instant::now();
            finish_relational_indexes(&db)?;
            tracing::info!(elapsed_seconds=index_started.elapsed().as_secs_f64(),
                "metadata refresh: finished SQLite relation indexes");
            let now=SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs().to_string();
            db.execute("INSERT OR REPLACE INTO metadata_state VALUES('full_refresh',?1,?2)",
                params![now,imdb+links+episodes_count+aliases])?;
            // Unique immutable generation: the final index is built under the
            // live target path before the new SQLite image becomes visible.
            let generation=format!("v3-{}-{}",std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos());
            db.execute("INSERT INTO metadata_state VALUES('tantivy_generation',?1,0)",
                [&generation])?;
            // Build query-planner statistics on the fully imported staging image.
            // The live database is never modified by this operation.
            tracing::info!("metadata refresh: analyzing SQLite indexes");
            db.execute_batch("ANALYZE;")?;
            // Verify the complete SQLite image before publishing it.
            tracing::info!("metadata refresh: verifying SQLite integrity");
            let integrity:String=db.query_row("PRAGMA integrity_check",[],|row|row.get(0))?;
            if integrity!="ok"{
                return Err(format!("staging SQLite integrity check failed: {integrity}").into());
            }
        }
        // Publish the complete, validated index ahead of the SQLite switch.
        // Both old and new SQLite readers select their own immutable generation;
        // no request can observe new metadata with an old/unfinished index.
        {
            let staged_db=Connection::open_with_flags(
                &stage,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            crate::tantivy_search::prepare(&staged_db,target)
                .map_err(|e|format!("staged Tantivy index failed: {e}"))?;
        }
        // The verified Tantivy generation now holds every title row; SQLite
        // keeps only relational data (about 1 GB less on the full catalogue).
        {
            let db=Connection::open(&stage)?;
            tracing::info!("metadata refresh: dropping SQLite titles now held by Tantivy");
            let started=Instant::now();
            db.execute_batch("DROP TABLE titles; VACUUM;")?;
            tracing::info!(elapsed_seconds=started.elapsed().as_secs_f64(),
                "metadata refresh: compacted SQLite snapshot");
        }
        // Persist the completed staging file before atomically publishing it.
        File::open(&stage)?.sync_all()?;
        fs::rename(&stage,target)?;
        tracing::info!("metadata refresh: staging database published");
        // The rename is atomic on the same filesystem. Sync the directory as
        // well so the new directory entry survives a sudden power loss.
        File::open(parent)?.sync_all()?;
        // Cleanup is best-effort and must never turn a published import into an error.
        if let Ok(published)=Connection::open_with_flags(target,rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
            if let Err(error)=crate::tantivy_search::prune(&published,target){
                tracing::debug!(%error,"old Tantivy generation cleanup failed");
            }
        }
        Ok((imdb,links,episodes_count,aliases))
    })();
    if result.is_err(){let _=fs::remove_file(&stage);}
    result
}
#[cfg(test)]
mod tests {
    use super::*;

    fn import_test_anibridge(folder:&Path,db:&Path,json:&str){
        let file=folder.join("anibridge.json");
        fs::write(&file,json).unwrap();
        import_anibridge(db,&file).unwrap();
    }

    /// AniBridge replaces Anime-Lists' episode rows and derives what the
    /// bundled exceptions used to supply: absolute offsets of later works
    /// and IMDb's finer season split (Black Clover: TVDB S1 1-170 is IMDb
    /// S1-S4, the sequel continues at absolute 171 as IMDb S5).
    #[test]
    fn anibridge_replaces_rows_with_absolute_offsets_and_imdb_split(){
        let folder=std::env::temp_dir().join(format!("matchlab-anibridge-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("metadata.sqlite3");
        Connection::open(&path).unwrap().execute_batch("
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,episode_count INTEGER,max_episode INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,
                tvdb_season INTEGER,start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);
            INSERT INTO anime_series_map VALUES('tt0000001','100','900',1),('tt0000002','200','800',1),
                ('tt0000002','201','800',2),('tt0000003','300','700',1);
            INSERT INTO season_episodes VALUES('tt0000001',1,51,51),('tt0000001',2,51,51),
                ('tt0000001',3,52,52),('tt0000001',4,16,16),('tt0000001',5,7,7),
                ('tt0000002',1,61,61);
            -- Anime-Lists rows that AniBridge replaces, and one it keeps.
            INSERT INTO episode_map VALUES('100','900',1,1,0,0,0,''),('101','900',1,2,0,0,0,''),
                ('200','800',1,1,0,0,0,''),('300','700',1,1,0,0,0,''),('100','900',0,0,1,2,0,'');").unwrap();
        let json=folder.join("mappings.json");
        fs::write(&json,r#"{"$meta":{"schema_version":"3.0.3"},
            "anidb:100:R":{"tvdb_show:900:s1":{"1-170":"1-170"},"mal:1":{"1":"1"}},
            "anidb:101:R":{"tvdb_show:900:s2":{"1-7":"1-7"}},
            "anidb:100:S":{"tvdb_show:900:s0":{"1":"2"}},
            "anidb:200:R":{"tvdb_show:800:s1":{"1-20":"1-20"},"tvdb_show:800:s2":{"21-41":"1-21"}},
            "anidb:201:R":{"tvdb_show:800:s3":{"1-13":"1-13","14-":"14-"}},
            "anidb:300:R":{"tvdb_show:700:s1":{"1-12":"1-12"},"tvdb_show:700:s2":{"1-12":"1-12"}},
            "anidb:400:R":{"tvdb_show:600:s3":{"49-52":"48-51"},"tvdb_show:600:s4":{"53-60":"1-8"}}}"#).unwrap();
        import_anibridge(&path,&json).unwrap();
        let db=Connection::open(&path).unwrap();
        let rows=|aid:&str|->Vec<(i64,i64,i64,i64,i64)>{
            let mut stmt=db.prepare("SELECT anidb_season,tvdb_season,start,end,offset FROM episode_map
                WHERE anidb_id=?1 ORDER BY anidb_season,tvdb_season,start").unwrap();
            stmt.query_map([aid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).unwrap()
                .collect::<rusqlite::Result<_>>().unwrap()
        };
        // IMDb refines TVDB S1 into four seasons; the special row stays.
        assert_eq!(rows("100"),vec![(0,0,1,2,0),(1,1,1,51,0),(1,2,52,102,-51),
            (1,3,103,154,-102),(1,4,155,170,-154)]);
        assert_eq!(rows("101"),vec![(1,-1,1,0,170),(1,5,1,7,0)]);
        // IMDb lists one season only: the TVDB seasons stay; the later work
        // continues the absolute numbering after 41 AniDB episodes.
        assert_eq!(rows("200"),vec![(1,1,1,20,0),(1,2,21,41,-20)]);
        assert_eq!(rows("201"),vec![(1,-1,1,0,41),(1,3,1,13,0),(1,3,14,0,0)]);
        // One AniDB episode in two places: Anime-Lists is kept.
        assert_eq!(rows("300"),vec![(1,1,0,0,0)]);
        // A work that begins its TVDB season but is mapped only from episode
        // 49 (TVDB E48): episodes 1-47 map one to one.
        assert_eq!(rows("400"),vec![(1,3,1,47,0),(1,3,49,52,-1),(1,4,53,60,-52)]);
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn anibridge_ranges_are_parsed_strictly(){
        assert_eq!(bridge_range("12"),Some((12,12)));
        assert_eq!(bridge_range("1-13"),Some((1,13)));
        assert_eq!(bridge_range("41-"),Some((41,0)));
        assert_eq!(bridge_range("0"),None);
        assert_eq!(bridge_range("5-3"),None);
        assert_eq!(bridge_range("x"),None);
    }

    #[test]
    fn anidb_titles_with_character_references_stay_one_title(){
        let folder=std::env::temp_dir().join(format!("matchlab-anidb-titles-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("metadata.sqlite3");
        Connection::open(&path).unwrap().execute_batch("
            CREATE TABLE anidb_titles(anidb_id TEXT NOT NULL,title TEXT NOT NULL,
                clean_title TEXT NOT NULL,title_type TEXT NOT NULL,language TEXT NOT NULL,
                PRIMARY KEY(anidb_id,clean_title,title_type,language));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT NOT NULL,
                row_count INTEGER NOT NULL);").unwrap();
        let xml=folder.join("anime-titles.xml");
        fs::write(&xml,r#"<?xml version="1.0" encoding="UTF-8"?>
<animetitles>
  <anime aid="12407">
    <title xml:lang="x-jat" type="main">Pocket Monsters Sun &amp; Moon</title>
    <title xml:lang="en" type="official">Pokemon the Series: Sun &#38; Moon</title>
  </anime>
  <anime aid="11585">
    <title xml:lang="x-jat" type="main">Pocket Monsters XY&amp;Z</title>
  </anime>
</animetitles>"#).unwrap();
        assert_eq!(import_anidb_titles(&path,&xml).unwrap(),3);
        let db=Connection::open(&path).unwrap();
        let titles=db.prepare("SELECT anidb_id,title FROM anidb_titles ORDER BY anidb_id,title").unwrap()
            .query_map([],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?))).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(titles,vec![
            ("11585".to_owned(),"Pocket Monsters XY&Z".to_owned()),
            ("12407".to_owned(),"Pocket Monsters Sun & Moon".to_owned()),
            ("12407".to_owned(),"Pokemon the Series: Sun & Moon".to_owned()),
        ]);
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn generic_inference_resolves_absolute_and_season_local_anime_without_exceptions(){
        use crate::episode_crosswalk;
        let folder=std::env::temp_dir().join(format!(
            "matchlab-generic-crosswalk-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("metadata.sqlite3");
        let db=Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(
                anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,
                tvdb_season INTEGER,start INTEGER,end INTEGER,
                offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(
                imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,
                PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,
                episode_count INTEGER,max_episode INTEGER);
            CREATE TABLE metadata_state(
                source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);
            -- One AniDB work explicitly uses absolute numbering across
            -- several IMDb/TVDB seasons, not a hardcoded title exception.
            INSERT INTO anime_series_map VALUES('tt1111111','701','900',1);
            INSERT INTO season_episodes VALUES
                ('tt1111111',1,12,12),('tt1111111',2,10,10),
                ('tt1111111',3,2,2);
            INSERT INTO episode_map VALUES('701','900',1,-1,1,0,0,'');
            -- Separately linked AniDB parts have their own local E01.
            INSERT INTO anime_series_map VALUES
                ('tt2222222','801','901',0),
                ('tt2222222','802','901',0);
            INSERT INTO season_episodes VALUES
                ('tt2222222',1,28,28),('tt2222222',2,10,10);
            INSERT INTO episode_map VALUES
                ('801','901',1,1,0,0,0,''),
                ('802','901',1,2,0,0,0,'');
            -- A same-TVDB family sequel which has NO IMDb link must not
            -- acquire the original IMDb identity from a weak default.
            INSERT INTO anime_series_map VALUES('tt3333333','901','902',0);
            INSERT INTO season_episodes VALUES
                ('tt3333333',1,12,12),('tt3333333',2,12,12);
            INSERT INTO episode_map VALUES
                ('901','902',1,1,0,0,0,''),
                ('999','902',1,2,0,0,0,'');
            -- A partial explicit S02 map must not be extended to E10.
            INSERT INTO anime_series_map VALUES('tt4444444','1001','903',0);
            INSERT INTO season_episodes VALUES
                ('tt4444444',1,12,12),('tt4444444',2,10,10);
            INSERT INTO episode_map VALUES
                ('1001','903',1,2,1,4,0,'');
            -- No guessing across an IMDb season with missing episode data.
            INSERT INTO anime_series_map VALUES('tt5555555','1101','904',0);
            INSERT INTO season_episodes VALUES
                ('tt5555555',1,11,12),('tt5555555',2,10,10);
            INSERT INTO episode_map VALUES('1101','904',1,-1,1,0,0,'');
            -- Shared TVDB family belongs to two different IMDb series:
            -- never rewrite a source-wide mapping for either identity.
            INSERT INTO anime_series_map VALUES
                ('tt6666666','1201','905',0),
                ('tt7777777','1201','905',0);
            INSERT INTO season_episodes VALUES
                ('tt6666666',1,12,12),('tt7777777',1,24,24);
            INSERT INTO episode_map VALUES('1201','905',1,1,0,0,0,'');
            -- Explicit Trakt cours are not safe absolute season arithmetic.
            INSERT INTO anime_series_map VALUES
                ('tt8888888','1301','906',2);
            INSERT INTO season_episodes VALUES
                ('tt8888888',1,12,12),('tt8888888',2,12,12);
            INSERT INTO episode_map VALUES('1301','906',1,-1,1,0,0,'');")
            .unwrap();
        drop(db);
        assert_eq!(infer_implicit_animelists_crosswalks(&path).unwrap(),6);
        let db=Connection::open(&path).unwrap();
        for (s,e,absolute) in
            [(1,1,1),(1,12,12),(2,1,13),(2,5,17),
             (2,10,22),(3,1,23),(3,2,24)] {
            let row=episode_crosswalk::resolve_season(
                &db,"tt1111111",s,e).unwrap().unwrap();
            assert_eq!((row.anidb_id.as_str(),row.anidb_episode),
                ("701",absolute));
            let back=episode_crosswalk::resolve_anidb(&db,"701",absolute)
                .unwrap();
            assert_eq!((back[0].season,back[0].episode),(s,e));
        }
        let local=episode_crosswalk::resolve_season(
            &db,"tt2222222",2,5).unwrap().unwrap();
        assert_eq!((local.anidb_id.as_str(),local.anidb_episode),
            ("802",5));
        let back=episode_crosswalk::resolve_anidb(&db,"802",5).unwrap();
        assert_eq!((back[0].season,back[0].episode),(2,5));
        assert!(episode_crosswalk::resolve_season(
            &db,"tt2222222",2,11).unwrap().is_none());
        assert!(episode_crosswalk::resolve_season(
            &db,"tt3333333",2,5).unwrap().is_none());
        assert!(episode_crosswalk::resolve_season(
            &db,"tt4444444",2,5).unwrap().is_none());
        assert!(episode_crosswalk::resolve_season(
            &db,"tt5555555",2,5).unwrap().is_none());
        assert!(episode_crosswalk::resolve_season(
            &db,"tt6666666",1,13).unwrap().is_some(),
            "upstream default is untouched for a shared IMDb/TVDB family");
        assert!(episode_crosswalk::resolve_season(
            &db,"tt8888888",2,5).unwrap().is_none(),
            "Trakt split markers block absolute season derivation");
        let shared_end:i64=db.query_row("SELECT end FROM episode_map
            WHERE anidb_id='1201' AND tvdb_season=1",[],|r|r.get(0)).unwrap();
        assert_eq!(shared_end,0,"multi-IMDb family must not be changed");
        let inferred:i64=db.query_row(
            "SELECT row_count FROM metadata_state WHERE source='animelists_inferred'",
            [],|row|row.get(0)).unwrap();
        assert_eq!(inferred,6);
        drop(db);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn anibridge_frieren_second_anidb_work_maps_s02e05_to_local_ep05(){
        use crate::episode_crosswalk;
        let folder=std::env::temp_dir().join(format!(
            "matchlab-frieren-override-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("metadata.sqlite3");
        let db=Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(
                anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,
                tvdb_season INTEGER,start INTEGER,end INTEGER,
                offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(
                imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,
                PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE metadata_state(
                source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,
                episode_count INTEGER,max_episode INTEGER);
            INSERT INTO anime_series_map VALUES
                ('tt22248376','17617','424536',0),('tt22248376','18886','424536',0);
            -- First AniDB series ends at 28 despite the weak upstream
            -- open-ended S01 default. Later AniDB work 18886 has its own
            -- LOCAL episode numbering and must never publish 17617:33.
            INSERT INTO episode_map VALUES
                ('17617','424536',1,1,0,0,0,''),
                ('18886','424536',1,2,0,0,0,''),
                -- Third season exists in 2027 but has no verified S03
                -- episode bounds yet. Its indirect open row cannot
                -- become evidence for an arbitrary season-three episode.
                ('19977','424536',1,3,0,0,0,'');").unwrap();
        drop(db);
        import_test_anibridge(&folder,&path,r#"{
            "anidb:17617:R":{"tvdb_show:424536:s1":{"1-28":"1-28"}},
            "anidb:18886:R":{"tvdb_show:424536:s2":{"1-10":"1-10"}}}"#);
        let db=Connection::open(&path).unwrap();
        for ep in [1,5,10] {
            let mapped=episode_crosswalk::resolve_season(
                &db,"tt22248376",2,ep).unwrap().unwrap();
            assert_eq!((mapped.anidb_id.as_str(),mapped.anidb_episode),
                ("18886",ep),"IMDb season two E{ep}");
            let reverse=episode_crosswalk::resolve_anidb(&db,"18886",ep)
                .unwrap();
            assert!(reverse.iter().any(|m|
                m.imdb_id=="tt22248376"&&m.season==2&&m.episode==ep));
        }
        assert!(episode_crosswalk::resolve_season(
            &db,"tt22248376",2,11).unwrap().is_none());
        assert!(episode_crosswalk::resolve_season(
            &db,"tt22248376",3,1).unwrap().is_none(),
            "unbounded indirectly linked 2027 sequel is insufficient");
        let rows:i64=db.query_row("SELECT COUNT(*) FROM episode_map
            WHERE anidb_id='18886' AND tvdb_season=2
                AND start=1 AND end=10 AND offset=0",[],
            |r|r.get(0)).unwrap();
        assert_eq!(rows,1,"replace stale S02 open row with finite map");
        drop(db);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn anibridge_black_clover_maps_all_imdb_seasons_bidirectionally(){
        use crate::episode_crosswalk;
        let folder=std::env::temp_dir().join(format!(
            "matchlab-black-clover-override-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("metadata.sqlite3");
        let db=Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(
                anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,
                tvdb_season INTEGER,start INTEGER,end INTEGER,
                offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(
                imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,
                PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE metadata_state(
                source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,
                episode_count INTEGER,max_episode INTEGER);
            INSERT INTO season_episodes VALUES('tt7441658',1,51,51),('tt7441658',2,51,51),
                ('tt7441658',3,52,52),('tt7441658',4,16,16),('tt7441658',5,7,7);
            INSERT INTO anime_series_map VALUES
                ('tt7441658','12665','331753',0);
            INSERT INTO episode_map VALUES
                ('12665','331753',1,1,0,0,0,''),
                ('12665','331753',0,0,2,16,9,'1-2;'),
                -- The real 2026 sequel shares TVDB 331753, but its
                -- open-ended S02 default must NEVER claim 2018 S02E01.
                ('19433','331753',1,2,0,0,0,'');")
            .unwrap();
        drop(db);
        // AniBridge follows TVDB: one 170-episode S01 and the sequel as S02.
        // IMDb divides the same run into S1-S4 and the sequel is IMDb S5.
        import_test_anibridge(&folder,&path,r#"{
            "anidb:12665:R":{"tvdb_show:331753:s1":{"1-170":"1-170"}},
            "anidb:19433:R":{"tvdb_show:331753:s2":{"1-7":"1-7"}}}"#);
        let db=Connection::open(&path).unwrap();
        for (season,episode,absolute) in [
            (1,1,1),(1,51,51),(2,1,52),(2,51,102),
            (3,1,103),(3,43,145),(3,52,154),(4,1,155),(4,16,170)
        ]{
            let from_imdb=episode_crosswalk::resolve_season(
                &db,"tt7441658",season,episode).unwrap().unwrap();
            assert_eq!((from_imdb.anidb_id.as_str(),
                from_imdb.anidb_episode),("12665",absolute),
                "S{season:02}E{episode:02}");
            let from_absolute=episode_crosswalk::resolve_absolute(
                &db,"tt7441658",absolute).unwrap().unwrap();
            assert_eq!((from_absolute.season,from_absolute.episode),
                (season,episode),"absolute episode {absolute}");
            let back=episode_crosswalk::resolve_anidb(&db,"12665",absolute)
                .unwrap();
            assert_eq!(back.len(),1);
            assert_eq!((back[0].season,back[0].episode),(season,episode));
        }
        assert!(episode_crosswalk::resolve_season(&db,"tt7441658",3,53)
            .unwrap().is_none());
        // The sequel continues at absolute 171 as IMDb S5.
        let sequel=episode_crosswalk::resolve_absolute(&db,"tt7441658",171)
            .unwrap().unwrap();
        assert_eq!((sequel.anidb_id.as_str(),sequel.anidb_episode,sequel.season,sequel.episode),
            ("19433",1,5,1));
        let source_count:i64=db.query_row(
            "SELECT COUNT(*) FROM episode_map WHERE anidb_id='12665'
                AND anidb_season=1 AND tvdb_season BETWEEN 1 AND 4",[],
            |row|row.get(0)).unwrap();
        assert_eq!(source_count,4,"the stale open S01 row is replaced by IMDb's split");
        drop(db);
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn voted_extra_types_and_yearless_works_become_searchable(){
        let folder=std::env::temp_dir().join(format!("matchlab-voted-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let input=|name:&str,contents:&str|{
            let file=folder.join(name);
            fs::write(&file,contents).unwrap();
            file
        };
        let basics=input("basics.tsv","tconst\ttitleType\tprimaryTitle\toriginalTitle\tstartYear\n\
            tt1234567\ttvSeries\tExample Show\tExample Show\t2020\n\
            tt0000001\tshort\tVoted Short\tVoted Short\t2001\n\
            tt0000002\tshort\tSilent Short\tSilent Short\t2001\n\
            tt0000003\tvideo\tVoted Video\tVoted Video\t2002\n\
            tt0000004\ttvEpisode\tVoted Episode\tVoted Episode\t2003\n\
            tt0000005\tvideoGame\tVoted Game\tVoted Game\t2004\n\
            tt0000006\tmovie\tYearless Voted\tYearless Voted\t\\N\n\
            tt0000007\tmovie\tYearless Silent\tYearless Silent\t\\N\n");
        let akas=input("akas.tsv","titleId\tordering\ttitle\tregion\tisOriginalTitle\n\
            tt1234567\t1\tExample Show\tUS\t1\n");
        let episodes=input("episodes.tsv","parentTconst\tseasonNumber\tepisodeNumber\n\
            tt1234567\t1\t2\n");
        let ratings=input("ratings.tsv","tconst\taverageRating\tnumVotes\n\
            tt0000001\t7.0\t5\ntt0000002\t7.0\t0\ntt0000003\t7.0\t5\n\
            tt0000004\t7.0\t5\ntt0000005\t7.0\t5\ntt0000006\t7.0\t5\n");
        let animeapi=input("animeapi.tsv","imdb\tanidb\tthetvdb\ttrakt_season\n\
            tt1234567\t123\t456\t1\n");
        let animelists=input("anime-list.xml",
            "<anime-list><anime anidbid=\"123\" tvdbid=\"456\" imdbid=\"tt1234567\" \
                defaulttvdbseason=\"1\" episodeoffset=\"0\"></anime></anime-list>");
        let titles=input("anidb-titles.xml",
            "<animetitles><anime aid=\"123\"><title type=\"main\" xml:lang=\"en\">Example Show</title></anime></animetitles>");
        let db_path=folder.join("metadata.sqlite3");
        refresh_from_files_with_ratings(&db_path,&basics,&akas,&episodes,
            &animeapi,&animelists,&titles,Some(&ratings),None).unwrap();
        let db=Connection::open(&db_path).unwrap();
        let ids=["tt0000001","tt0000002","tt0000003","tt0000004","tt0000005","tt0000006","tt0000007"]
            .map(str::to_owned);
        let found=crate::tantivy_search::titles_by_ids(&db,&ids).unwrap().into_iter()
            .map(|t|t.imdb_id).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(found.into_iter().collect::<Vec<_>>(),
            ["tt0000001","tt0000003","tt0000004","tt0000006"],
            "voted short/video/episode and a voted yearless film; no unvoted extras, games or yearless");
        drop(db);
        let _=fs::remove_dir_all(&folder);
    }
    #[test]
    fn non_latin_akas_are_searchable_by_each_latin_spelling(){
        let folder=std::env::temp_dir().join(format!("matchlab-cyrillic-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let input=|name:&str,contents:&str|{
            let file=folder.join(name);
            fs::write(&file,contents).unwrap();
            file
        };
        let basics=input("basics.tsv","tconst\ttitleType\tprimaryTitle\toriginalTitle\tstartYear\n\
            tt15530436\ttvSeries\tKonets sveta\tKonets sveta\t2022\n\
            tt0468988\ttvMiniSeries\tStupen 7: Konec sveta\tStupen 7: Konec sveta\t2004\n\
            tt6751668\tmovie\tParasite\tGisaengchung\t2019\n\
            tt0072285\tmovie\tThe Travelling Players\tO thiasos\t1975\n");
        let akas=input("akas.tsv","titleId\tordering\ttitle\tregion\tisOriginalTitle\n\
            tt15530436\t1\tKonets sveta\t\\N\t1\n\
            tt15530436\t11\tКонец света\tRU\t0\n\
            tt6751668\t2\t기생충\tKR\t0\n\
            tt0072285\t2\tΨυχή του θιάσου\tGR\t0\n");
        let episodes=input("episodes.tsv","parentTconst\tseasonNumber\tepisodeNumber\n\
            tt15530436\t1\t1\n");
        // The refresh refuses empty anime sources, so they name an unrelated work.
        let animeapi=input("animeapi.tsv","imdb\tanidb\tthetvdb\ttrakt_season\n\
            tt1234567\t123\t456\t1\n");
        let animelists=input("anime-list.xml",
            "<anime-list><anime anidbid=\"123\" tvdbid=\"456\" imdbid=\"tt1234567\" \
                defaulttvdbseason=\"1\" episodeoffset=\"0\"></anime></anime-list>");
        let titles=input("anidb-titles.xml",
            "<animetitles><anime aid=\"123\"><title type=\"main\" xml:lang=\"en\">Example Show</title></anime></animetitles>");
        let db_path=folder.join("metadata.sqlite3");
        refresh_from_files(&db_path,&basics,&akas,&episodes,&animeapi,&animelists,&titles).unwrap();
        let db=Connection::open(&db_path).unwrap();
        let found=crate::tantivy_search::title_aliases_exact(&db,"konecsveta").unwrap();
        assert_eq!(found.iter().map(|t|(t.imdb_id.as_str(),t.title.as_str())).collect::<Vec<_>>(),
            [("tt15530436","Konec sveta")],"only the Russian series is titled exactly Konec sveta");
        let found=crate::tantivy_search::title_aliases_exact(&db,"konetssveta").unwrap();
        assert!(found.iter().all(|t|t.imdb_id=="tt15530436"));
        for (key,id) in [("gisaengchung","tt6751668"),("psychitouthiasou","tt0072285"),("psihitouthiasou","tt0072285")]{
            let found=crate::tantivy_search::title_aliases_exact(&db,key).unwrap();
            assert!(!found.is_empty() && found.iter().all(|t|t.imdb_id==id),"{key}");
        }
        drop(db);
        let _=fs::remove_dir_all(&folder);
    }
    #[test]
    fn full_refresh_publishes_all_required_indexes_after_aggregation(){
        let folder=std::env::temp_dir().join(format!(
            "matchlab-index-refresh-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let input=|name:&str,contents:&str|{
            let file=folder.join(name);
            fs::write(&file,contents).unwrap();
            file
        };
        let basics=input("basics.tsv","tconst\ttitleType\tprimaryTitle\toriginalTitle\tstartYear\n\
            tt1234567\ttvSeries\tExample Show\tExample Show\t2020\n");
        let akas=input("akas.tsv","titleId\tordering\ttitle\tregion\tisOriginalTitle\n\
            tt1234567\t1\tExample Show\tUS\t1\n");
        let episodes=input("episodes.tsv","parentTconst\tseasonNumber\tepisodeNumber\n\
            tt1234567\t1\t2\n");
        let animeapi=input("animeapi.tsv","imdb\tanidb\tthetvdb\ttrakt_season\n\
            tt1234567\t123\t456\t1\n");
        let animelists=input("anime-list.xml",
            "<anime-list><anime anidbid=\"123\" tvdbid=\"456\" imdbid=\"tt1234567\" \
                defaulttvdbseason=\"1\" episodeoffset=\"0\"></anime></anime-list>");
        let titles=input("anidb-titles.xml",
            "<animetitles><anime aid=\"123\"><title type=\"main\" xml:lang=\"en\">Example Show</title></anime></animetitles>");
        let db_path=folder.join("metadata.sqlite3");
        let counts=refresh_from_files(&db_path,&basics,&akas,&episodes,
            &animeapi,&animelists,&titles).unwrap();
        assert!(counts.0>0 && counts.1>0 && counts.2>0 && counts.3>0);
        let db=Connection::open(&db_path).unwrap();
        let mut stmt=db.prepare("SELECT name FROM sqlite_master WHERE type='index'").unwrap();
        let indexes=stmt.query_map([],|r|r.get::<_,String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert!(indexes.contains(&"episode_lookup_idx".to_owned()));
        assert!(indexes.contains(&"episode_by_tvdb".to_owned()));
        assert!(indexes.contains(&"episode_by_anidb_order".to_owned()));
        assert!(indexes.contains(&"anime_series_by_anidb".to_owned()));
        assert!(!indexes.contains(&"anime_lookup_idx".to_owned()));
        assert!(indexes.iter().all(|name|!name.starts_with("titles_")));
        let has_titles:i64=db.query_row("SELECT count(*) FROM sqlite_master WHERE name='titles'",
            [],|r|r.get(0)).unwrap();
        assert_eq!(has_titles,0,"the published snapshot leaves titles to Tantivy");
        let titles=crate::tantivy_search::titles_by_ids(&db,&["tt1234567".to_owned()]).unwrap();
        assert!(titles.iter().any(|t|t.title=="Example Show"),"Tantivy still serves the titles");
        let aliases:i64=db.query_row("SELECT COUNT(*) FROM anime_series_map",[],|r|r.get(0)).unwrap();
        assert!(aliases>0);
        let marker:i64=db.query_row("SELECT COUNT(*) FROM metadata_state WHERE source=?1",
            [bundled_animelists_override_marker()],|r|r.get(0)).unwrap();
        assert_eq!(marker,1,"the snapshot records its mapping pipeline revision");
        drop(stmt);drop(db);
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn staged_index_plan_retains_mapping_lookup_plans_without_title_indexes(){
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("
            CREATE TABLE anime_ids(group_id TEXT NOT NULL,type TEXT NOT NULL,
                value TEXT NOT NULL,PRIMARY KEY(group_id,type,value));
            CREATE TABLE anime_series_map(imdb_id TEXT NOT NULL,anidb_id TEXT NOT NULL,
                tvdb_id TEXT NOT NULL,trakt_season INTEGER NOT NULL,
                PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE episode_map(anidb_id TEXT NOT NULL,tvdb_id TEXT NOT NULL,
                anidb_season INTEGER NOT NULL,tvdb_season INTEGER NOT NULL,
                start INTEGER NOT NULL,end INTEGER NOT NULL,offset INTEGER NOT NULL,
                map TEXT NOT NULL);").unwrap();
        // Bulk animeApi ingestion initially maintains only primary keys.
        let index_names=|table:&str|->Vec<String>{
            let mut stmt=db.prepare(&format!("PRAGMA index_list('{table}')")).unwrap();
            let rows=stmt.query_map([],|r|r.get::<_,String>(1)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        assert!(index_names("episode_map").is_empty());
        prepare_episode_import_index(&db).unwrap();
        assert_eq!(index_names("episode_map"),vec!["episode_lookup_idx"]);
        finish_relational_indexes(&db).unwrap();
        // These calls must be safe if an operator builds indexes twice.
        prepare_episode_import_index(&db).unwrap();
        finish_relational_indexes(&db).unwrap();
        let indexes=index_names("episode_map");
        assert_eq!(indexes.len(),3);
        assert!(indexes.contains(&"episode_lookup_idx".to_string()));
        assert!(indexes.contains(&"episode_by_tvdb".to_string()));
        assert!(indexes.contains(&"episode_by_anidb_order".to_string()));
        assert_eq!(index_names("anime_ids").len(),1,
            "anime_ids already has the lookup prefix in its primary key");
        assert_eq!(index_names("anime_series_map").len(),2);
        let explain=|sql:&str|->String{
            let mut stmt=db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let rows=stmt.query_map([],|r|r.get::<_,String>(3)).unwrap();
            rows.collect::<rusqlite::Result<Vec<_>>>().unwrap().join(" | ")
        };
        assert!(explain("SELECT * FROM episode_map
            WHERE anidb_id='123' AND anidb_season>0")
            .contains("episode_lookup_idx"));
        assert!(explain("SELECT anidb_id FROM episode_map WHERE tvdb_id='456'")
            .contains("episode_by_tvdb"));
        assert!(explain("SELECT tvdb_season,offset,start FROM episode_map
            WHERE anidb_id='123' AND tvdb_season>0
            ORDER BY tvdb_season,offset,start")
            .contains("episode_by_anidb_order"));
        assert!(explain("SELECT imdb_id FROM anime_series_map WHERE anidb_id='123'")
            .contains("anime_series_by_anidb"));
        assert!(explain("SELECT value FROM anime_ids WHERE group_id='tt1' AND type='anidb'")
            .contains("sqlite_autoindex_anime_ids"));
    }
    #[test]
    fn animelists_preserves_explicit_mapping_text_and_overrides_default() {
        let folder=std::env::temp_dir().join(format!("matchlab-mapping-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let db_path=folder.join("test.sqlite3");
        let xml_path=folder.join("anime-list.xml");
        fs::write(&xml_path,br#"<anime-list><anime anidbid="123" tvdbid="456" defaulttvdbseason="1" episodeoffset="12"><mapping-list><mapping anidbseason="1" tvdbseason="1" start="3" end="7">1-3;2-4</mapping></mapping-list></anime></anime-list>"#).unwrap();
        let db=Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,tvdb_season INTEGER,start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);").unwrap();
        drop(db);
        assert_eq!(import_animelists(&db_path,&xml_path).unwrap(),1);
        let db=Connection::open(&db_path).unwrap();
        let row:(i64,i64,i64,String)=db.query_row("SELECT start,end,offset,map FROM episode_map WHERE anidb_id='123'",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(row,(3,7,12,"1-3;2-4".to_owned()));
        drop(db);
        fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn animelists_records_anidb_movies() {
        let folder=std::env::temp_dir().join(format!("matchlab-movie-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let db_path=folder.join("test.sqlite3");
        let xml_path=folder.join("anime-list.xml");
        fs::write(&xml_path,br#"<anime-list><anime anidbid="123" tvdbid="456" defaulttvdbseason="1"></anime><anime anidbid="1855" tvdbid="movie" defaulttvdbseason="1"></anime></anime-list>"#).unwrap();
        let db=Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,tvdb_season INTEGER,start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);").unwrap();
        drop(db);
        assert_eq!(import_animelists(&db_path,&xml_path).unwrap(),1);
        let db=Connection::open(&db_path).unwrap();
        let movies:Vec<String>=db.prepare("SELECT anidb_id FROM anidb_movies").unwrap()
            .query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
        assert_eq!(movies,["1855"]);
        drop(db);
        fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn animelists_imports_basic_season_and_episode_mapping() {
        let folder=std::env::temp_dir().join(format!("matchlab-anime-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let db_path=folder.join("test.sqlite3");
        let xml_path=folder.join("anime-list.xml");
        fs::write(&xml_path,br#"<anime-list><anime anidbid="123" tvdbid="456" imdbid="tt1234567" defaulttvdbseason="2" episodeoffset="12"><mapping-list><mapping anidbseason="1" tvdbseason="3" start="5" end="10" offset="4"/></mapping-list></anime></anime-list>"#).unwrap();
        let db=Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,tvdb_season INTEGER,start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);").unwrap();
        drop(db);
        let count=import_animelists(&db_path,&xml_path).unwrap();
        assert_eq!(count,2);
        let db=Connection::open(&db_path).unwrap();
        let rows:i64=db.query_row("SELECT count(*) FROM episode_map WHERE anidb_id='123' AND tvdb_id='456'",[],|r|r.get(0)).unwrap();
        assert_eq!(rows,2);
        let links:i64=db.query_row("SELECT count(*) FROM anime_series_map WHERE imdb_id='tt1234567'",[],|r|r.get(0)).unwrap();
        assert_eq!(links,1);
        drop(db);
        fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn imdb_identifier_validation_rejects_lists_and_malformed_tokens(){
        for valid in ["tt1663145","tt1809274","tt12345678","tt1234567890"]{
            assert!(valid_imdb_id(valid), "expected valid IMDb ID: {valid}");
        }
        for invalid in ["","tt","tt123456","tt12345678901","tt1234x67",
            "TT1234567","tt1663145,tt1679583","tt1234567:1:1","unknown"]{
            assert!(!valid_imdb_id(invalid), "accepted malformed IMDb ID: {invalid}");
        }
    }
    #[test]
    fn animelists_splits_multiple_imdb_ids_without_publishing_csv_ids(){
        let folder=std::env::temp_dir().join(format!("matchlab-anime-multi-imdb-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let db_path=folder.join("test.sqlite3");
        let xml_path=folder.join("anime-list.xml");
        // Real-world multi-IMDb shape, plus whitespace, duplicate and invalid IDs.
        fs::write(&xml_path,br#"<anime-list>
            <anime anidbid="123" tvdbid="456"
                imdbid=" tt1663145,tt1679583,tt1726641,tt1753855,tt1809274,tt1865375,tt1663145,invalid,tt123 "
                defaulttvdbseason="1" episodeoffset="0"></anime>
            </anime-list>"#).unwrap();
        let db=Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,tvdb_season INTEGER,start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);").unwrap();
        drop(db);
        assert_eq!(import_animelists(&db_path,&xml_path).unwrap(),1);
        let db=Connection::open(&db_path).unwrap();
        let mut stmt=db.prepare("SELECT imdb_id FROM anime_series_map ORDER BY imdb_id").unwrap();
        let ids=stmt.query_map([],|r|r.get::<_,String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(ids, vec![
            "tt1663145","tt1679583","tt1726641","tt1753855","tt1809274","tt1865375"
        ].into_iter().map(str::to_owned).collect::<Vec<_>>());
        let mappings:i64=db.query_row("SELECT count(*) FROM episode_map WHERE anidb_id='123'",
            [],|r|r.get(0)).unwrap();
        assert_eq!(mappings,1, "IMDb list must not duplicate AniDB episode mappings");
        drop(stmt);drop(db);
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn malformed_animelists_rolls_back_all_rows_and_metadata_state() {
        let folder=std::env::temp_dir().join(format!("matchlab-rollback-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let db_path=folder.join("test.sqlite3");
        let xml_path=folder.join("anime-list.xml");
        fs::write(&xml_path,br#"<anime-list><anime anidbid="123" tvdbid="456" defaulttvdbseason="1" episodeoffset="0"/></anime-list><broken"#).unwrap();
        let db=Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,tvdb_season INTEGER,start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);
            INSERT INTO episode_map VALUES('existing','999',1,1,1,10,0,'');").unwrap();
        drop(db);
        assert!(import_animelists(&db_path,&xml_path).is_err());
        let db=Connection::open(&db_path).unwrap();
        let rows:i64=db.query_row("SELECT count(*) FROM episode_map",[],|r|r.get(0)).unwrap();
        assert_eq!(rows,1,"failed XML import must not publish partial mappings");
        let old:String=db.query_row("SELECT anidb_id FROM episode_map",[],|r|r.get(0)).unwrap();
        assert_eq!(old,"existing");
        let state:i64=db.query_row("SELECT count(*) FROM metadata_state",[],|r|r.get(0)).unwrap();
        assert_eq!(state,0);
        drop(db);
        fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn failed_refresh_preserves_existing_database() {
        let folder=std::env::temp_dir().join(format!(
            "matchlab-refresh-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let target=folder.join("live.sqlite3");
        fs::write(&target,b"original database bytes").unwrap();
        let missing=folder.join("missing.tsv.gz");
        let result=refresh_from_files(&target,&missing,&missing,&missing,
            &missing,&missing,&missing);
        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(),b"original database bytes");
        let names:Vec<_>=fs::read_dir(&folder).unwrap()
            .map(|entry|entry.unwrap().file_name()).collect();
        assert_eq!(names.len(),1,"failed refresh must remove staging database");
        fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn truncated_animelists_does_not_publish_partial_rows(){
        let folder=std::env::temp_dir().join(format!("matchlab-truncated-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("metadata.sqlite3");
        let xml=folder.join("anime-list.xml");
        fs::write(&xml,br#"<anime-list><anime anidbid="123" tvdbid="456" defaulttvdbseason="1">"#).unwrap();
        let db=Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,tvdb_season INTEGER,start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER,PRIMARY KEY(imdb_id,anidb_id,tvdb_id,trakt_season));
            CREATE TABLE metadata_state(source TEXT PRIMARY KEY,updated_at TEXT,row_count INTEGER);").unwrap();
        drop(db);
        assert!(import_animelists(&path,&xml).is_err());
        let db=Connection::open(&path).unwrap();
        let rows:i64=db.query_row("SELECT count(*) FROM episode_map",[],|r|r.get(0)).unwrap();
        assert_eq!(rows,0);
        let state:i64=db.query_row("SELECT count(*) FROM metadata_state",[],|r|r.get(0)).unwrap();
        assert_eq!(state,0);
        drop(db);
        fs::remove_dir_all(&folder).unwrap();
    }
    #[test]
    fn malformed_tsv_rows_are_skipped_without_shifting_columns(){
        let folder=std::env::temp_dir().join(format!("matchlab-tsv-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("records.tsv");
        fs::write(&path,b"first\tsecond\tthird\nvalid\ta\tb\nmissing\tfield\nvalid2\tc\td\n").unwrap();
        let mut input=reader(&path).unwrap();
        let h=input.headers().unwrap().clone();
        let mut valid=Vec::new();
        for row in input.records(){
            let r=row.unwrap();
            if r.len()!=h.len(){continue;}
            valid.push(r.get(0).unwrap().to_owned());
        }
        assert_eq!(valid,vec!["valid","valid2"]);
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn imdb_tsv_preserves_literal_quotes_and_tabs(){
        let folder=std::env::temp_dir().join(format!("matchlab-quotes-{}-{}",
            std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&folder).unwrap();
        let path=folder.join("quotes.tsv");
        fs::write(&path,r#"id	title	region
1	The "Great" Escape	US
2	A "Quoted" Movie	NO
"#).unwrap();
        let mut input=reader(&path).unwrap();
        let h=input.headers().unwrap().clone();
        assert_eq!(h.len(),3);
        let rows=input.records().collect::<Result<Vec<_>,_>>().unwrap();
        assert_eq!(rows.len(),2);
        assert_eq!(rows[0].len(),3);
        assert_eq!(rows[0].get(1),Some("The \"Great\" Escape"));
        assert_eq!(rows[1].get(1),Some("A \"Quoted\" Movie"));
        fs::remove_dir_all(folder).unwrap();
    }
    #[test]
    fn normalization(){
        assert_eq!(clean("Pokémon and Friends!"),"pokemonfriends");
        assert_eq!(clean("Bobs Burgers"),"bobsburgers");
    }
}
