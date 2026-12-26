//! The titles worth searching an indexer for when only an id is known: GET or
//! POST /search/titles. The reverse of /search.
use crate::{AppState, CachedQuery, anidb_matcher, episode_crosswalk, metadata_import::valid_imdb_id, open_db,
    tantivy_search, title_normalization::{clean_title, is_non_latin_letter, latin_romanizations,
    native_search_text, search_text}};
use axum::{extract::{Query, State}, http::StatusCode, Json};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// Not counting the original title in its own script.
const MAX_TITLES:usize=3;

#[derive(Debug,Deserialize,Default)]
pub struct TitlesRequest {
    imdb_id:Option<String>,
    anidb_id:Option<String>,
    season:Option<i64>,
    episode:Option<i64>,
}

/// How anime releases number the requested episode: "One Piece 1089".
#[derive(Debug,PartialEq,Serialize)]
struct AnimeEpisode {title:String,episode:i64}

#[derive(Debug,Default,Serialize)]
struct SearchTitles {
    /// None for an AniDB work without exactly one IMDb link.
    imdb_id:Option<String>,
    titles:Vec<String>,
    year:Option<i32>,
    #[serde(rename="type")]
    kind:Option<&'static str>,
    season:Option<i64>,
    episode:Option<i64>,
    anime:Vec<AnimeEpisode>,
}

enum Target {Imdb(String),Anidb(String)}

fn validate(request:&TitlesRequest)->Result<Target,String>{
    if request.season.is_some_and(|season|!(0..=9_999).contains(&season)){
        return Err("season must be between 0 and 9999".into());
    }
    if request.episode.is_some_and(|episode|!(1..=99_999).contains(&episode)){
        return Err("episode must be between 1 and 99999".into());
    }
    match (&request.imdb_id,&request.anidb_id){
        (Some(id),None) if valid_imdb_id(id)&&(request.season.is_some()||request.episode.is_none())=>
            Ok(Target::Imdb(id.clone())),
        (None,Some(id)) if request.season.is_none()&&id.len()<=20&&id.bytes().all(|b|b.is_ascii_digit())=>
            id.parse::<u64>().ok().filter(|id|*id>0).map(|id|Target::Anidb(id.to_string()))
                .ok_or("invalid AniDB id".into()),
        _=>Err("provide either imdb_id with optional season and episode, or anidb_id with optional episode".into()),
    }
}

/// Search engines match every word, so a title that adds words to a chosen
/// one ("Demon Slayer: Kimetsu no Yaiba") finds nothing new.
fn choose(candidates:impl IntoIterator<Item=String>,native:Option<String>)->Vec<String>{
    let mut chosen:Vec<String>=Vec::new();
    for title in candidates{
        let title=search_text(&title);
        let words:BTreeSet<_>=title.split(' ').collect();
        if title.is_empty()||chosen.iter().any(|old|old.split(' ').all(|word|words.contains(word))){continue;}
        chosen.push(title);
        if chosen.len()==MAX_TITLES{break;}
    }
    if let Some(native)=native.filter(|title|!chosen.contains(title)){chosen.push(native);}
    chosen
}

/// The romanized main title of an AniDB work, then its official English one.
fn anidb_titles(db:&Connection,id:&str)->rusqlite::Result<Vec<String>>{
    db.prepare_cached("SELECT title FROM anidb_titles WHERE anidb_id=?1
        AND (title_type='main' OR (title_type='official' AND language='en'))
        ORDER BY title_type<>'main',title")?
        .query_map([id],|row|row.get(0))?.collect()
}

/// The title of an AniDB work in the script of its main title's language.
fn anidb_native(db:&Connection,id:&str)->rusqlite::Result<Option<String>>{
    let titles=db.prepare_cached("SELECT o.title FROM anidb_titles m JOIN anidb_titles o
          ON o.anidb_id=m.anidb_id AND o.title_type='official'
            AND o.language LIKE CASE m.language WHEN 'x-jat' THEN 'ja' WHEN 'x-kot' THEN 'ko'
              WHEN 'x-zht' THEN 'zh%' WHEN 'x-tht' THEN 'th' ELSE m.language END
        WHERE m.anidb_id=?1 AND m.title_type='main' ORDER BY o.language,o.title")?
        .query_map([id],|row|row.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(titles.iter().find_map(|title|native_search_text(title)))
}

/// IMDb gives original titles in Latin letters and does not say which aka is
/// the original one in its own script. It is the one that spells the original
/// title, or the one of a region that also lists that Latin spelling.
fn imdb_native(rows:&[tantivy_search::TitleAlias])->Option<String>{
    let own=|original:bool|rows.iter().find(|row|row.ordering==0&&row.region.is_none()&&row.original==original);
    let original=own(true)?;
    if let Some(native)=native_search_text(&original.title){return Some(native);}
    // "Avatar" and "X2" are spelled like that in every script without being foreign.
    let main=own(false).map(|row|search_text(&row.title)).unwrap_or_default();
    let words=search_text(&original.title);
    if words.split(' ').all(|word|main.split(' ').any(|other|other==word)){return None;}
    let mut akas:Vec<_>=rows.iter().filter(|row|row.ordering>0).collect();
    akas.sort_by_key(|row|row.ordering);
    let spells=|title:&str|latin_romanizations(title).iter().any(|latin|clean_title(latin)==original.clean);
    let native=|row:&&&tantivy_search::TitleAlias|row.title.chars().any(is_non_latin_letter);
    akas.iter().filter(native).find(|row|spells(&row.title)).or_else(||
        akas.iter().filter(|row|row.region.is_some()&&row.clean==original.clean)
            .find_map(|latin|akas.iter().filter(native)
                .find(|row|row.region==latin.region&&latin_romanizations(&row.title).is_empty()))
    ).and_then(|row|native_search_text(&row.title))
}

/// The AniDB work an IMDb title starts with: its first mapped season.
fn first_work(db:&Connection,imdb:&str)->rusqlite::Result<Option<String>>{
    db.query_row_cached("SELECT anidb_id FROM anime_series_map WHERE imdb_id=?1
        ORDER BY trakt_season=0,trakt_season,CAST(anidb_id AS INTEGER) LIMIT 1",[imdb],|row|row.get(0)).optional()
}

/// The episode counted from the first season. None unless IMDb knows every
/// season up to this one and the episode is inside its season.
fn running_number(db:&Connection,imdb:&str,season:i64,episode:i64)->rusqlite::Result<Option<i64>>{
    let (seasons,before,last)=db.query_row_cached("SELECT COUNT(*),
            COALESCE(SUM(CASE WHEN season<?2 THEN max_episode END),0),
            COALESCE(MAX(CASE WHEN season=?2 THEN max_episode END),0)
        FROM season_episodes WHERE imdb_id=?1 AND season BETWEEN 1 AND ?2",
        rusqlite::params![imdb,season],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?)))?;
    Ok((season>0&&seasons==season&&episode<=last).then_some(before+episode))
}

/// (AniDB id, its episode, season, episode)
type Coordinate=(String,i64,i64,i64);
/// (AniDB id, season, start, end, offset, explicit pairs)
type SeasonPart=(String,i64,i64,i64,i64,String);

/// Anime-Lists' TVDB seasons, read as search terms. Only an identity needs the
/// verified crosswalk.
fn coordinates(db:&Connection,column:&str,id:&str)->rusqlite::Result<Vec<SeasonPart>>{
    db.prepare_cached(&format!("SELECT DISTINCT e.anidb_id,e.tvdb_season,e.start,e.end,e.offset,e.map
        FROM anime_series_map l JOIN episode_map e ON e.anidb_id=l.anidb_id
        WHERE l.{column}=?1 AND e.anidb_season>0 AND e.tvdb_season>0 ORDER BY e.offset DESC"))?
        .query_map([id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)))?.collect()
}
fn inside(episode:i64,start:i64,end:i64)->bool{episode>=start.max(1)&&(end<=0||episode<=end)}

fn part_of_season(db:&Connection,imdb:&str,season:i64,episode:i64)->rusqlite::Result<Option<(String,i64)>>{
    // The latest part that has the episode wins: an earlier one may be open-ended.
    Ok(coordinates(db,"imdb_id",imdb)?.into_iter().filter(|row|row.1==season)
        .find_map(|(id,_,start,end,offset,map)|{
            let pairs=episode_crosswalk::explicit_pairs(&map);
            let own=if pairs.is_empty(){Some(episode-offset).filter(|own|inside(*own,start,end))}
                else{pairs.iter().find(|pair|pair.1==episode).map(|pair|pair.0)};
            own.map(|own|(id,own))
        }))
}
fn season_of_part(db:&Connection,anidb:&str,own:i64)->rusqlite::Result<Option<Coordinate>>{
    Ok(coordinates(db,"anidb_id",anidb)?.into_iter().find_map(|(id,season,start,end,offset,map)|{
        let pairs=episode_crosswalk::explicit_pairs(&map);
        let episode=if pairs.is_empty(){inside(own,start,end).then_some(own+offset)}
            else{pairs.iter().find(|pair|pair.0==own).map(|pair|pair.1)};
        episode.filter(|episode|*episode>0).map(|episode|(id,own,season,episode))
    }))
}

fn for_imdb(db:&Connection,imdb:&str,season:Option<i64>,episode:Option<i64>,own:Option<(String,i64)>)
    ->Result<SearchTitles,String>{
    let sql=|error:rusqlite::Error|error.to_string();
    // Ordering 0 holds IMDb's own primary and original title; the rest are akas.
    let all=tantivy_search::titles_by_ids(db,&[imdb.to_owned()])?;
    let rows:Vec<_>=all.iter()
        .filter(|row|row.ordering==0&&row.region.is_none()).collect();
    let title=|original:bool|rows.iter().find(|row|row.original==original).map(|row|row.title.clone());
    let work=first_work(db,imdb).map_err(sql)?;
    let candidates:Vec<_>=match &work{
        // Releases use AniDB's romanization, not IMDb's ("Sôsô no Furîren").
        Some(id)=>anidb_titles(db,id).map_err(sql)?.into_iter().chain(title(false)).collect(),
        None=>title(false).into_iter()
            .chain(title(true).filter(|title|!title.chars().any(is_non_latin_letter))).collect(),
    };
    let native=match &work{
        Some(id)=>anidb_native(db,id).map_err(sql)?,
        None=>imdb_native(&all),
    };
    let mut anime=Vec::new();
    if let (Some(work),Some(season),Some(episode))=(&work,season,episode){
        let own=match own{
            Some(own)=>Some(own),
            None=>part_of_season(db,imdb,season,episode).map_err(sql)?,
        };
        // The first work's own numbers already run from the start.
        let running=if own.as_ref().is_some_and(|(id,_)|id==work){None}
            else{running_number(db,imdb,season,episode).map_err(sql)?};
        for (id,episode) in own.into_iter().chain(running.map(|episode|(work.clone(),episode))){
            anime.extend(anime_episode(db,&id,episode)?);
        }
    }
    Ok(SearchTitles{
        imdb_id:Some(imdb.to_owned()),
        titles:choose(candidates,native),
        year:rows.first().map(|row|row.year).filter(|year|*year>0),
        kind:rows.first().map(|row|if row.category=="series"{"series"}else{"movie"}),
        season,episode,anime,
    })
}

fn anime_episode(db:&Connection,anidb:&str,episode:i64)->Result<Option<AnimeEpisode>,String>{
    Ok(anidb_titles(db,anidb).map_err(|e|e.to_string())?.first().map(|title|search_text(title))
        .filter(|title|!title.is_empty()).map(|title|AnimeEpisode{title,episode}))
}

fn for_anidb(db:&Connection,anidb:&str,episode:Option<i64>)->Result<SearchTitles,String>{
    let sql=|error:rusqlite::Error|error.to_string();
    let mut imdb:Vec<String>=db.prepare_cached("SELECT DISTINCT imdb_id FROM anime_series_map WHERE anidb_id=?1")
        .map_err(sql)?.query_map([anidb],|row|row.get(0)).map_err(sql)?.collect::<Result<_,_>>().map_err(sql)?;
    imdb.retain(|id|valid_imdb_id(id));
    let row=if imdb.len()==1{tantivy_search::titles_by_ids(db,&imdb)?.into_iter().next()}else{None};
    let movie=anidb_matcher::is_movie(db,anidb)?||row.as_ref().is_some_and(|row|row.category!="series");
    let place=match episode{
        Some(episode) if !movie=>season_of_part(db,anidb,episode).map_err(sql)?,
        _=>None,
    };
    // A part of a series is also released under the series' titles.
    if let (Some(row),Some((id,own,season,episode)))=(&row,&place){
        return for_imdb(db,&row.imdb_id,Some(*season),Some(*episode),Some((id.clone(),*own)));
    }
    let titles=choose(anidb_titles(db,anidb).map_err(sql)?,anidb_native(db,anidb).map_err(sql)?);
    Ok(SearchTitles{
        kind:(!titles.is_empty()).then_some(if movie{"movie"}else{"series"}),
        titles,
        imdb_id:row.as_ref().map(|row|row.imdb_id.clone()),
        year:row.map(|row|row.year).filter(|year|*year>0),
        season:place.as_ref().map(|place|place.2),
        episode:place.map(|place|place.3).or(episode),
        anime:match episode{
            Some(episode) if !movie=>anime_episode(db,anidb,episode)?.into_iter().collect(),
            _=>Vec::new(),
        },
    })
}

async fn respond(state:AppState,request:TitlesRequest)->(StatusCode,Json<Value>){
    if !crate::matching_available(&state){return crate::indexing_response();}
    let target=match validate(&request){
        Ok(target)=>target,
        Err(error)=>return (StatusCode::BAD_REQUEST,Json(json!({"error":error}))),
    };
    let Ok(permit)=state.match_slots.clone().acquire_owned().await else{
        return (StatusCode::SERVICE_UNAVAILABLE,Json(json!({"error":"search is unavailable"})));
    };
    let result=tokio::task::spawn_blocking(move||{
        let _permit=permit;
        let db=open_db(&state.db).map_err(|e|e.to_string())?;
        match target{
            Target::Imdb(id)=>for_imdb(&db,&id,request.season,request.episode,None),
            Target::Anidb(id)=>for_anidb(&db,&id,request.episode),
        }
    }).await.map_err(|e|e.to_string()).and_then(|result|result);
    match result{
        Ok(titles)=>(StatusCode::OK,Json(json!(titles))),
        Err(error)=>(StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":error}))),
    }
}

pub async fn get_titles(State(state):State<AppState>,Query(request):Query<TitlesRequest>)
    ->(StatusCode,Json<Value>){respond(state,request).await}
pub async fn post_titles(State(state):State<AppState>,Json(request):Json<TitlesRequest>)
    ->(StatusCode,Json<Value>){respond(state,request).await}

#[cfg(test)]
mod tests{
    use super::*;

    fn catalogue()->Connection{
        let db=Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE titles(
            imdb_id TEXT,title TEXT,clean_title TEXT,year INTEGER,category TEXT,
            region TEXT,original INTEGER,ordering INTEGER,type TEXT);
            CREATE TABLE anidb_titles(anidb_id TEXT,title TEXT,clean_title TEXT,title_type TEXT,language TEXT);
            CREATE TABLE anime_series_map(imdb_id TEXT,anidb_id TEXT,tvdb_id TEXT,trakt_season INTEGER);
            CREATE TABLE anime_ids(group_id TEXT,type TEXT,value TEXT);
            CREATE TABLE anidb_movies(anidb_id TEXT PRIMARY KEY);
            CREATE TABLE season_episodes(imdb_id TEXT,season INTEGER,episode_count INTEGER,max_episode INTEGER);
            CREATE TABLE episode_map(anidb_id TEXT,tvdb_id TEXT,anidb_season INTEGER,tvdb_season INTEGER,
                start INTEGER,end INTEGER,offset INTEGER,map TEXT);
            INSERT INTO anime_series_map VALUES('tt0000001','10','100',1),('tt0000001','14','100',0),
                ('tt0000005','50','',0),('tt0000001','17','100',4),('bad','60','600',0);
            INSERT INTO episode_map VALUES('10','100',1,1,0,0,0,''),('14','100',1,4,1,16,0,''),('17','100',1,4,1,0,16,''),
                ('60','600',1,2,1,12,0,'');
            INSERT INTO season_episodes VALUES('tt0000001',1,25,25),('tt0000001',2,12,12),
                ('tt0000001',3,22,22),('tt0000001',4,30,30);
            INSERT INTO anidb_movies VALUES('50');").unwrap();
        for (id,title,kind,language) in [("10","Shingeki no Kyojin","main","x-jat"),
            ("10","Attack on Titan","official","en"),("10","L'Attaque des Titans","official","fr"),
            ("10","進撃の巨人 attack on titan","official","ja"),("10","진격의 거인","official","ko"),
            ("14","Shingeki no Kyojin: The Final Season","main","x-jat"),
            ("50","Sen to Chihiro no Kamikakushi","main","x-jat"),("50","Spirited Away","official","en"),
            ("77","Orphan`s Work","main","x-jat"),
            ("17","Shingeki no Kyojin: Kanketsu Hen","main","x-jat"),("60","Unlinked Second","main","x-jat")]{
            db.execute("INSERT INTO anidb_titles VALUES(?1,?2,?3,?4,?5)",
                rusqlite::params![id,title,clean_title(title),kind,language]).unwrap();
        }
        for (id,title,year,kind,original,ordering) in [
            ("tt0000001","Attack on Titan",2013,"tvSeries",0,0),
            ("tt0000001","Shingeki no kyojin",2013,"tvSeries",1,0),
            ("tt0000002","Money Heist",2017,"tvSeries",0,0),
            ("tt0000002","La casa de papel",2017,"tvSeries",1,0),
            ("tt0000002","Haus des Geldes",2017,"tvSeries",0,7),
            ("tt0000003","The Handmaid's Tale: d'Amélie!",2017,"movie",0,0),
            ("tt0000004","Watch Out",1966,"movie",0,0),
            ("tt0000004","Берегись",1966,"movie",1,0),
            ("tt0000005","Spirited Away",2001,"movie",0,0),
        ]{
            let category=if kind=="tvSeries"{"series"}else{"movie"};
            db.execute("INSERT INTO titles VALUES(?1,?2,?3,?4,?5,'',?6,?7,?8)",
                rusqlite::params![id,title,clean_title(title),year,category,original,ordering,kind]).unwrap();
        }
        db
    }
    fn anime(result:&SearchTitles)->Vec<(&str,i64)>{
        result.anime.iter().map(|row|(row.title.as_str(),row.episode)).collect()
    }

    #[test]
    fn imdb_ids_get_the_titles_releases_use(){
        let db=catalogue();
        let find=|id:&str|for_imdb(&db,id,None,None,None).unwrap();
        // Main and original title, no other language.
        let series=find("tt0000002");
        assert_eq!(series.titles,["money heist","la casa de papel"]);
        assert_eq!((series.year,series.kind),(Some(2017),Some("series")));
        // Punctuation and accents are gone; an original title in
        // another script is one title more.
        assert_eq!(find("tt0000003").titles,["the handmaids tale d amelie"]);
        assert_eq!(find("tt0000004").titles,["watch out","Берегись"]);
        assert!(find("tt0000009").titles.is_empty());
        assert_eq!(find("tt0000005").kind,Some("movie"));
    }

    #[test]
    fn finds_the_original_title_in_its_own_script(){
        let db=catalogue();
        for (id,title,region,original,ordering) in [
            // Spelled like the original title.
            ("tt0000011","Come and See","",0,0),("tt0000011","Idi i smotri","",1,0),
            ("tt0000011","Иди и дивись","UA",0,3),("tt0000011","Иди и смотри","RU",0,4),
            // Listed by the region that also has the Latin spelling.
            ("tt0000012","Seven Samurai","",0,0),("tt0000012","Shichinin no samurai","",1,0),
            ("tt0000012","七武士","CN",0,2),("tt0000012","Shichi-nin no samurai","JP",0,3),
            ("tt0000012","七人の侍","JP",0,4),
            // English titles, whatever other regions call them.
            ("tt0000013","Avatar","",0,0),("tt0000013","Аватар","RU",0,2),
            ("tt0000014","X2: X-Men United","",0,0),("tt0000014","X2","",1,0),
            ("tt0000014","X2","JP",0,2),("tt0000014","X-MEN2 ミュータント","JP",0,3),
            // Foreign, but without a sign of which aka is the original.
            ("tt0000015","The Intouchables","",0,0),("tt0000015","Intouchables","",1,0),
            ("tt0000015","最強のふたり","JP",0,2),
        ]{
            db.execute("INSERT INTO titles VALUES(?1,?2,?3,1985,'movie',?4,?5,?6,'movie')",
                rusqlite::params![id,title,clean_title(title),region,original,ordering]).unwrap();
        }
        let last=|id:&str|for_imdb(&db,id,None,None,None).unwrap().titles.pop().unwrap();
        assert_eq!(last("tt0000011"),"Иди и смотри");
        assert_eq!(last("tt0000012"),"七人の侍");
        assert_eq!(last("tt0000013"),"avatar");
        assert_eq!(last("tt0000014"),"x2");
        assert_eq!(last("tt0000015"),"intouchables");
    }

    #[test]
    fn anime_episodes_get_their_own_and_running_number(){
        let db=catalogue();
        let result=for_imdb(&db,"tt0000001",Some(4),Some(5),None).unwrap();
        assert_eq!(result.titles,["shingeki no kyojin","attack on titan","進撃の巨人"]);
        assert_eq!(anime(&result),[("shingeki no kyojin the final season",5),("shingeki no kyojin",64)]);
        // The AniDB id of that part leads to the same search.
        let part=for_anidb(&db,"14",Some(5)).unwrap();
        assert_eq!((part.season,part.episode,&part.titles),(Some(4),Some(5),&result.titles));
        assert_eq!(part.anime,result.anime);
        // A later part of the season continues its numbers.
        assert_eq!(anime(&for_imdb(&db,"tt0000001",Some(4),Some(18),None).unwrap()),
            [("shingeki no kyojin kanketsu hen",2),("shingeki no kyojin",77)]);
        // The first season has one number, and unknown episodes get none.
        assert_eq!(anime(&for_imdb(&db,"tt0000001",Some(1),Some(5),None).unwrap()),[("shingeki no kyojin",5)]);
        assert!(for_imdb(&db,"tt0000001",Some(6),Some(1),None).unwrap().anime.is_empty());
        assert!(for_imdb(&db,"tt0000002",Some(1),Some(1),None).unwrap().anime.is_empty());
    }

    #[test]
    fn anidb_works_without_an_imdb_episode_use_their_own_titles(){
        let db=catalogue();
        let whole=for_anidb(&db,"14",None).unwrap();
        assert_eq!(whole.titles,["shingeki no kyojin the final season"]);
        assert_eq!((whole.kind,whole.anime.len()),(Some("series"),0));
        let orphan=for_anidb(&db,"77",Some(3)).unwrap();
        assert_eq!((orphan.titles.as_slice(),orphan.season),(["orphans work".to_owned()].as_slice(),None));
        assert_eq!(anime(&orphan),[("orphans work",3)]);
        let unlinked=for_anidb(&db,"60",Some(3)).unwrap();
        assert_eq!((unlinked.titles.as_slice(),unlinked.season,unlinked.episode),
            (["unlinked second".to_owned()].as_slice(),Some(2),Some(3)));
        db.execute("DROP TABLE anidb_movies",[]).unwrap(); // older metadata
        let movie=for_anidb(&db,"50",Some(1)).unwrap();
        assert_eq!((movie.kind,movie.year,movie.anime.len()),(Some("movie"),Some(2001),0));
        assert_eq!((movie.imdb_id.as_deref(),orphan.imdb_id),(Some("tt0000005"),None));
        assert!(for_anidb(&db,"999",Some(1)).unwrap().titles.is_empty());
    }

    #[test]
    fn a_longer_title_with_the_same_words_is_not_searched(){
        let choose=|titles:&[&str]|choose(titles.iter().map(|title|title.to_string()),None);
        assert_eq!(choose(&["Kimetsu no Yaiba","Demon Slayer","Demon Slayer: Kimetsu no Yaiba"]),
            ["kimetsu no yaiba","demon slayer"]);
        assert_eq!(choose(&["A","B","C","D"]).len(),MAX_TITLES);
    }

    #[test]
    fn rejects_incomplete_or_mixed_ids(){
        let request=|json:&str|validate(&serde_json::from_str(json).unwrap()).is_ok();
        for good in [r#"{"imdb_id":"tt1234567"}"#,r#"{"imdb_id":"tt1234567","season":1}"#,
            r#"{"imdb_id":"tt1234567","season":1,"episode":2}"#,r#"{"anidb_id":"69","episode":2}"#]{
            assert!(request(good),"{good}");
        }
        for bad in ["{}",r#"{"imdb_id":"x"}"#,r#"{"imdb_id":"tt1234567","episode":2}"#,
            r#"{"imdb_id":"tt1234567","anidb_id":"69"}"#,r#"{"anidb_id":"69","season":1}"#,
            r#"{"anidb_id":"0"}"#,r#"{"anidb_id":""}"#,r#"{"anidb_id":"69","episode":0}"#]{
            assert!(!request(bad),"{bad}");
        }
    }
}
