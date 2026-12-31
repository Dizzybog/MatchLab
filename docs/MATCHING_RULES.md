# Matching rules

How MatchLab decides whether a parsed release matches an IMDb or AniDB identity. For request and response formats, see the [API reference](API.md).

## Strict mode

`MATCHLAB_STRICT_MODE` decides how much of a title has to fit. `/match`, `/debug/match` and the dashboard's tester always follow the same rules.

- **Strict** matching accepts complete titles only.
- **Broad** matching also accepts part of a title, such as `The Ed Gein Story` for "Monster: The Ed Gein Story", and ranks all candidates together.

| Value | Behavior |
| --- | --- |
| `auto` | Broad or strict, depending on what the release name holds (below). Set in the bundled `compose.yaml` |
| `true` | Always strict. Also used when the variable is not set |

`false` is the old name of `auto` and still works. Restart MatchLab after a change.

In `auto`, a candidate from the broad search counts only when one of these backs up the title:

- the name holds a **season** of a series, such as `S02`
- the name holds a **quality**, such as `WEB-DL`, `WEBRip` or `BluRay`
- the name's **year** is exactly the work's year
- the work is a known **anime**; it is then [matched again strictly](#anime-in-auto-mode)

If no candidate is left and the name has neither a season nor a quality, the release is matched strictly. A resolution (`1080p`), a codec, a file extension or an episode number alone does not count.

| Release | Matching in `auto` |
| --- | --- |
| `Fight.Club.Revenge.BluRay.mkv` | Broad: can match "Fight Club" |
| `Fight Club`, `Fight.Club.1080p.x265.mkv` | Strict: matches "Fight Club", the complete title |
| `Fight Club Revenge` | Strict: no match |
| `Interstellar.2013.mkv` | Strict: matches the 2014 film, one year off |

### Anime in auto mode

When broad matching selects an anime, the release is matched again strictly and that result, possibly no match, is used. A partial title such as `One Piece Movie 15` must not land on the anime series.

## Title word boundaries

Title matching preserves word boundaries in addition to Tantivy's compact normalized key: `Supernatural` (1 word) differs from `Super-Natural` / `Super.Natural` (2 words). **Strict** requires the original word count for exact IMDb and AniDB aliases. **Broad matching** uses the count only as a tie-break preference for normalized-key collisions, not as an exclusion: erroneous parser titles with additional words retain validated prefix/suffix recovery. Word counts are computed from existing names at query time; no metadata reindex is needed.

## Production year

**Strict matching:** if the release name or the request supplies a year, the selected IMDb identity must be **within one year** of it, as festival and release years can differ. Other years and unknown years are excluded, including AniDB-linked identities and episode-driven promotions. Without a year, only the title and episode rules apply; several works with the same title are ranked by region and votes.

**Broad matching:** the year ranks the candidates. A film must also be within one year, or within two when it is the only one with the complete title. For a series the year can be a later season's, so any distance is allowed.

 Date-based episodes use their separate airdate logic rather than interpreting an episode airdate as a show's production year. If no series fits such a date, a film with exactly the release's title and the date's year is selected.

In `Supernatural.2005.S01E01` the year identifies the 2005 series. `Supernatural` also names
an anime series; without a production year, exact anime-title priority can
select that other identity. Include the year when known to disambiguate titles.

## Movie collections

A parent folder such as `Harry Potter (2001-2012)/` is a range, not an individual release year. For `Harry Potter (2001-2012)/Harry Potter 1 (2001)`, the child's own **2001** is used. For `Harry Potter (2001-2012)/Harry Potter and the Sorcerer's Stone`, no single year is inferred; an exact film title with an IMDb year **within 2001–2012** matches. A film outside the range needs a quality in the name. An out-of-range or unmatched title does not gain an identity from the collection label.

## Blu-ray folder layouts

For `Harry Potter and the Sorcerer's Stone/STREAM/0000.m2ts` (or `.../BDMV/STREAM/00000.m2ts`), the technical directory and numeric stream filename cannot become IMDb identities or fake episodes. The matcher inherits the individual film's full title from its parent. Unless the path also names a quality, `auto` needs the folder's complete title.

## Named anime parts and local seasons

A title such as `Sword Art Online - Alicization S2E02` can use `S2` relative to the named anime part rather than the global IMDb series. MatchLab first requires an **exact, unique AniDB part alias**, proof that this part belongs to a linked family, and a valid AniDB/IMDb **episode crosswalk**. If Alicization begins at IMDb S03 and its second part maps to S04, `S2E02` becomes IMDb S04E02; `S3E02` keeps global S03 because the explicit number equals the part's verified starting season. `P2` similarly selects a verified part, but it **does not necessarily mean another IMDb season**: JoJo Stone Ocean's parts can share IMDb S05 with episode offsets. Ordinary `Enen no Shouboutai S2` remains S02. Unverifiable local markers never manufacture SID or ASID endpoints; incomplete ranges remain unresolved. `/parse` publishes unverified local hints, while only `/match` can validate and convert them.

## Strict exact-title matching

Strict matching compares complete IMDb and exact AniDB aliases in the same
ranked candidate set.

- Exact means equal after differences in case, spaces and punctuation are
  ignored. A non-Latin alias must match the full title words.
- A unique exact AniDB title wins, also when a different IMDb work has the same
  title: it can name an anime season or part. Exact AniDB titles can lead to an
  IMDb title with a different English name.
- A country in the title (`Lego Masters AU` / `Lego Masters Australia`) counts as
  part of a complete title, never as a partial match.
- `First aka Second` matches when both complete names belong to the same single
  work, as `First (Second)` does.
- A title the parser cut at a number is continued with the words that follow it
  (`Fairy Tail: 100 Years Quest`), as a complete title.
- Each folder of a path can supply its own complete title.
- Season and episode checks apply. If a candidate fails them, no shorter or
  longer title takes its place.

## Broad matching

Broad matching first looks for the complete title, too. When that covers every
word of the release's title, nothing else is searched. Otherwise shorter
titles inside the release, longer titles it spells out, and titles that end
with the release's title compete in one ranking, described in the
[API reference](API.md#title-relevance-and-prefixsuffix-ranking).

## Other spellings

When no title is written like the release, both kinds of matching try other usual
spellings as complete titles: `Part 2` / `Part II` / `Part Two`, and `Mister` /
`Mr`. The same last attempt drops a language or edition tag before a film's year
(`Noah German 2014`), a lower-case scene group first in the name
(`blow-how.to.be.single`) and an absolute number after a series title
(`Show - 05 - S01E05`). `show.501.hdtv` is S05E01 when IMDb lists that episode
and no other work matches.

If metadata is missing or conflicting, MatchLab avoids inventing a match.
Parsing (`/parse`) does not depend on the strict mode.

## TMDB title search (optional)

Set `MATCHLAB_TMDB_TOKEN` to a TMDB API Read Access Token to extend the IMDb
metadata with titles and works from TMDB. Without it, MatchLab never contacts TMDB.

- **The table:** the works TMDB finds, up to its 20 best per search, are stored in
  `/data/matchlab_tmdb.sqlite3` with all their titles, year and seasons. Every
  match uses them as candidates beside IMDb's, under the same title, year, season
  and episode rules. A work IMDb's files do not list yet can match too, but TMDB
  must know its IMDb ID.
- **Who decides what:** only a complete, equal title finds a work in the table. For
  a work IMDb lists, TMDB only adds titles; IMDb's type, year and seasons stay. A
  film only TMDB has must be within one year of the release's year.
- **When TMDB is asked:** for every title that matches nothing, or only a work
  without exactly that title, such as "The Series" for `Pokemon.the.Series.S01E01`.
  A longer title the release spells out and an AniDB title count as exact. If TMDB
  has nothing better, the first match stays. A season or an
  episode means a series is searched, a year without them a film, otherwise both.
  The release is then matched again. A match that rests on a table entry older than
  seven days also makes MatchLab read it again.
- **Freshness:** a title is searched at most once every seven days, also when TMDB
  does not know it. Works read again replace the old data. Works not read for 180
  days are deleted, as TMDB's terms allow six months.
- **Learning:** matches from TMDB's titles or dates have a `match_source` starting
  with `tmdb` and are never used for local or community learning; TMDB's terms
  forbid machine learning with its data.
- **Waiting:** a search takes one request and one more for each work, at most eight
  a second for the whole server (`MATCHLAB_TMDB_RATE_LIMIT`, 1–40). Works
  that visibly have the title are read first, several at once; the others follow when no match waits.
  It runs in the background, and a match waits at most five seconds for it without holding a match
  slot. After that the answer is what IMDb gave, and the works are in the table for the
  next time. Up to 1,000 titles wait in line; it is lost at a restart. After a
  failure TMDB is left alone for a minute; the table still works.
- **Privacy:** the parsed title and the film year are sent to TMDB.
