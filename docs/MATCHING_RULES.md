# Matching rules

How MatchLab decides whether a parsed release matches an IMDb or AniDB identity. For request and response formats, see the [API reference](API.md).

## Strict and diagnostic endpoints

The public `/match` and `/debug/match` endpoints have identical strict matching requirements. The dashboard's diagnostic endpoint is intentionally more permissive.

## Title word boundaries

Title matching preserves word boundaries in addition to Tantivy's compact normalized key: `Supernatural` (1 word) differs from `Super-Natural` / `Super.Natural` (2 words). **Strict** requires the original word count for exact IMDb and AniDB aliases. **Non-strict** uses the count only as a tie-break preference for normalized-key collisions, not as an exclusion: erroneous parser titles with additional words retain validated prefix/suffix recovery. Word counts are computed from existing names at query time; no metadata reindex is needed.

## Production year

**Strict production-year rule:** If a torrent filename supplies a year (or the `/match` request explicitly supplies one), the selected IMDb identity **must have that exact year**. Candidates with another year or no valid year are excluded, including AniDB-linked IMDb identities and episode-driven promotions. A release without a production year retains the existing title/episode matching rules. Non-strict mode continues to rank approximate years instead of excluding them. Date-based episodes use their separate airdate logic rather than interpreting an episode airdate as a show's production year. If no series fits such a date, a film with exactly the release's title and the date's year is selected.

The year in this example identifies the 2005 series. `Supernatural` also names
an anime series; without a production year, exact anime-title priority can
select that other identity. Include the year when known to disambiguate titles.

## Movie collections

A parent folder such as `Harry Potter (2001-2012)/` is a range, not an individual release year. For `Harry Potter (2001-2012)/Harry Potter 1 (2001)`, strict matching uses the child's exact **2001**. For `Harry Potter (2001-2012)/Harry Potter and the Sorcerer's Stone`, no single year is inferred; an exact film title with an IMDb year **within 2001–2012** may satisfy the public match eligibility gate. An out-of-range or unmatched title does not gain an identity from the collection label.

## Blu-ray folder layouts

For `Harry Potter and the Sorcerer's Stone/STREAM/0000.m2ts` (or `.../BDMV/STREAM/00000.m2ts`), the technical directory and numeric stream filename cannot become IMDb identities or fake episodes. The matcher inherits the individual film's full title from its parent. In strict mode this verified disc structure permits a yearless **unambiguous exact IMDb movie title** to pass the public release-evidence gate. If the exact title belongs to multiple IMDb works and no release year is available, the result stays unmatched instead of guessing; a production year still requires exact equality. Ordinary yearless bare filenames retain their existing public eligibility rules.

## Named anime parts and local seasons

A title such as `Sword Art Online - Alicization S2E02` can use `S2` relative to the named anime part rather than the global IMDb series. MatchLab first requires an **exact, unique AniDB part alias**, proof that this part belongs to a linked family, and a valid AniDB/IMDb **episode crosswalk**. If Alicization begins at IMDb S03 and its second part maps to S04, `S2E02` becomes IMDb S04E02; `S3E02` keeps global S03 because the explicit number equals the part's verified starting season. `P2` similarly selects a verified part, but it **does not necessarily mean another IMDb season**: JoJo Stone Ocean's parts can share IMDb S05 with episode offsets. Ordinary `Enen no Shouboutai S2` remains S02. Unverifiable local markers never manufacture SID or ASID endpoints; incomplete ranges remain unresolved. `/parse` publishes unverified local hints, while only `/match` can validate and convert them.

## Strict exact-title matching (default)

MatchLab compares
complete IMDb and exact AniDB aliases in the same ranked candidate set.
An unambiguous exact AniDB title can identify a named anime season/part even
when a different IMDb work has an exact title match. Explicit country-qualified
titles (such as `Lego Masters AU` / `Lego Masters Australia`) are treated as
verified complete aliases, never as partial matches. Strict still excludes
prefix/suffix, inside-title and original-release recovery. Normal
season/episode checks apply. With `MATCHLAB_STRICT_MODE=false`, the existing
broader search (including eligible shorter, whole-word IMDb title aliases and
original-release suffix recovery) is available without a title-length ban.
When no title is written like the release, both modes also try other usual
spellings as complete titles: `Part 2` / `Part II` / `Part Two`, and `Mister` /
`Mr`. In strict mode, `First aka Second` matches when both complete names belong
to the same single work, as `First (Second)` does.
The same last attempt drops a language or edition tag before a film's year
(`Noah German 2014`), a lower-case scene group first in the name
(`blow-how.to.be.single`) and an absolute number after a series title
(`Show - 05 - S01E05`). `show.501.hdtv` is S05E01 when IMDb lists that episode
and no other work matches.
To opt out of strict mode, change `MATCHLAB_STRICT_MODE` to `false` and
restart MatchLab.
With no setting, strict remains enabled. Parsing (`/parse`) is unchanged.
See [strict mode behavior](API.md#strict-exact-title-matching-default). If metadata is missing or conflicting, MatchLab avoids inventing a match. See [API documentation](API.md) for request options, full responses and other endpoints.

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
