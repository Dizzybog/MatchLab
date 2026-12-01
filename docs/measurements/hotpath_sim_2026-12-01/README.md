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

Sequential client (concurrency 1), mean of 2 runs × 2 passes. All 56 runs
returned byte-identical `/match` responses (1,812 of 2,099 matched).

- The index removes a full scan of `titles` from `separate_imdb_series`:
  the slowest anime releases drop from 0.46–1.22 s to about 2 ms, and total
  replay time falls 44 %. Cost: +394 MB (1.20 → 1.59 GB), 6 s to build.
- Statement caching saves ~10 µs per static query (12.5 → 2.9 µs measured on
  this snapshot). Server CPU during the load was 935 → 900 ticks on average
  (4 paired runs, 3 of 4 lower): about 4 %, within run-to-run noise.

Reproduce: `python3 make_titles.py data/metadata.sqlite3 > $SIM/titles.txt`,
then `SIM=… CONC=1 ./run.sh <matchlab-server binary> <label> <outdir>`.
