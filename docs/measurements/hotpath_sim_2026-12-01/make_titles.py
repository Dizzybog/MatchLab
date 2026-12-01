"""Build a deterministic release-name workload from a MatchLab snapshot.
usage: python3 make_titles.py <metadata.sqlite3> > titles.txt
700 popular movies, 700 popular series (episode, season pack, multi-episode)
and 700 AniDB-linked anime (fansub episode, SxxEyy, batch, absolute)."""
import random, re, sqlite3, sys
random.seed(42)
db = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
dot = lambda t: re.sub(r"[^0-9A-Za-z]+", ".", t).strip(".")
groups = ["NTb", "FLUX", "RARBG", "SPARKS", "GECKOS", "EDITH", "CAKES", "SuccessfulCrab"]
out = []
movies = db.execute("""select t.title,t.year from titles t join imdb_ratings r using(imdb_id)
  where t.type='movie' and t.original=1 and t.year>1950 order by r.num_votes desc limit 3000""").fetchall()
for t, y in random.sample(movies, 700):
    out.append(f"{dot(t)}.{y}.{random.choice(['1080p','2160p','720p'])}."
               f"{random.choice(['WEB-DL','BluRay','WEBRip'])}.x264-{random.choice(groups)}")
shows = db.execute("""select t.title,s.max_season from titles t join seasons s using(imdb_id)
  join imdb_ratings r using(imdb_id) where t.type in('tvSeries','tvMiniSeries') and t.original=1
  order by r.num_votes desc limit 3000""").fetchall()
for t, m in random.sample(shows, 700):
    s = random.randint(1, max(1, m)); e = random.randint(1, 12); f = random.random()
    if f < .6: out.append(f"{dot(t)}.S{s:02}E{e:02}.1080p.WEB.h264-{random.choice(groups)}")
    elif f < .8: out.append(f"{t} S{s:02} 1080p BluRay x265-{random.choice(groups)}")
    else: out.append(f"{dot(t)}.S{s:02}E{e:02}-E{e+3:02}.720p.HDTV.x264")
anime = db.execute("""select distinct a.title from anidb_titles a join anime_series_map m
  on m.anidb_id=a.anidb_id where a.title_type in('main','official') and a.language in('x-jat','en')""").fetchall()
for (t,) in random.sample(anime, 700):
    e = random.randint(1, 24); r = random.random()
    if r < .5: out.append(f"[SubsPlease] {t} - {e:02} (1080p) [{random.randrange(16**8):08X}].mkv")
    elif r < .7: out.append(f"{t} S{random.randint(1,3):02}E{e:02} 1080p WEB x264")
    elif r < .85: out.append(f"[Erai-raws] {t} - 01 ~ 12 [1080p][Multiple Subtitle]")
    else: out.append(f"{t} S01E{random.randint(30,300)} 1080p")
seen = set(); out = [x for x in out if not (x in seen or seen.add(x))]
random.shuffle(out)
print("\n".join(out))
