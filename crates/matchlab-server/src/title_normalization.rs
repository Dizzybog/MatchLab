//! Shared title normalization. Independent IMDb and AniDB matchers reuse
//! the same normalization contract without depending on each other.
use unicode_normalization::UnicodeNormalization;

fn ascii_fold(input:&str)->String{
    // NFKD leaves these Latin letters whole, so they would be dropped.
    let lower=input.to_lowercase()
        .replace('æ',"ae").replace('ø',"o").replace('œ',"oe")
        .replace('ß',"ss").replace('ł',"l").replace('đ',"d")
        .replace('ı',"i").replace('þ',"th").replace('ð',"d").replace('ħ',"h");
    lower.nfkd().filter(|c|c.is_ascii()).collect()
}

fn ascii_words(input:&str)->Vec<String>{
    ascii_fold(input).split(|c:char|!c.is_ascii_alphanumeric())
        .filter(|word|!word.is_empty() && *word!="and")
        .map(str::to_owned).collect()
}

/// Greek, Cyrillic, CJK and other scripts that the compact ASCII key drops.
/// Accented Latin letters fold to ASCII and are not affected.
pub(crate) fn is_non_latin_letter(c:char)->bool{
    c.is_alphabetic() && c>='\u{0370}' && !('\u{1E00}'..='\u{1EFF}').contains(&c)
}

/// Every word in its own script: Latin words fold to ASCII as before, words
/// in another script (Cyrillic, Greek, CJK, Hangul, Arabic, Hebrew, Thai,
/// Devanagari, ...) keep their letters. Only Latin-style accents are dropped
/// there (Greek tonos, Cyrillic ё/й), so "ΖΟΡΜΠΑΣ" == "Ζορμπάς"; Indic, Thai
/// and kana marks carry letters and stay.
pub fn all_script_words(input:&str)->Vec<String>{
    let native=input.to_lowercase().replace('ς',"σ").nfkd()
        .filter(|c|!('\u{300}'..='\u{36f}').contains(c)).nfc().collect::<String>();
    native.split(|c:char|!c.is_alphanumeric() && !unicode_normalization::char::is_combining_mark(c))
        .flat_map(|word|if word.chars().any(is_non_latin_letter){vec![word.to_owned()]}
            else{ascii_words(word)})
        .filter(|word|!word.is_empty())
        .collect()
}

/// A title with any Latin letter keeps its ASCII key ("BLEACH 千年血戦篇" ==
/// "Bleach"). A title only in another script used to fold to nothing and was
/// dropped; it now keeps its own letters, so "Берегись автомобиля" meets the
/// same IMDb aka.
fn title_words(input:&str)->Vec<String>{
    let ascii=ascii_words(input);
    if ascii.iter().any(|word|word.bytes().any(|b|b.is_ascii_alphabetic())){return ascii;}
    let native=all_script_words(input);
    if native.iter().any(|word|word.chars().any(is_non_latin_letter)){native}else{ascii}
}

pub fn clean_title(input:&str)->String{
    title_words(input).concat()
}

/// Count the title's original words before Tantivy's compact ASCII key
/// removes word boundaries. Dots, dashes, underscores and spaces separate
/// words; apostrophes/backticks within names do not (JoJo's == Jojos: one word).
/// Unlike clean_words, common connective words such as "and" still count.
/// An ampersand counts as that same connective word ("Locke & Key").
/// No allocations and no Tantivy index schema change are required.
pub fn title_word_count(input:&str)->usize{
    let mut count=0;
    let mut in_word=false;
    for ch in input.chars(){
        if ch.is_alphanumeric(){
            if !in_word{count+=1;}
            in_word=true;
        }else if ch=='&'{
            count+=1;
            in_word=false;
        }else if ch!='\'' && ch!='’' && ch!='`'
            && !unicode_normalization::char::is_combining_mark(ch){
            in_word=false;
        }
    }
    count
}

/// Retain normalized word boundaries for ranking partial title matches.
/// A joined character prefix alone would confuse "Dune" and "Duneland".
/// Only the shortlist ranker uses this; Tantivy's compact keys stay unchanged.
pub fn clean_words(input:&str)->Vec<String>{
    // AniDB uses ASCII backticks as apostrophes in official English names.
    // Possessives must agree on words as well as the existing compact key.
    title_words(&input.replace(['\'','`'],""))
}

/// Latin spellings of a Cyrillic title, in the three ways releases write
/// them: ISO 9 without diacritics ("Конец света" -> "Konec sveta"), the
/// Czech style with ch for х, and the English style ("Konets sveta").
/// Empty when the title has no Cyrillic letter.
pub fn cyrillic_romanizations(title:&str)->Vec<String>{
    fn letter(c:char,english:bool,czech:bool)->Option<&'static str>{
        Some(match c {
            'а'=>"a",'б'=>"b",'в'=>"v",'г'|'ґ'=>"g",'д'=>"d",'е'|'ё'|'э'=>"e",'з'=>"z",
            'и'=>"i",'і'=>"i",'к'=>"k",'л'=>"l",'м'=>"m",'н'=>"n",'о'=>"o",'п'=>"p",
            'р'=>"r",'с'=>"s",'т'=>"t",'у'=>"u",'ф'=>"f",'ы'=>"y",'ъ'|'ь'=>"",
            'ж'=>if english{"zh"}else{"z"},
            'й'=>if english{"y"}else{"j"},
            'х'=>if english{"kh"}else if czech{"ch"}else{"h"},
            'ц'=>if english{"ts"}else{"c"},
            'ч'=>if english{"ch"}else{"c"},
            'ш'=>if english{"sh"}else{"s"},
            'щ'=>if english{"shch"}else{"sc"},
            'ю'=>if english{"yu"}else{"ju"},
            'я'=>if english{"ya"}else{"ja"},
            'є'=>if english{"ye"}else{"je"},
            'ї'=>if english{"yi"}else{"ji"},
            _=>return None,
        })
    }
    if !title.chars().any(|c|('\u{400}'..='\u{4ff}').contains(&c)){return Vec::new();}
    let title=title.nfc().collect::<String>();
    let mut out:Vec<String>=Vec::new();
    for (english,czech) in [(false,false),(false,true),(true,false)]{
        let mut spelled=String::new();
        for c in title.chars(){
            let lower=c.to_lowercase().next().unwrap_or(c);
            match letter(lower,english,czech){
                Some(latin) if c!=lower=>{
                    let mut chars=latin.chars();
                    if let Some(first)=chars.next(){spelled.extend(first.to_uppercase());spelled.push_str(chars.as_str());}
                }
                Some(latin)=>spelled.push_str(latin),
                None=>spelled.push(c),
            }
        }
        if !out.contains(&spelled){out.push(spelled);}
    }
    out
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn cyrillic_titles_get_each_common_latin_spelling(){
        assert_eq!(cyrillic_romanizations("Конец света"),
            vec!["Konec sveta","Konets sveta"]);
        assert_eq!(cyrillic_romanizations("Хороший мальчик"),
            vec!["Horosij malcik","Chorosij malcik","Khoroshiy malchik"]);
        assert_eq!(cyrillic_romanizations("Звёздные войны: Эпизод IV"),
            vec!["Zvezdnye vojny: Epizod IV","Zvezdnye voyny: Epizod IV"]);
        assert!(cyrillic_romanizations("Konets sveta").is_empty());
        assert!(cyrillic_romanizations("千と千尋の神隠し").is_empty());
    }
    #[test]
    fn normalizes_both_matcher_domains_identically(){
        assert_eq!(clean_title("Bleach 320"),"bleach320");
        assert_eq!(clean_title("JoJo's Bizarre Adventure"),"jojosbizarreadventure");
        assert_eq!(clean_words("The Lord of the Rings"),vec!["the","lord","of","the","rings"]);
        assert_eq!(clean_words("Duneland"),vec!["duneland"]);
        assert_eq!(clean_words("Dune"),vec!["dune"]);
        assert_eq!(clean_words("Pokémon and Ægir"),vec!["pokemon","aegir"]);
        assert_eq!(clean_words("JoJo's Bizarre Adventure"),
            vec!["jojos","bizarre","adventure"]);
        assert_eq!(clean_words("Pokémon and Ægir").concat(),clean_title("Pokémon and Ægir"));
    }
    #[test]
    fn title_word_count_preserves_separators_and_apostrophes(){
        assert_eq!(title_word_count("Supernatural"),1);
        assert_eq!(title_word_count("Super-Natural"),2);
        assert_eq!(title_word_count("Super.Natural"),2);
        assert_eq!(title_word_count("Super_Natural"),2);
        assert_eq!(title_word_count("Super  Natural"),2);
        assert_eq!(title_word_count("JoJo's Bizarre Adventure"),3);
        assert_eq!(title_word_count("JoJo’s Bizarre Adventure"),3);
        assert_eq!(title_word_count("JoJo`s Bizarre Adventure"),3);
        for title in ["JoJo's Bizarre Adventure","JoJo’s Bizarre Adventure",
            "JoJo`s Bizarre Adventure","JoJos Bizarre Adventure"]{
            assert_eq!(clean_words(title),vec!["jojos","bizarre","adventure"]);
            assert_eq!(clean_title(title),"jojosbizarreadventure");
        }
        assert_eq!(title_word_count("The Lord of the Rings"),5);
        assert_eq!(title_word_count("Rock and Roll"),3);
        assert_eq!(title_word_count("Rock & Roll"),3);
        assert_eq!(title_word_count("Rock&Roll"),3);
        assert_eq!(title_word_count("Rock Roll"),2);
        assert_eq!(title_word_count("BLEACH 千年血戦篇"),2);
        assert_eq!(title_word_count("Amélie"),1);
        assert_eq!(title_word_count("Ame\u{301}lie"),1);
        assert_eq!(title_word_count("Pokémon"),title_word_count("Poke\u{301}mon"));
        assert_eq!(title_word_count("..."),0);
    }
    #[test]
    fn non_latin_titles_keep_their_own_letters(){
        for (title,key) in [
            ("Берегись автомобиля","берегисьавтомобиля"),
            ("БЕРЕГИСЬ.АВТОМОБИЛЯ","берегисьавтомобиля"),
            ("Ёлки","елки"),("Елки","елки"),("ΖΟΡΜΠΑΣ","ζορμπασ"),
            ("Берегись автомобиля 2","берегисьавтомобиля2"),
            ("Иди и смотри","идиисмотри"),
            ("卧虎藏龙","卧虎藏龙"),
            ("千と千尋の神隠し","千と千尋の神隠し"),
            ("기생충","기생충"),
            ("Ζορμπάς","ζορμπασ"),
            ("انفصال نادر از سیمین","انفصالنادرازسیمین"),
            ("ואלס עם באשיר","ואלסעםבאשיר"),
            ("दिलवाले दुल्हनिया ले जायेंगे","दिलवालेदुल्हनियालेजायेंगे"),
            ("องค์บาก","องค์บาก"),
            ("ლურჯა მთები","ლურჯამთები"),
            ("ＡＢＣ","abc"),
        ]{
            assert_eq!(clean_title(title),key,"{title}");
            assert_eq!(clean_words(title).concat(),key,"{title}");
        }
        // Latin keys are unchanged; Latin letters win over another script.
        assert_eq!(clean_title("BLEACH 千年血戦篇"),"bleach");
        assert_eq!(clean_title("Берегись автомобиля / Beware of the Car"),"bewareofthecar");
        assert_eq!(clean_title("1917"),"1917");
        assert_eq!(clean_title("..."),"");
        assert_eq!(clean_words("Берегись автомобиля"),vec!["берегись","автомобиля"]);
        assert_eq!(all_script_words("Берегись.автомобиля.1966.BDRip.and.Ślepnąc"),
            vec!["берегись","автомобиля","1966","bdrip","slepnac"]);
        // Letters NFKD keeps whole are folded instead of dropped.
        assert_eq!(clean_title("Ślepnąc od świateł"),"slepnacodswiatel");
        assert_eq!(clean_title("Đorđe Balašević"),"dordebalasevic");
    }
}
