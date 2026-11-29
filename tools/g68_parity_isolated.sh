#!/bin/zsh
# Изолированный production parity: ОДИН кейс = ОДИН процесс (свежий замер
# RAM, без накопления аллокаций/кэша между кейсами). Оценка RAM кейсы не
# исключает (RAM ADVISORY HOTFIX); пропуск — только SKIP_PRESSURE.
#   tools/g68_parity_isolated.sh int8|fp32|rules
set -euo pipefail
cd "${0:A:h}/.."
export ORT_DYLIB_PATH="${ORT_DYLIB_PATH:-$PWD/deps/onnxruntime/lib/libonnxruntime.dylib}"
export SHTORM_TEST_VOICE="${SHTORM_TEST_VOICE:-/Volumes/T7/Temp/models/Microsoft Brian.wav}"
group="${1:?int8|fp32|rules}"
case "$group" in
  int8)
    test_name=real_g68_parity_pwc_int8
    tags=(p1w1c1t2 p1w2c1t2 p1w2c2t2 p2w1c1t2 p2w1c2t2 p1w3c3t2 p2w2c2t2)
    ;;
  fp32)
    test_name=real_g68_parity_pwc_fp32
    tags=(p1w1c1t2 p1w2c1t2 p1w2c2t2 p2w1c1t2 p2w1c2t2 p1w3c3t2 p2w2c2t2)
    ;;
  rules)
    test_name=real_g68_char_rules_parity_p1_p2
    tags=(p1w1c1t2 p1w2c2t2 p2w1c1t2 p2w1c2t2 p1w3c3t2)
    ;;
  *) echo "usage: $0 int8|fp32|rules" >&2; exit 2 ;;
esac
out="$PWD/out/g69/parity_${group}.tsv"
mkdir -p "$(dirname "$out")"
: > "$out"
printf 'tag\tstatus\tbytes\tsha256\n' >> "$out"
saw_p1=0; saw_multi=0; first_sha=""; first_tag=""; ok=0; skipped=0
retries="${SHTORM_PARITY_RETRIES:-6}"
for tag in $tags; do
  bytes=""; sha=""
  for attempt in $(seq 1 "$retries"); do
    echo "=== $group/$tag (attempt $attempt/$retries) ==="
    log=$(SHTORM_PARITY_ONLY="$tag" cargo test -p pockettts-gui-rust --release --lib \
      "$test_name" -- --ignored --nocapture --test-threads=1 2>&1) || true
    echo "$log" | grep -E "\[[a-z0-9]+/$tag\]|SKIP|ПАРИТЕТ|R1" | tail -3
    bytes=$(echo "$log" | sed -nE "s/.*\[([^]]*\/)?$tag\] ([0-9]+) байт.*/\2/p" | tail -1)
    sha=$(echo "$log" | sed -nE "s/.*\[([^]]*\/)?$tag\] .*SHA256 ([0-9a-f]{64}).*/\2/p" | tail -1)
    [[ -n "$bytes" && -n "$sha" ]] && break
    sleep 5
  done
  if [[ -n "$bytes" && -n "$sha" ]]; then
    printf '%s\tOK\t%s\t%s\n' "$tag" "$bytes" "$sha" >> "$out"
    if [[ -z "$first_sha" ]]; then first_sha="$sha"; first_tag="$tag"; fi
    if [[ "$sha" != "$first_sha" ]]; then
      echo "MISMATCH: $tag $sha != $first_tag $first_sha" >&2
      exit 1
    fi
    ok=$((ok+1))
    [[ "$tag" == p1* ]] && saw_p1=1
    [[ "$tag" == p2* ]] && saw_multi=1
  else
    printf '%s\tSKIP_OR_FAIL\t\t\n' "$tag" >> "$out"
    skipped=$((skipped+1))
  fi
done
echo "--- $group: OK $ok, SKIP $skipped, TSV $out"
if (( ok >= 2 && saw_p1 == 1 && saw_multi == 1 )); then
  echo "PARITY_CONFIRMED $group (P1 и P>1, SHA $first_sha)"
else
  echo "PARITY_NOT_CONFIRMED $group (P1=$saw_p1 P>1=$saw_multi OK=$ok)"
fi
