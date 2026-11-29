#!/bin/zsh
# G6.9 матрица по ОДНОМУ кейсу на процесс (свежий замер RAM, без
# накопления памяти между прогонами). Оценка RAM кейсы не исключает (RAM
# ADVISORY HOTFIX); SKIP_PRESSURE — исследовательский стоп по реальным
# сигналам (критическое/неизвестное давление, занятый swap), повторяется
# ограниченно, не бесконечно.
#   tools/g69_matrix_isolated.sh <group> [configs] [repeats]
# configs: "P,W,C,T;P,W,C,T;…" (по умолчанию P1W1C1 T=1..4)
set -euo pipefail
cd "${0:A:h}/.."
export ORT_DYLIB_PATH="${ORT_DYLIB_PATH:-$PWD/deps/onnxruntime/lib/libonnxruntime.dylib}"
export SHTORM_TEST_VOICE="${SHTORM_TEST_VOICE:-/Volumes/T7/Temp/models/Microsoft Brian.wav}"
group="${1:?fast|fast_int8|slow|slow_int8}"
configs="${2:-1,1,1,1;1,1,1,2;1,1,1,3;1,1,1,4}"
repeats="${3:-1}"
retries="${SHTORM_G69_RAM_RETRIES:-3}"
tsv="$PWD/out/g69/results_${group}.tsv"
mkdir -p "$(dirname "$tsv")"

for cfg in ${(s:;:)configs}; do
  for rep in $(seq 1 "$repeats"); do
    ok=0
    for attempt in $(seq 1 "$retries"); do
      echo "=== $group P=$cfg r$rep attempt $attempt/$retries ==="
      log=$(SHTORM_G69_GROUP="$group" SHTORM_G69_ONLY="$cfg" \
        SHTORM_G69_REPEAT_INDEX="$rep" SHTORM_G69_REPEATS=1 \
        SHTORM_G69_TSV="$tsv" \
        cargo test -p pockettts-gui-rust --release --lib real_g69_matrix \
          -- --ignored --nocapture --test-threads=1 2>&1) || true
      echo "$log" | grep -E "P=.*r$rep:|SKIP_PRESSURE|ABORTED|error" | tail -2
      if echo "$log" | grep -q "SKIP_PRESSURE"; then
        sleep 8
        continue
      fi
      ok=1
      break
    done
    if (( ok == 0 )); then
      echo "NOTE: $group P=$cfg r$rep остался SKIP_PRESSURE после $retries попыток" >&2
    fi
  done
done
echo "--- $group TSV: $tsv"
awk -F'\t' 'NR>1 {c[$11]++} END {for (s in c) printf "%-24s %d\n", s, c[s]}' "$tsv" 2>/dev/null | sort
