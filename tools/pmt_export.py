#!/usr/bin/env python3
"""PRODUCTIVE MAX THROUGHPUT (PR №5): компактный обезличенный экспорт.

Берёт TSV от tools/g610_matched.py (полные строки harness) и пишет
компактную таблицу для Git: только метрики и условия, без run_id,
timestamps, session-логов и абсолютных путей.

    python3 tools/pmt_export.py --tsv out/pmt/fp32_core.tsv \
      --out docs/PMT_MATCHED.tsv
"""
import argparse
import csv
import sys

COLS = [
    "cohort", "model", "precision", "P", "W", "C", "T", "repeat",
    "status", "valid", "wall_s", "audio_s", "rtf", "throughput",
    "ttfc_s", "peak_tree_rss_mb", "peak_footprint_mb",
    "p95_chunk_ms", "max_pressure", "swap_used_pre_mb", "swap_used_max_mb",
    "corpus_sha", "sampling", "git_head",
]


def num(row, key, nd=3):
    try:
        v = float(row.get(key, ""))
        return f"{v:.{nd}f}"
    except (TypeError, ValueError):
        return ""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tsv", action="append", required=True)
    ap.add_argument("--cohort-prefix", default="",
                    help="включать только cohort с этим префиксом")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    rows = []
    for raw in args.tsv:
        with open(raw) as fh:
            for r in csv.DictReader(fh, delimiter="\t"):
                if args.cohort_prefix and not (
                        r.get("cohort") or "").startswith(args.cohort_prefix):
                    continue
                rows.append(r)
    if not rows:
        raise SystemExit("нет строк")
    seen = set()
    out_rows = []
    for r in rows:
        key = (r.get("cohort"), r.get("P"), r.get("W"), r.get("C"),
               r.get("T"), r.get("repeat"), r.get("run_id"))
        if key in seen:
            continue
        seen.add(key)
        wall = num(r, "wall_s")
        audio = num(r, "audio_s")
        try:
            thr = float(audio) / float(wall) if float(wall) > 0 else 0.0
        except ValueError:
            thr = 0.0
        out_rows.append({
            "cohort": r.get("cohort", ""),
            "model": r.get("model", ""),
            "precision": r.get("precision", ""),
            "P": r.get("P", ""), "W": r.get("W", ""),
            "C": r.get("C", ""), "T": r.get("T", ""),
            "repeat": r.get("repeat", ""),
            "status": r.get("status", ""),
            "valid": r.get("valid", ""),
            "wall_s": num(r, "wall_s", 1),
            "audio_s": num(r, "audio_s", 1),
            "rtf": num(r, "rtf", 4),
            "throughput": f"{thr:.3f}" if thr else "",
            "ttfc_s": num(r, "ttfc_s", 2),
            "peak_tree_rss_mb": num(r, "peak_tree_rss_mb", 0),
            "peak_footprint_mb": num(r, "peak_footprint_mb", 0),
            "p95_chunk_ms": num(r, "p95_chunk_ms", 0),
            "max_pressure": r.get("max_pressure", ""),
            "swap_used_pre_mb": num(r, "swap_used_pre_mb", 0),
            "swap_used_max_mb": num(r, "swap_used_max_mb", 0),
            "corpus_sha": (r.get("corpus_sha") or "")[:12],
            "sampling": r.get("sampling", ""),
            "git_head": r.get("git_head", ""),
        })
    with open(args.out, "w", newline="") as fh:
        w = csv.DictWriter(fh, fieldnames=COLS, delimiter="\t",
                           lineterminator="\n")
        w.writeheader()
        w.writerows(out_rows)
    print(f"{args.out}: {len(out_rows)} строк")


if __name__ == "__main__":
    sys.exit(main())
