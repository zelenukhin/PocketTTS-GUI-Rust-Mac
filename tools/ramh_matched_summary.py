#!/usr/bin/env python3
"""RAM ADVISORY HOTFIX (PR №3): сводка matched-серии Fast FP32.

Читает TSV, записанный tools/g610_matched.py (48 колонок G6.9 harness +
метаданные), фильтрует валидные строки (`valid=1`, `status=Завершено`) и
печатает:

- по конфигурации: n, медианы RTF/throughput/TTFC/wall, разброс,
  RSS/footprint, p95 по чанкам, max pressure, swap max;
- парные сравнения по replicate-блокам с опорной конфигурацией
  (по умолчанию текущий Optimal P1W2C2T2): Δthroughput в каждом блоке,
  число побед/поражений, медиана Δ (порог G6.10 — 10%).

Только чтение артефактов; никаких прогонов и системных изменений.

    python3 tools/ramh_matched_summary.py \
      --tsv out/ram_hotfix/fast_fp32_matched.tsv \
      --out out/ram_hotfix/fast_fp32_summary.csv
"""
import argparse
import csv
import statistics
import sys
from pathlib import Path

NUM = ("wall_s", "startup_s", "ttfc_s", "audio_s", "rtf", "cpu_util",
       "peak_tree_rss_mb", "peak_footprint_mb", "footprint_incremental_mb",
       "p95_chunk_ms", "max_pressure", "swap_used_max_mb", "loaded_pockets",
       "chunks_done", "chunks_total", "files_completed")


def f(row, key, default=0.0):
    try:
        v = row.get(key, "")
        return float(v) if v not in ("", None) else default
    except (TypeError, ValueError):
        return default


def cfg_of(row):
    return (int(row["P"]), int(row["W"]), int(row["C"]), int(row["T"]))


def cfg_str(cfg):
    return "P%dW%dC%dT%d" % cfg


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tsv", required=True)
    ap.add_argument("--ref", default="1,2,2,2",
                    help="опорная конфигурация P,W,C,T (по умолчанию Optimal)")
    ap.add_argument("--threshold", type=float, default=10.0,
                    help="порог практической значимости, %% (G6.10: 10)")
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    path = Path(args.tsv)
    if not path.is_file():
        raise SystemExit(f"нет TSV: {path}")
    rows = list(csv.DictReader(path.open(), delimiter="\t"))
    if not rows:
        raise SystemExit("пустой TSV")
    if "valid" not in rows[0]:
        raise SystemExit("TSV без колонки valid — не от g610_matched.py?")

    total = len(rows)
    valid = [r for r in rows
             if r.get("valid") == "1" and r.get("status") == "Завершено"]
    invalid = [r for r in rows if r not in valid]
    print(f"строк {total}, валидных {len(valid)}, "
          f"невалидных/SKIP {len(invalid)}")
    for r in invalid:
        print(f"  невалидно: {r.get('P')},{r.get('W')},{r.get('C')},{r.get('T')} "
              f"r{r.get('repeat')} status={r.get('status')} "
              f"reason={r.get('invalid_reason')}")

    groups = {}
    for r in valid:
        groups.setdefault(cfg_of(r), []).append(r)

    ref = tuple(int(x) for x in args.ref.split(","))
    print("\n=== по конфигурациям (валидные) ===")
    header = ("cfg", "n", "rtf_med", "rtf_min", "rtf_max", "thr_med",
              "ttfc_med", "wall_med", "rss_med", "fp_med", "p95_med",
              "press_max", "swap_max")
    print("\t".join(header))
    summary = []
    for cfg in sorted(groups):
        rs = groups[cfg]
        rtfs = sorted(f(r, "rtf") for r in rs)
        walls = [f(r, "wall_s") for r in rs]
        audio = [f(r, "audio_s") for r in rs]
        thr = statistics.median(audio) / statistics.median(walls) if walls else 0.0
        ttfc = [f(r, "ttfc_s") for r in rs if f(r, "ttfc_s") >= 0]
        rss = [f(r, "peak_tree_rss_mb") for r in rs if f(r, "peak_tree_rss_mb") > 0]
        fp = [f(r, "peak_footprint_mb") for r in rs
              if f(r, "peak_footprint_mb") > 0]
        p95 = [f(r, "p95_chunk_ms") for r in rs if f(r, "p95_chunk_ms") > 0]
        row = {
            "cfg": cfg_str(cfg), "P": cfg[0], "W": cfg[1], "C": cfg[2],
            "T": cfg[3], "n": len(rs),
            "rtf_median": statistics.median(rtfs),
            "rtf_min": min(rtfs), "rtf_max": max(rtfs),
            "throughput": thr,
            "ttfc_median": statistics.median(ttfc) if ttfc else None,
            "wall_median": statistics.median(walls),
            "rss_median": statistics.median(rss) if rss else None,
            "footprint_median": statistics.median(fp) if fp else None,
            "p95_median": statistics.median(p95) if p95 else None,
            "max_pressure": max(f(r, "max_pressure") for r in rs),
            "swap_max_mb": max(f(r, "swap_used_max_mb") for r in rs),
        }
        summary.append(row)
        print("\t".join([
            row["cfg"], str(row["n"]),
            f"{row['rtf_median']:.4f}", f"{row['rtf_min']:.4f}",
            f"{row['rtf_max']:.4f}", f"{row['throughput']:.3f}",
            f"{row['ttfc_median']:.2f}" if row["ttfc_median"] else "-",
            f"{row['wall_median']:.1f}",
            f"{row['rss_median']:.0f}" if row["rss_median"] else "-",
            f"{row['footprint_median']:.0f}" if row["footprint_median"] else "-",
            f"{row['p95_median']:.0f}" if row["p95_median"] else "-",
            str(row["max_pressure"]), f"{row['swap_max_mb']:.0f}",
        ]))

    # парные сравнения по блокам (replicate) с опорной конфигурацией
    if ref in groups and len(groups) > 1:
        print(f"\n=== парно к {cfg_str(ref)} по блокам (Δthroughput, %) ===")
        ref_by_rep = {int(r["repeat"]): r for r in groups[ref]}
        paired_rows = []
        for cfg in sorted(groups):
            if cfg == ref:
                continue
            deltas = []
            print(f"{cfg_str(cfg)}:")
            for rep in sorted(int(r["repeat"]) for r in groups[cfg]):
                r1 = ref_by_rep.get(rep)
                r2 = next(x for x in groups[cfg] if int(x["repeat"]) == rep)
                if r1 is None:
                    continue
                def thr(x):
                    return f(x, "audio_s") / f(x, "wall_s") if f(x, "wall_s") > 0 else 0.0
                d = (thr(r2) / thr(r1) - 1.0) * 100.0 if thr(r1) > 0 else 0.0
                deltas.append(d)
                print(f"  блок {rep}: {thr(r2):.3f} vs {thr(r1):.3f} → "
                      f"{d:+.1f}%  (RTF {f(r2,'rtf'):.4f} vs {f(r1,'rtf'):.4f})")
            wins = sum(1 for d in deltas if d > 0)
            med = statistics.median(deltas) if deltas else 0.0
            verdict = ("ВЫИГРЫШ ≥ порога" if med >= args.threshold and wins == len(deltas)
                       else "в пределах шума/порога")
            print(f"  итог: блоков {len(deltas)}, побед {wins}, медиана Δ {med:+.1f}% → "
                  f"{verdict}")
            paired_rows.append({
                "cfg": cfg_str(cfg), "ref": cfg_str(ref),
                "blocks": len(deltas), "wins": wins,
                "delta_median_pct": med, "threshold_pct": args.threshold,
                "verdict": verdict,
            })

    if args.out:
        out = Path(args.out)
        out.parent.mkdir(parents=True, exist_ok=True)
        with out.open("w", newline="") as fh:
            w = csv.DictWriter(fh, fieldnames=list(summary[0].keys()))
            w.writeheader()
            w.writerows(summary)
        print(f"\nCSV: {out}")


if __name__ == "__main__":
    sys.exit(main())
