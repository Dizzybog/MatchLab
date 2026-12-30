use matchlab_parser::parse_title;
use serde_json::{Value, json};

fn check(name: &str, title: &str, season: i64, episodes: &[i64]) {
    let parsed = parse_title(name, false).unwrap();
    assert_eq!(parsed["title"], title, "{name}");
    assert_eq!(parsed["seasons"], json!([season]), "{name}");
    assert_eq!(parsed["episodes"], json!(episodes), "{name}");
}

#[test]
fn season_and_episode_words_in_other_languages() {
    for name in [
        "Dark.Staffel.2.Folge.3.German.DL.1080p",
        "Dark 2. Staffel Folge 3 German",
        "Dark Stagione 2 Episodio 3 ITA",
        "Dark Sezon 2 Odcinek 3 PL",
        "Dark Säsong 2 Avsnitt 3",
        "Dark Sesong 2 Episode 3",
        "Dark Sæson 2 Afsnit 3",
        "Dark Seizoen 2 Aflevering 3",
        "Dark Kausi 2 Jakso 3",
        "Dark 2. Sezon 3. Bölüm",
        "(DivX ITA) Dark S02E03 Ac3 6ch.avi",
    ] {
        check(name, "Dark", 2, &[3]);
    }
    check("Dark.Staffel.2.German.1080p", "Dark", 2, &[]);
    check("Dark Stagione 2", "Dark", 2, &[]);
}

#[test]
fn audio_channels_are_not_an_absolute_episode() {
    for audio in ["DDP5.1", "DDP5 1", "DDP7.1", "DD+5.1", "DDPA5.1", "AAC5.1", "AC3 5.1",
        "EAC3.5.1", "TrueHD.7.1", "DTS-HD.MA.5.1", "DTS5.1", "Opus5.1"] {
        let name = format!("Parasite.2019.1080p.BluRay.{audio}.mkv");
        let parsed = parse_title(&name, false).unwrap();
        assert_eq!(parsed.get("anime_episode_candidate"), None, "{name}");
        assert_eq!(parsed["title"], "Parasite", "{name}");
    }
    let anime = parse_title("Dragon Ball 5 - 01", false).unwrap();
    assert_eq!(anime["anime_episode_candidate"]["episode"], 1);
}

#[test]
fn pt_is_part_but_not_portuguese_or_audio() {
    let title = |name| parse_title(name, false).unwrap().get("title").cloned()
        .unwrap_or(Value::Null);
    assert_eq!(title("The.Godfather.Pt.2.1974.1080p"), "The Godfather Part 2");
    assert_eq!(title("The Godfather Pt. II 1974"), "The Godfather Part II");
    assert_eq!(title("The.Movie.2019.PT.1080p"), "The Movie");
    assert_eq!(title("The.Movie.2019.Pt.5.1.1080p"), "The Movie");
}
