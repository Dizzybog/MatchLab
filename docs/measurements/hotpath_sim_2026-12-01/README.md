# SQL hot-path simulation (2026-12-01)

Local replay of 2,099 unique release names against a MatchLab built from the
real public metadata (9.2 M IMDb title rows, 72 k AniDB aliases, no AniBridge
file: its download host was not reachable from the test machine). 4 vCPU,
strict mode, ML off, `MATCHLAB_MAX_CONCURRENT_MATCHES=4`.

Configurations, same snapshot and workload, cold process start each run:

| | binary | `titles_by_clean` | mean ms | p50 ms | p99 ms | slowest ms | requests >100 ms | total s |
|---|---|---|---|---|---|---|---|---|
| A | before | no  | 3.79 | 1.60 | 11.0 | 1130 | 5.5 | 7.97 |
| D | after  | no  | 3.73 | 1.58 | 11.2 | 1043 | 6   | 7.82 |
| B | before | yes | 2.10 | 1.53 | 8.5  | 93   | 0   | 4.41 |
| C | after  | yes | 2.17 | 1.55 | 9.1  | 102  | 0.75| 4.55 |
| T | Tantivy lookup | no | 2.14 | 1.53 | 9.6 | 94 | 0 | 4.49 |

Sequential client (concurrency 1), mean of 2 runs × 2 passes. All 56 runs
returned byte-identical `/match` responses (1,812 of 2,099 matched).

- `separate_imdb_series` filtered `titles` by `clean_title`, which no SQLite
  index covers: a full scan of 9.2 M rows for each affected anime release
  (0.46–1.22 s). Two fixes were measured: a `titles(clean_title,type,imdb_id)`
  index (C: +394 MB, only after the next metadata refresh) and an exact
  Tantivy lookup followed by an `IN (…)` query (T: no storage, works on the
  current snapshot). Both bring those releases to about 2 ms and total replay
  time down ~44 %; T is as fast as C (3 runs each, C 2.23 / T 2.14 ms mean),
  so T was kept. T, like every Tantivy title lookup, ignores title rows
  without a year (3,613 of 576,701 series title/ID pairs); no output in the
  replay changed.
- Statement caching saves ~10 µs per static query (12.5 → 2.9 µs measured on
  this snapshot). Server CPU during the load was 935 → 900 ticks on average
  (4 paired runs, 3 of 4 lower): about 4 %, within run-to-run noise.

Reproduce: `python3 make_titles.py data/metadata.sqlite3 > $SIM/titles.txt`,
then `SIM=… CONC=1 ./run.sh <matchlab-server binary> <label> <outdir>`.

## Title-less snapshot (follow-up)

A full refresh now drops the SQLite `titles` table after the Tantivy
generation is built (drop + `VACUUM`: 1.4 s on the full catalogue).

| | SQLite | Tantivy | total |
|---|---|---|---|
| before | 1,157 MB (vacuumed) | 507–569 MB | ~1.7 GB |
| after  | 58 MB | unchanged | ~0.6 GB |

Same replay, same data (a copy of the snapshot with `titles` dropped), 3 runs
each, interleaved: new binary on the full snapshot 2.21 ms mean, merged #190
binary 2.29 ms, new binary on the title-less snapshot 2.25 ms — within noise.
`/match` output identical to every earlier run. (Tantivy size varies between
the two imports because IMDb's daily dump changed: 8,834,741 vs 8,835,022 docs.)
