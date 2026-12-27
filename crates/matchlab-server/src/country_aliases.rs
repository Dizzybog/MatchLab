//! MatchLab country-qualified TV-series alias expansion.
//! Only an explicit trailing country marker is expanded; language tags are not countries.
use crate::imdb_matcher::clean_title;
use std::collections::HashSet;

const COUNTRIES:&[(&str,&[&str])]=&[
("US",&["us","usa","united states","america"]),
("UK",&["uk","gb","britain","united kingdom"]),
("NO",&["no","norway","norge","norsk"]),
("SE",&["se","sweden","sverige"]),
("DK",&["dk","denmark","danmark"]),
("FI",&["fi","finland","suomi"]),
("DE",&["de","germany","deutschland"]),
("FR",&["fr","france"]),
("ES",&["es","spain","espana","españa"]),
("IT",&["it","italy","italia"]),
("CA",&["ca","canada"]),
("AU",&["au","australia"]),
("NZ",&["nz","new zealand"]),
("JP",&["jp","japan"]),
("KR",&["kr","south korea","korea"]),
("IN",&["in","india"]),
("BR",&["br","brazil","brasil"]),
("MX",&["mx","mexico","méxico"]),
("PL",&["pl","poland","polska"]),
("NL",&["nl","netherlands","holland"]),
];
fn is_stop(token:&str)->bool{
    let t=token.to_ascii_lowercase();
    if matches!(t.as_str(),"4k"|"uhd"|"bluray"|"blu-ray"|"bdrip"|"brrip"|"webrip"|
        "hdrip"|"dvdrip"|"x264"|"x265"|"h264"|"h265"|"hevc"|"av1"|
        "nf"|"netflix"|"amzn"|"amazon"|"2160p"|"1080p"|"720p"|"576p"|"480p"){return true;}
    if t.len()==4&&t.starts_with("20")&&t.bytes().all(|c|c.is_ascii_digit()){return true;}
    if t.len()==4&&t.starts_with("19")&&t.bytes().all(|c|c.is_ascii_digit()){return true;}
    if t.starts_with('s')&&t.len()>1&&t.as_bytes()[1].is_ascii_digit(){return true;}
    if t.ends_with('p')&&t[..t.len()-1].bytes().all(|c|c.is_ascii_digit()){return true;}
    if t.len()>=3&&t.contains('x')&&t.split_once('x').is_some_and(|(a,b)|
        !a.is_empty()&&!b.is_empty()&&a.bytes().all(|c|c.is_ascii_digit())
        &&b.bytes().all(|c|c.is_ascii_digit())){return true;}
    false
}
/// A country marker explicitly present at the end of the release title,
/// before technical tags. This is independent of the host's locale.
#[cfg(test)]
pub fn qualified(raw:&str)->Option<(&'static str,Vec<String>)>{
    qualified_after_title(raw,"")
}

/// [`qualified`], starting where the parsed title begins in the release:
/// a leading site banner ("www.Torrenting.com - The.Traitors.UK.S03E05")
/// is not part of the country-qualified title.
pub fn qualified_after_title(raw:&str,parsed_title:&str)->Option<(&'static str,Vec<String>)>{
    let normalized=raw.replace(['.','_','-','(',')']," ");
    let mut words:Vec<_>=normalized.split_whitespace().collect();
    let title_normalized=parsed_title.replace(['.','_','-',':','(',')']," ");
    let title_words:Vec<_>=title_normalized.split_whitespace().collect();
    if !title_words.is_empty()
        && let Some(start)=words.windows(title_words.len()).position(|window|
            window.iter().zip(&title_words).all(|(a,b)|a.eq_ignore_ascii_case(b)))
    {
        words.drain(..start);
    }
    let stop=words.iter().position(|w|is_stop(w)).unwrap_or(words.len());
    let title=words[..stop].join(" ");
    let title=title.trim();
    if title.is_empty(){return None;}
    let lower=title.to_lowercase();
    for (code,aliases) in COUNTRIES {
        // Match and strip in the SAME string: Unicode lowercasing can
        // change UTF-8 length (UK -> uk). Offsets into `lower` cannot be
        // applied to the original title without cutting a code point.
        // Select the longest suffix without sorting/allocating each table.
        let alias=aliases.iter().copied().filter(|alias|
            lower.strip_suffix(alias).is_some_and(|prefix|prefix.ends_with(' ')))
            .max_by_key(|alias|alias.len());
        let Some(alias)=alias else{continue;};
        let prefix=lower.strip_suffix(alias).expect("matched country suffix").trim_end();
        if prefix.is_empty(){continue;}
        let mut seen=HashSet::new();
        let mut out=Vec::new();
        for variant in std::iter::once(*code).chain(aliases.iter().copied()){
            // IMDb also writes "Whose Line Is It Anyway? US Version".
            for suffix in [""," version"]{
                let key=clean_title(&format!("{prefix} {variant}{suffix}"));
                if !key.is_empty()&&seen.insert(key.clone()){out.push(key);}
            }
        }
        return Some((*code,out));
    }
    None
}
/// The alias names the edition of another country: "Whose Line Is It Anyway?
/// US Version" for a release of the UK one.
pub fn names_other_edition(alias:&str,title:&str,country:&str)->bool{
    let lower=alias.to_lowercase();
    let alias=lower.strip_suffix(" version").unwrap_or(&lower);
    qualified_after_title(alias,"").is_some_and(|(code,keys)|
        code!=country&&keys.contains(&clean_title(&format!("{title} {code}"))))
}
#[cfg(test)]
pub fn candidates(raw:&str)->Vec<String>{
    qualified(raw).map(|(_,aliases)|aliases).unwrap_or_default()
}
#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn country_edition(){let c=candidates("The Voice US S03E01 1080p");
        assert!(c.contains(&"thevoiceusa".to_string()));assert!(c.contains(&"thevoiceunitedstates".to_string()));}
    #[test]fn country_in_parentheses(){
        assert_eq!(qualified_after_title("The Office (UK) - S01E01 - Downsize","The Office").unwrap().0,"UK");
    }
    #[test]fn aliases_that_name_another_edition(){
        let other=|alias|names_other_edition(alias,"Whose Line Is It Anyway","UK");
        assert!(other("Whose Line Is It Anyway? US Version"));
        assert!(other("Whose Line is it Anyway? (USA)"));
        assert!(!other("Whose Line Is It Anyway? (UK)"));
        assert!(!other("Whose Line Is It Anyway?"));
        assert!(!other("Some Other Show US"));
    }
    #[test]fn explicit_region_only_when_title_has_country_suffix(){
        assert_eq!(qualified("The Voice Norge S01E01").unwrap().0,"NO");
        assert_eq!(qualified("The Voice UK S01E01").unwrap().0,"UK");
        assert_eq!(qualified("Example.2020.1080p"),None);
        assert_eq!(qualified("Example.MULTI.1080p"),None);
        assert_eq!(qualified("Norway.S01E01"),None,
            "a country alone is not an explicit title qualifier");
    }
    #[test]fn a_leading_site_banner_is_not_part_of_the_title(){
        let (code,aliases)=qualified_after_title(
            "www.Torrenting.com - The.Traitors.UK.S03E05.1080p.AV1.10bit-MeGusta","The Traitors").unwrap();
        assert_eq!(code,"UK");
        assert!(aliases.contains(&"thetraitorsuk".to_string()),"{aliases:?}");
        // Without the parsed title the banner still ends up in the key.
        assert!(!candidates("www.Torrenting.com - The.Traitors.UK.S03E05").contains(&"thetraitorsuk".to_string()));
    }
    #[test]fn ignores_language_tags(){assert!(candidates("The Voice MULTI S03E01").is_empty());}
    #[test]fn nordic(){assert!(candidates("The Voice Norge S01E01").contains(&"thevoiceno".to_string()));}
    #[test]fn unicode_lowercase_length_changes_preserve_country_prefix(){
        for (raw,expected) in [
            ("The Voice UK S01E01","The Voice UK S01E01"),
            ("The Voice KR S01E01","The Voice KR S01E01"),
            ("The Voice South Korea S01E01","The Voice South Korea S01E01"),
        ] {
            assert_eq!(qualified(raw),qualified(expected),"{raw}");
        }
    }
}
