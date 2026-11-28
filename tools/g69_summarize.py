#!/usr/bin/env python3
"""G6.9 summary: medians/IQR, SKIP counts, Pareto from out/g69/*.tsv."""
import csv, glob, os, statistics, sys

V4_COLS = ["run_id","group","precision","policy","model","P","W","C","T","repeat",
           "order","status","wall_s","startup_s","ttfc_s","steady_s","audio_s","rtf",
           "cpu_util","peak_tree_rss_mb","footprint_baseline_mb","peak_footprint_mb",
           "footprint_incremental_mb","p95_chunk_ms","median_chunk_ms","max_chunk_ms",
           "thermal_warning","loaded_pockets","chunks_done","chunks_total",
           "files_completed","adm_available_mb","adm_free_at_measurement_mb",
           "pre_pressure","post_pressure","max_pressure","swap_used_pre_mb",
           "swap_used_post_mb","swap_used_max_mb","swap_free_post_mb","wav_rate",
           "wav_channels","wav_bits","corpus_sha","voice_sha","model_sha",
           "abort_reason","summary"]
V3_COLS = ["run_id","group","precision","model","P","W","C","T","repeat","order",
           "status","wall_s","startup_s","ttfc_s","steady_s","audio_s","rtf",
           "cpu_util","peak_tree_rss_mb","peak_footprint_mb","p95_chunk_ms",
           "median_chunk_ms","max_chunk_ms","loaded_pockets","chunks_done",
           "chunks_total","files_completed","adm_available_mb",
           "adm_free_at_measurement_mb","pre_pressure","post_pressure",
           "max_pressure","swap_used_pre_mb","swap_used_post_mb",
           "swap_used_max_mb","swap_free_post_mb","wav_rate","wav_channels",
           "wav_bits","corpus_sha","voice_sha","model_sha","abort_reason","summary"]

rows = []
for path in glob.glob("out/g69/results_*.tsv") + glob.glob("out/g69/final_*.tsv"):
    with open(path) as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if not parts or parts[0] == "run_id":
                continue
            if len(parts) == len(V4_COLS):
                r = dict(zip(V4_COLS, parts)); r["policy"] = r.get("policy") or "v4"
            elif len(parts) == len(V3_COLS):
                r = dict(zip(V3_COLS, parts)); r["policy"] = "v3"
            else:
                continue
            r["_file"] = os.path.basename(path)
            rows.append(r)

def num(r, k, default=None):
    v = r.get(k, "")
    try:
        return float(v)
    except (TypeError, ValueError):
        return default

def key(r):
    return (r["group"], r["precision"], r.get("policy") or "v3",
            int(r["P"]), int(r["W"]), int(r["C"]), int(r["T"]))

groups = {}
for r in rows:
    groups.setdefault(key(r), []).append(r)

summary = []
for k, rs in sorted(groups.items()):
    ok = [r for r in rs if r["status"] == "Завершено"]
    skip = [r for r in rs if r["status"].startswith("SKIP")]
    other = [r for r in rs if r not in ok and r not in skip]
    if ok:
        rtfs = [num(r, "rtf") for r in ok if num(r, "rtf") is not None]
        wall = [num(r, "wall_s") for r in ok if num(r, "wall_s")]
        audio = [num(r, "audio_s") for r in ok if num(r, "audio_s")]
        ttfc = [num(r, "ttfc_s") for r in ok if num(r, "ttfc_s") is not None and num(r, "ttfc_s") >= 0]
        rss = [num(r, "peak_tree_rss_mb") for r in ok if num(r, "peak_tree_rss_mb")]
        fp = [num(r, "peak_footprint_mb") for r in ok if num(r, "peak_footprint_mb")]
        cpu = [num(r, "cpu_util") for r in ok if num(r, "cpu_util") is not None]
        med_rtf = statistics.median(rtfs) if rtfs else None
        iqr = (statistics.quantiles(rtfs, n=4)[2] - statistics.quantiles(rtfs, n=4)[0]) if len(rtfs) >= 4 else (max(rtfs)-min(rtfs) if rtfs else None)
        thr = (statistics.median(audio)/statistics.median(wall)) if wall and audio else None
        summary.append(dict(
            group=k[0], precision=k[1], policy=k[2], P=k[3], W=k[4], C=k[5], T=k[6],
            n=len(ok), skips=len(skip), other=len(other),
            rtf_median=med_rtf, rtf_min=min(rtfs) if rtfs else None, rtf_max=max(rtfs) if rtfs else None,
            rtf_iqr=iqr, throughput=thr,
            ttfc_median=statistics.median(ttfc) if ttfc else None,
            rss_median=statistics.median(rss) if rss else None,
            footprint_median=statistics.median([v for v in fp if v]) if any(fp) else None,
            cpu_median=statistics.median(cpu) if cpu else None,
            audio_median=statistics.median(audio) if audio else None,
        ))

cols = ["group","precision","policy","P","W","C","T","n","skips","other",
        "rtf_median","rtf_min","rtf_max","rtf_iqr","throughput",
        "ttfc_median","rss_median","footprint_median","cpu_median","audio_median"]
os.makedirs("out/g69", exist_ok=True)
with open("out/g69/summary.csv", "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=cols)
    w.writeheader()
    for r in summary:
        w.writerow({c: ("" if r.get(c) is None else r[c]) for c in cols})
print("summary.csv:", len(summary), "configurations")

# Pareto per group: maximize throughput, minimize RSS.
def fmt(v, nd=3):
    return "-" if v is None else (f"{v:.{nd}f}" if isinstance(v, float) else str(v))

with open("out/g69/summary.md", "w") as f:
    f.write("# G6.9 summary (v3/v4)\n\n")
    for g in sorted({r["group"] for r in summary}):
        rs = [r for r in summary if r["group"] == g and r["n"] > 0 and r["throughput"]]
        f.write(f"## {g}\n\n| policy | P | W | C | T | n | RTF med | IQR | thr | TTFC | RSS | FP |\n")
        f.write("|---|---|---|---|---|---|---|---|---|---|---|---|\n")
        for r in sorted(rs, key=lambda x: -x["throughput"]):
            dom = r["n"] >= 2 and any(
                (o["throughput"] >= r["throughput"]
                 and (o["rss_median"] or 1e9) <= (r["rss_median"] or 1e9)
                 and (o["throughput"] > r["throughput"]
                      or (o["rss_median"] or 1e9) < (r["rss_median"] or 1e9)))
                for o in rs if o is not r and o["n"] >= 2)
            f.write("| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |{}\n".format(
                r["policy"], r["P"], r["W"], r["C"], r["T"], r["n"],
                fmt(r["rtf_median"]), fmt(r["rtf_iqr"]), fmt(r["throughput"]),
                fmt(r["ttfc_median"], 2), fmt(r["rss_median"], 0),
                fmt(r["footprint_median"], 0),
                " pareto" if (r["n"] >= 2 and not dom) else ""))
    f.write("\n`pareto` — не доминируется по (throughput↑, median peak RSS↓) внутри группы.\n")
print("summary.md written")
