"""Replay release titles against a running MatchLab and record latency + outputs.
usage: load.py URL titles.txt out.json [concurrency]"""
import json, sys, time, http.client, threading, urllib.parse
from concurrent.futures import ThreadPoolExecutor
url, src, out = sys.argv[1:4]
conc = int(sys.argv[4]) if len(sys.argv) > 4 else 4
host = urllib.parse.urlparse(url).netloc
titles = [l.rstrip("\n") for l in open(src, encoding="utf-8") if l.strip()]
local = threading.local()
def call(title):
    if not hasattr(local, "c"):
        local.c = http.client.HTTPConnection(host, timeout=600)
    body = json.dumps({"title": title})
    t = time.perf_counter()
    local.c.request("POST", "/match", body, {"Content-Type": "application/json"})
    r = local.c.getresponse(); data = r.read()
    return title, time.perf_counter() - t, r.status, json.loads(data)
start = time.perf_counter()
with ThreadPoolExecutor(conc) as ex:
    rows = list(ex.map(call, titles))
wall = time.perf_counter() - start
lat = sorted(r[1] for r in rows)
q = lambda p: lat[min(len(lat) - 1, int(p * len(lat)))] * 1000
stats = {"n": len(rows), "wall_s": round(wall, 3), "rps": round(len(rows) / wall, 1),
         "p50_ms": round(q(.5), 2), "p95_ms": round(q(.95), 2), "p99_ms": round(q(.99), 2),
         "mean_ms": round(sum(lat) / len(lat) * 1000, 2),
         "errors": sum(r[2] != 200 for r in rows)}
json.dump({"stats": stats, "results": {r[0]: r[3] for r in rows},
           "latency_ms": {r[0]: round(r[1] * 1000, 3) for r in rows}},
          open(out, "w"), ensure_ascii=False)
print(json.dumps(stats))
