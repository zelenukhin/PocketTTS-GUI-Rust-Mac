#!/usr/bin/env python3
"""Export all G6.9 runs (v3/v4, successes and SKIP) to a compact TSV in Git."""
import csv, glob, os

V4 = ["run_id","group","precision","policy","model","P","W","C","T","repeat",
      "order","status","wall_s","startup_s","ttfc_s","steady_s","audio_s","rtf",
      "cpu_util","peak_tree_rss_mb","footprint_baseline_mb","peak_footprint_mb",
      "footprint_incremental_mb","p95_chunk_ms","median_chunk_ms","max_chunk_ms",
      "thermal_warning","loaded_pockets","chunks_done","chunks_total",
      "files_completed","adm_available_mb","adm_free_at_measurement_mb",
      "pre_pressure","post_pressure","max_pressure","swap_used_pre_mb",
      "swap_used_post_mb","swap_used_max_mb","swap_free_post_mb","wav_rate",
      "wav_channels","wav_bits","corpus_sha","voice_sha","model_sha",
      "abort_reason","summary"]
V3 = ["run_id","group","precision","model","P","W","C","T","repeat","order",
      "status","wall_s","startup_s","ttfc_s","steady_s","audio_s","rtf",
      "cpu_util","peak_tree_rss_mb","peak_footprint_mb","p95_chunk_ms",
      "median_chunk_ms","max_chunk_ms","loaded_pockets","chunks_done",
      "chunks_total","files_completed","adm_available_mb",
      "adm_free_at_measurement_mb","pre_pressure","post_pressure",
      "max_pressure","swap_used_pre_mb","swap_used_post_mb",
      "swap_used_max_mb","swap_free_post_mb","wav_rate","wav_channels",
      "wav_bits","corpus_sha","voice_sha","model_sha","abort_reason","summary"]

rows, seen = [], set()
for path in sorted(glob.glob("out/g69/results_*.tsv") + glob.glob("out/g69/final_*.tsv")
                   + glob.glob("out/g69/physical.tsv")):
    for line in open(path):
        parts = line.rstrip("\n").split("\t")
        if not parts or parts[0] == "run_id":
            continue
        if len(parts) == len(V4):
            r = dict(zip(V4, parts)); r["policy"] = r.get("policy") or "v4"
        elif len(parts) == len(V3):
            r = dict(zip(V3, parts)); r["policy"] = "v3"
        else:
            continue
        rid = r["run_id"]
        if rid in seen:
            continue
        seen.add(rid)
        r["summary"] = ""
        rows.append(r)
rows.sort(key=lambda r: (r["run_id"]))

cols = ["run_id","group","precision","policy","model","P","W","C","T","repeat",
        "order","status","wall_s","startup_s","ttfc_s","steady_s","audio_s","rtf",
        "cpu_util","peak_tree_rss_mb","footprint_baseline_mb","peak_footprint_mb",
        "footprint_incremental_mb","p95_chunk_ms","median_chunk_ms","max_chunk_ms",
        "thermal_warning","loaded_pockets","chunks_done","chunks_total",
        "files_completed","adm_available_mb","adm_free_at_measurement_mb",
        "pre_pressure","post_pressure","max_pressure","swap_used_pre_mb",
        "swap_used_post_mb","swap_used_max_mb","swap_free_post_mb","wav_rate",
        "wav_channels","wav_bits","corpus_sha","voice_sha","model_sha","abort_reason"]
with open("docs/G69_RESULTS_RAW.tsv", "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=cols, delimiter="\t", extrasaction="ignore")
    w.writeheader()
    for r in rows:
        w.writerow({c: r.get(c, "") for c in cols})
print("docs/G69_RESULTS_RAW.tsv:", len(rows), "rows")
