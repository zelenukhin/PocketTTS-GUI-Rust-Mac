#!/bin/zsh
# G6.9 Research runner: production execute_batch, one group at a time.
# Не убивает сторонние процессы, не меняет системные настройки. Оценка RAM
# кейсы не исключает (RAM ADVISORY HOTFIX); SKIP_PRESSURE — исследовательский
# стоп по реальным сигналам (давление памяти ОС critical/unknown, swap).
#
#   tools/g69_research.sh gate              # только снимок стенда/оценка
#   tools/g69_research.sh smoke fast_int8   # короткий корпус, P1W1C1T4
#   tools/g69_research.sh run fast          # базовая матрица группы
#   tools/g69_research.sh run-all           # базовые матрицы всех групп
#   (полная/расширенная матрица — через SHTORM_G69_CONFIGS, отдельно)
#
# Env: SHTORM_TEST_VOICE, SHTORM_G69_REPEATS, SHTORM_G69_CONFIGS,
# SHTORM_G69_CORPUS, SHTORM_G69_TSV, SHTORM_G69_WARMUP=1,
# SHTORM_G69_FOOTPRINT=1, SHTORM_G69_SHUFFLE_SEED.
set -euo pipefail
cd "${0:A:h}/.."

export ORT_DYLIB_PATH="${ORT_DYLIB_PATH:-$PWD/deps/onnxruntime/lib/libonnxruntime.dylib}"
export SHTORM_TEST_VOICE="${SHTORM_TEST_VOICE:-/Volumes/T7/Temp/models/Microsoft Brian.wav}"
if [[ ! -f "$ORT_DYLIB_PATH" ]]; then
  echo "нет ORT: $ORT_DYLIB_PATH" >&2
  exit 1
fi
if [[ ! -f "$SHTORM_TEST_VOICE" ]]; then
  echo "нет тестового голоса: $SHTORM_TEST_VOICE (задайте SHTORM_TEST_VOICE)" >&2
  exit 1
fi

run_group() {
  local group="$1" gate="${2:-0}"
  if [[ "$gate" == "1" ]]; then
    echo "=== G6.9 $group (gate only) ==="
  else
    echo "=== G6.9 $group ==="
  fi
  SHTORM_G69_GROUP="$group" SHTORM_G69_GATE_ONLY="$gate" \
    cargo test -p pockettts-gui-rust --release --lib real_g69_matrix \
      -- --ignored --nocapture --test-threads=1
}

case "${1:-gate}" in
  gate)
    for g in fast fast_int8 slow slow_int8; do run_group "$g" 1; done
    ;;
  smoke)
    g="${2:?группа: fast|fast_int8|slow|slow_int8}"
    SHTORM_G69_CORPUS="$PWD/tests/g69/corpus_ru_short.txt" \
    SHTORM_G69_CONFIGS="1,1,1,4" SHTORM_G69_REPEATS=1 \
      run_group "$g" 0
    ;;
  run)
    g="${2:?группа: fast|fast_int8|slow|slow_int8}"
    run_group "$g" 0
    ;;
  run-all)
    echo "run-all = только БАЗОВАЯ матрица (11 конфигураций) на группу;"
    echo "расширенные топологии запускаются отдельно через SHTORM_G69_CONFIGS."
    for g in fast fast_int8 slow slow_int8; do run_group "$g" 0; done
    ;;
  *)
    echo "usage: $0 gate|smoke <group>|run <group>|run-all" >&2
    exit 2
    ;;
esac
