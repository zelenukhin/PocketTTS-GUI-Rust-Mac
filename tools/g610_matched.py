#!/usr/bin/env python3
"""G6.10 matched-cohort runner.

Один кейс — один процесс (production execute_batch через real_g69_matrix).
Кандидаты идут перемешанными блоками: каждый блок (replicate) содержит
каждого кандидата ровно один раз. Все кейсы серии имеют одинаковые
sampling/monitor настройки; footprint для speed-серии выключен у ВСЕХ,
для memory-серии включён у ВСЕХ (отдельная серия).

Метаданные (session/cohort/sequence/replicate/sampling/parser/...)
дописываются к 48-колоночной строке G6.9 harness. Валидность строки
проверяется строго: status=Завершено, config совпал, все чанки и файл
завершены. Исследовательский стоп (SKIP_PRESSURE: критическое/неизвестное
давление памяти ОС или занятый swap — явные сигналы реальных ресурсов;
strict-режим пропускает и warning для сравнимости условий блоков)
повторяется ограниченно; прочие ошибки не маскируются.

RAM ADVISORY HOTFIX (PR №3): эвристическая оценка доступной RAM больше НЕ
исключает кейсы (прежде — SKIP_RAM по `!fits`, из-за чего потенциально
рабочие топологии 3P/4P FP32 не измерялись). Оценка пишется в TSV как
диагностика (adm_*), решают только реальные сигналы ресурсов.
"""
import argparse
import csv
import datetime as dt
import json
import os
import random
import re
import statistics
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
G69_COLS = [
    "run_id", "group", "precision", "policy", "model", "P", "W", "C", "T",
    "repeat", "order", "status", "wall_s", "startup_s", "ttfc_s", "steady_s",
    "audio_s", "rtf", "cpu_util", "peak_tree_rss_mb", "footprint_baseline_mb",
    "peak_footprint_mb", "footprint_incremental_mb", "p95_chunk_ms",
    "median_chunk_ms", "max_chunk_ms", "thermal_warning", "loaded_pockets",
    "chunks_done", "chunks_total", "files_completed", "adm_available_mb",
    "adm_free_at_measurement_mb", "pre_pressure", "post_pressure",
    "max_pressure", "swap_used_pre_mb", "swap_used_post_mb", "swap_used_max_mb",
    "swap_free_post_mb", "wav_rate", "wav_channels", "wav_bits", "corpus_sha",
    "voice_sha", "model_sha", "abort_reason", "summary",
]
META_COLS = [
    "session", "cohort", "sequence", "replicate", "sampling", "parser_version",
    "git_head", "policy_meta", "attempt", "started_at", "finished_at",
    "expected_cfg", "valid", "invalid_reason",
]
ALL_COLS = G69_COLS + META_COLS


def now_utc():
    return dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")


def git_head():
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, text=True
        ).strip()
    except Exception:
        return "unknown"


def read_swap_used_mb():
    """Занятый swap, МиБ (None, если системный API не ответил).

    PR №5: значение фиксируется ОДИН раз в начале серии и передаётся
    harness'у как базовая линия; gate/монитор решают по РОСТУ swap, а не
    по накопленному сторонними приложениями значению.
    """
    try:
        out = subprocess.check_output(
            ["sysctl", "-n", "vm.swapusage"], text=True, timeout=10
        )
        m = re.search(r"used = ([0-9.]+)M", out)
        return int(float(m.group(1))) if m else None
    except Exception:
        return None


def parse_cfg(raw):
    p, w, c, t = (int(x) for x in raw.split(","))
    return (p, w, c, t)


def cfg_str(cfg):
    return "P%dW%dC%dT%d" % cfg


def append_tsv(path, header, row):
    path.parent.mkdir(parents=True, exist_ok=True)
    need_header = not path.exists() or path.stat().st_size == 0
    with path.open("a", newline="") as f:
        w = csv.writer(f, delimiter="\t", lineterminator="\n")
        if need_header:
            w.writerow(header)
        w.writerow(row)


def append_failure(path, row):
    header = ["session", "cohort", "sequence", "replicate", "cfg", "attempt",
              "started_at", "finished_at", "reason"]
    append_tsv(path, header, row)


def read_one_row(tmp_path):
    if not tmp_path.exists():
        return None, "TSV не создан"
    rows = list(csv.reader(tmp_path.open(), delimiter="\t"))
    data = [r for r in rows if r and r[0] != "run_id"]
    if len(data) != 1:
        return None, f"ожидалась 1 строка, найдено {len(data)}"
    r = data[0]
    if len(r) != len(G69_COLS):
        return None, f"колонок {len(r)}, ожидалось {len(G69_COLS)}"
    return r, ""


def run_case(args, cfg, rep, seq, sampling, temp_root, log_root):
    p, w, c, t = cfg
    started = now_utc()
    last_reason = ""
    for attempt in range(1, args.retries + 1):
        tag = f"{args.session}_{seq:03d}_r{rep}_a{attempt}_{cfg_str(cfg)}"
        tmp = temp_root / f"{tag}.tsv"
        log = log_root / f"{tag}.log"
        env = dict(os.environ)
        env.update({
            "SHTORM_G69_GROUP": args.group,
            "SHTORM_G69_ONLY": f"{p},{w},{c},{t}",
            "SHTORM_G69_REPEAT_INDEX": str(rep),
            "SHTORM_G69_REPEATS": "1",
            "SHTORM_G69_TSV": str(tmp),
            "SHTORM_G69_FOOTPRINT": "1" if sampling == "memory" else "0",
            "SHTORM_G69_SHUFFLE_SEED": str(args.seed),
            "SHTORM_G69_OUT": str(Path(args.workdir).resolve() / "g69"),
        })
        if args.swap_base_mb is not None:
            env["SHTORM_G69_SWAP_BASE_MB"] = str(args.swap_base_mb)
        if args.corpus:
            env["SHTORM_G69_CORPUS"] = str(Path(args.corpus).resolve())
        cmd = [
            "cargo", "test", "-p", "pockettts-gui-rust", "--release", "--lib",
            "real_g69_matrix", "--", "--ignored", "--nocapture",
            "--test-threads=1",
        ]
        with log.open("wb") as f:
            proc = subprocess.run(cmd, cwd=ROOT, env=env, stdout=f,
                                  stderr=subprocess.STDOUT)
        row, err = read_one_row(tmp)
        if row is None:
            last_reason = f"нет строки результата: {err}"
            if attempt < args.retries:
                print(f"[{tag}] {last_reason}; повтор", file=sys.stderr)
                continue
            finished = now_utc()
            append_failure(
                args.failures, [args.session, args.cohort, seq, rep,
                                cfg_str(cfg), attempt, started, finished,
                                last_reason])
            return None
        status = row[11]
        skipped = status.startswith("SKIP")  # SKIP_PRESSURE — стоп по ресурсам
        if skipped and attempt < args.retries:
            last_reason = status
            print(f"[{tag}] {status}; повтор {attempt}/{args.retries}",
                  file=sys.stderr)
            continue
        if skipped:
            last_reason = f"{status} после исчерпания повторов"
        # Строгая проверка: успех — только полностью завершённый кейс.
        cfg_ok = (row[5], row[6], row[7], row[8]) == (str(p), str(w), str(c), str(t))
        try:
            done = int(row[28] or 0)
            total = int(row[29] or 0)
            files = int(row[30] or 0)
            audio = float(row[16] or 0)
        except ValueError:
            done = total = files = 0
            audio = 0.0
        valid = (status == "Завершено" and cfg_ok and total > 0
                 and done == total and files >= 1 and audio > 0.0)
        if not valid:
            bits = []
            if status != "Завершено":
                bits.append(f"status={status}")
            if not cfg_ok:
                bits.append("config_mismatch")
            if total <= 0 or done != total:
                bits.append(f"chunks={done}/{total}")
            if files < 1:
                bits.append("files_completed=0")
            if audio <= 0.0:
                bits.append("audio=0")
            last_reason = "; ".join(bits) or "invalid"
        finished = now_utc()
        meta = [args.session, args.cohort, seq, rep, sampling,
                args.parser_version, args.git_head, args.policy_meta, attempt,
                started, finished, cfg_str(cfg), "1" if valid else "0",
                last_reason]
        append_tsv(args.tsv, ALL_COLS, row + meta)
        print(f"[{tag}] {status} valid={int(valid)} "
              f"rtf={row[17]} chunks={row[28]}/{row[29]}"
              + ("" if valid else f" ({last_reason})"), file=sys.stderr)
        return row
    return None


def summarize(tsv, cohort, out_csv):
    rows = list(csv.DictReader(tsv.open(), delimiter="\t"))
    groups = {}
    for r in rows:
        if r.get("cohort") != cohort:
            continue
        if r.get("valid") != "1":
            continue
        cfg = (int(r["P"]), int(r["W"]), int(r["C"]), int(r["T"]))
        groups.setdefault(cfg, []).append(r)
    out = []
    for cfg, rs in sorted(groups.items()):
        rtfs = [float(r["rtf"]) for r in rs]
        walls = [float(r["wall_s"]) for r in rs]
        audio = [float(r["audio_s"]) for r in rs]
        ttfc = [float(r["ttfc_s"]) for r in rs if float(r["ttfc_s"]) >= 0]
        rss = [float(r["peak_tree_rss_mb"]) for r in rs if float(r["peak_tree_rss_mb"]) > 0]
        fp = [float(r["peak_footprint_mb"]) for r in rs if float(r["peak_footprint_mb"]) > 0]
        n = len(rtfs)
        if n >= 4:
            q = statistics.quantiles(rtfs, n=4, method="inclusive")
            iqr = q[2] - q[0]
            spread_kind = "iqr_inclusive"
        else:
            iqr = max(rtfs) - min(rtfs)
            spread_kind = "min_max"
        out.append({
            "cohort": cohort, "cfg": cfg_str(cfg), "P": cfg[0], "W": cfg[1],
            "C": cfg[2], "T": cfg[3], "n": n,
            "rtf_median": statistics.median(rtfs),
            "rtf_spread": iqr, "spread_kind": spread_kind,
            "rtf_min": min(rtfs), "rtf_max": max(rtfs),
            "throughput": statistics.median(audio) / statistics.median(walls),
            "ttfc_median": statistics.median(ttfc) if ttfc else None,
            "wall_median": statistics.median(walls),
            "audio_median": statistics.median(audio),
            "rss_median": statistics.median(rss) if rss else None,
            "footprint_median": statistics.median(fp) if fp else None,
        })
    if out:
        with out_csv.open("w", newline="") as f:
            w = csv.DictWriter(f, fieldnames=list(out[0].keys()))
            w.writeheader()
            w.writerows(out)
    print(f"summary: {out_csv} ({len(out)} configs)")
    for r in out:
        print("{cfg}: n={n} RTF med={rtf_median:.4f} {spread_kind}={rtf_spread:.4f} "
              "[{rtf_min:.4f}..{rtf_max:.4f}] thr={throughput:.3f}".format(**r))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--group", required=True,
                    choices=["fast", "fast_int8", "slow", "slow_int8"])
    ap.add_argument("--configs", required=True,
                    help='например "1,2,2,4;1,2,2,2"')
    ap.add_argument("--reps", type=int, default=3)
    ap.add_argument("--session", required=True)
    ap.add_argument("--cohort", required=True)
    ap.add_argument("--tsv", required=True)
    ap.add_argument("--failures", required=True)
    ap.add_argument("--corpus", default="")
    ap.add_argument("--sampling", choices=["speed", "memory"], default="speed")
    ap.add_argument("--retries", type=int, default=2)
    ap.add_argument("--seed", type=int, default=610)
    ap.add_argument("--parser-version", default="g69_phys_peak_v1")
    ap.add_argument("--swap-baseline-mb", type=int, default=-1,
                    help="базовая линия swap, МиБ (-1 — замерить сейчас; "
                         "gate решает по росту, PR №5)")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--workdir", default="out/g610",
                    help="каталог tmp/logs/summary серий (по умолчанию out/g610)")
    ap.add_argument("--policy-meta", default="ram-advisory",
                    help="метка политики в policy_meta (v4 — серии до hotfix)")
    args = ap.parse_args()
    args.tsv = Path(args.tsv)
    args.failures = Path(args.failures)
    args.git_head = git_head()
    args.swap_base_mb = (args.swap_baseline_mb
                         if args.swap_baseline_mb >= 0
                         else read_swap_used_mb())
    if args.swap_base_mb is not None:
        args.policy_meta = f"{args.policy_meta};swap_base_mb={args.swap_base_mb}"
        print(f"swap baseline (PR №5): {args.swap_base_mb} МиБ "
              f"(порог роста 2048)", file=sys.stderr)
    else:
        print("swap baseline: n/a — harness применит абсолютный порог 2048 МиБ",
              file=sys.stderr)
    configs = [parse_cfg(x) for x in args.configs.split(";") if x]
    if not configs:
        raise SystemExit("пустой список конфигураций")
    # Перемешанные блоки: каждый replicate — перестановка всех кандидатов.
    queue = []
    for rep in range(1, args.reps + 1):
        block = configs[:]
        random.Random(args.seed + rep).shuffle(block)
        queue.extend((cfg, rep) for cfg in block)
    if args.dry_run:
        for i, (cfg, rep) in enumerate(queue, 1):
            print(i, rep, cfg_str(cfg))
        return
    temp_root = ROOT / args.workdir / "tmp"
    log_root = ROOT / args.workdir / "logs"
    temp_root.mkdir(parents=True, exist_ok=True)
    log_root.mkdir(parents=True, exist_ok=True)
    print(f"session={args.session} cohort={args.cohort} cases={len(queue)} "
          f"sampling={args.sampling} retries={args.retries}", file=sys.stderr)
    for seq, (cfg, rep) in enumerate(queue, 1):
        run_case(args, cfg, rep, seq, args.sampling, temp_root, log_root)
    summarize(args.tsv, args.cohort,
              ROOT / args.workdir / f"{args.cohort}_summary.csv")


if __name__ == "__main__":
    main()
