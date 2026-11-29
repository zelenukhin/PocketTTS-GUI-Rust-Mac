#!/usr/bin/env python3
"""PRODUCTIVE MAX THROUGHPUT (PR №5): сводка matched-серий.

Читает TSV, записанные tools/g610_matched.py (48 колонок G6.9 harness +
метаданные), и печатает по когортам:

- по конфигурации: n, медиана/мин/макс RTF, медиана throughput
  (аудио-секунды / wall, по одному прогону), TTFC, RSS/footprint,
  p95 чанка, max pressure, max swap;
- парные сравнения по replicate-блокам с опорной конфигурацией:
  Δthroughput в каждом блоке, число побед/поражений, медиана Δ.

Порог практической значимости НЕ применяется: политика PR №5 — максимум
измеренной медианной throughput, небольшой выигрыш допустим. Скрипт только
читает артефакты, ничего не запускает и не меняет.

    python3 tools/pmt_matched.py --tsv docs/RAMH_FAST_FP32_MATCHED.tsv \
      --ref 1,2,2,2 --out out/pmt/ramh_summary.csv
"""
import argparse
import csv
import statistics
import sys
from pathlib import Path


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


def rep_of(row):
    """Номер matched-блока: в новых TSV — repeat, в G610 — replicate."""
    v = row.get("repeat")
    if v in ("", None):
        v = row.get("replicate")
    try:
        return int(v)
    except (TypeError, ValueError):
        return 0


def throughput(row):
    wall = f(row, "wall_s")
    return f(row, "audio_s") / wall if wall > 0 else 0.0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tsv", action="append", required=True,
                    help="TSV от g610_matched.py (можно несколько)")
    ap.add_argument("--ref", default="", help="опорная конфигурация P,W,C,T")
    ap.add_argument("--cohort", default="", help="фильтр по cohort (необязательно)")
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    rows = []
    for raw in args.tsv:
        path = Path(raw)
        if not path.is_file():
            raise SystemExit(f"нет TSV: {path}")
        with path.open() as fh:
            for r in csv.DictReader(fh, delimiter="\t"):
                r["_source"] = path.name
                rows.append(r)
    if not rows:
        raise SystemExit("пустой TSV")
    if "valid" not in rows[0]:
        raise SystemExit("TSV без колонки valid — не от g610_matched.py?")

    if args.cohort:
        rows = [r for r in rows if r.get("cohort") == args.cohort]
    total = len(rows)
    valid = [r for r in rows
             if r.get("valid") == "1" and r.get("status") == "Завершено"]
    invalid = [r for r in rows if r not in valid]
    print(f"строк {total}, валидных {len(valid)}, "
          f"невалидных/SKIP {len(invalid)}")
    for r in invalid:
        print(f"  невалидно: cohort={r.get('cohort')} "
              f"{r.get('P')},{r.get('W')},{r.get('C')},{r.get('T')} "
              f"r{r.get('repeat') or r.get('replicate')} status={r.get('status')} "
              f"reason={r.get('invalid_reason')}")

    cohorts = {}
    for r in valid:
        cohorts.setdefault(r.get("cohort") or "-", {}).setdefault(
            cfg_of(r), []).append(r)

    ref = tuple(int(x) for x in args.ref.split(",")) if args.ref else None
    summary = []
    for cohort, groups in cohorts.items():
        print(f"\n=== cohort {cohort} ===")
        header = ("cfg", "n", "rtf_med", "rtf_min", "rtf_max",
                  "thr_med", "thr_min", "thr_max", "ttfc_med",
                  "wall_med", "rss_med", "fp_med", "p95_med",
                  "press_max", "swap_max")
        print("\t".join(header))
        for cfg in sorted(groups):
            rs = groups[cfg]
            rtfs = sorted(f(r, "rtf") for r in rs)
            thrs = sorted(throughput(r) for r in rs)
            walls = [f(r, "wall_s") for r in rs]
            ttfc = [f(r, "ttfc_s") for r in rs if f(r, "ttfc_s") >= 0]
            rss = [f(r, "peak_tree_rss_mb") for r in rs
                   if f(r, "peak_tree_rss_mb") > 0]
            fp = [f(r, "peak_footprint_mb") for r in rs
                  if f(r, "peak_footprint_mb") > 0]
            p95 = [f(r, "p95_chunk_ms") for r in rs if f(r, "p95_chunk_ms") > 0]
            row = {
                "cohort": cohort, "cfg": cfg_str(cfg), "P": cfg[0],
                "W": cfg[1], "C": cfg[2], "T": cfg[3], "n": len(rs),
                "rtf_median": statistics.median(rtfs),
                "rtf_min": min(rtfs), "rtf_max": max(rtfs),
                "throughput_median": statistics.median(thrs),
                "throughput_min": min(thrs), "throughput_max": max(thrs),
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
                f"{row['rtf_max']:.4f}",
                f"{row['throughput_median']:.3f}",
                f"{row['throughput_min']:.3f}",
                f"{row['throughput_max']:.3f}",
                f"{row['ttfc_median']:.2f}" if row["ttfc_median"] else "-",
                f"{row['wall_median']:.1f}",
                f"{row['rss_median']:.0f}" if row["rss_median"] else "-",
                f"{row['footprint_median']:.0f}" if row["footprint_median"] else "-",
                f"{row['p95_median']:.0f}" if row["p95_median"] else "-",
                str(row["max_pressure"]), f"{row['swap_max_mb']:.0f}",
            ]))

        if ref is not None and ref in groups and len(groups) > 1:
            print(f"\n--- парно к {cfg_str(ref)} внутри {cohort} "
                  f"(Δthroughput, %) ---")
            ref_by_rep = {rep_of(r): r for r in groups[ref]}
            for cfg in sorted(groups):
                if cfg == ref:
                    continue
                deltas = []
                for rep in sorted(rep_of(r) for r in groups[cfg]):
                    r1 = ref_by_rep.get(rep)
                    if r1 is None:
                        continue
                    r2 = next(x for x in groups[cfg]
                              if rep_of(x) == rep)
                    t1, t2 = throughput(r1), throughput(r2)
                    d = (t2 / t1 - 1.0) * 100.0 if t1 > 0 else 0.0
                    deltas.append(d)
                    print(f"  блок {rep}: {t2:.3f} vs {t1:.3f} → {d:+.1f}%")
                if deltas:
                    wins = sum(1 for d in deltas if d > 0)
                    print(f"  итог {cfg_str(cfg)}: блоков {len(deltas)}, "
                          f"побед {wins}, медиана Δ "
                          f"{statistics.median(deltas):+.1f}%")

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
