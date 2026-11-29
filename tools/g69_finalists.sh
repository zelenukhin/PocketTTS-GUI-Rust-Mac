#!/bin/zsh
# G6.9 finalists: 3+ валидных повтора в ДЕТЕРМИНИРОВАННО ПЕРЕМЕШАННОМ
# порядке, один кейс на процесс, footprint sampling включён.
#   tools/g69_finalists.sh <group> "P,W,C,T;…" [repeats=3]
set -euo pipefail
cd "${0:A:h}/.."
export ORT_DYLIB_PATH="${ORT_DYLIB_PATH:-$PWD/deps/onnxruntime/lib/libonnxruntime.dylib}"
export SHTORM_TEST_VOICE="${SHTORM_TEST_VOICE:-/Volumes/T7/Temp/models/Microsoft Brian.wav}"
export SHTORM_G69_FOOTPRINT=1
group="${1:?fast|fast_int8|slow|slow_int8}"
configs="${2:?configs}"
repeats="${3:-3}"
retries="${SHTORM_G69_RAM_RETRIES:-2}"
seed="${SHTORM_G69_SHUFFLE_SEED:-6909}"
tsv="$PWD/out/g69/final_${group}.tsv"
mkdir -p "$(dirname "$tsv")"

items=()
for cfg in ${(s:;:)configs}; do
  for rep in $(seq 1 "$repeats"); do items+=("$cfg|$rep"); done
done
shuffled=( ${(f)"$(printf '%s\n' "${items[@]}" | \
  awk -v s="$seed" 'BEGIN{srand(s)}{printf "%.9f\t%s\n", rand(), $0}' | \
  sort -n | cut -f2-)"} )
echo "=== $group finalists seed=$seed order: ${shuffled[@]}"

for item in "${shuffled[@]}"; do
  cfg="${item%|*}"; rep="${item#*|}"
  ok=0
  for attempt in $(seq 1 "$retries"); do
    echo "--- $group P=$cfg r$rep attempt $attempt/$retries"
    log=$(SHTORM_G69_GROUP="$group" SHTORM_G69_ONLY="$cfg" \
      SHTORM_G69_REPEAT_INDEX="$rep" SHTORM_G69_REPEATS=1 \
      SHTORM_G69_TSV="$tsv" \
      cargo test -p pockettts-gui-rust --release --lib real_g69_matrix \
        -- --ignored --nocapture --test-threads=1 2>&1) || true
    echo "$log" | grep -E "P=.*r$rep:|SKIP_PRESSURE|ABORTED|error" | tail -2
    if echo "$log" | grep -q "SKIP_PRESSURE"; then sleep 8; continue; fi
    ok=1; break
  done
  (( ok == 1 )) || echo "NOTE: $group P=$cfg r$rep SKIP_PRESSURE/$retries" >&2
done
echo "--- $group final TSV: $tsv"
