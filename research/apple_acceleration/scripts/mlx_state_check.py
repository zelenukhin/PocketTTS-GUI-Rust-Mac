"""B4-2: does MLX generate_audio() mutate the caller's state? Are repeated
runs with the same seed + equivalent state bit-identical?

Usage:
  PYTHONPATH=third_party/pocket-tts-mlx ./venv-mlx/bin/python scripts/mlx_state_check.py \
      --model /Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2/Shtorm_PocketTTS_RU_v2_fast
"""
import argparse
import copy
import hashlib
import os

import numpy as np


def state_digest(state):
    h = hashlib.sha256()
    def walk(x):
        if isinstance(x, dict):
            for k in sorted(x):
                h.update(str(k).encode()); walk(x[k])
        elif isinstance(x, (list, tuple)):
            for v in x:
                walk(v)
        else:
            try:
                import mlx.core as mx
                if isinstance(x, mx.array):
                    mx.eval(x)
                    h.update(np.ascontiguousarray(np.array(x)).tobytes())
                    h.update(str(x.dtype).encode()); h.update(str(x.shape).encode())
                    return
            except Exception:
                pass
            h.update(str(type(x)).encode()); h.update(str(x).encode())
    walk(state)
    return h.hexdigest()[:16]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    args = ap.parse_args()
    os.chdir(args.model)

    import mlx.core as mx
    from pocket_tts_mlx.models.tts_model import TTSModel

    model = TTSModel.load_model(config="config.yaml")
    state = model.get_state_for_audio_prompt("/Volumes/T7/Temp/models/Microsoft Brian.wav")
    d0 = state_digest(state)

    text = "Проверка первого прогона синтеза речи."
    # run 1: default copy_state=True
    mx.random.seed(42)
    a1 = np.array(model.generate_audio(state, text))
    d1 = state_digest(state)
    print(f"state digest: before={d0} after_copy_run={d1} "
          f"{'UNCHANGED (copy works)' if d0 == d1 else 'MUTATED!'}")

    # run 2: same state + same seed -> bit-identical?
    mx.random.seed(42)
    a2 = np.array(model.generate_audio(state, text))
    same12 = bool((a1.shape == a2.shape) and np.array_equal(a1, a2))
    print(f"run1 vs run2 (same seed, fresh copy): bit-identical={same12} "
          f"shapes {a1.shape} {a2.shape}")

    # run 3: copy_state=False -> state must be MUTATED by generation
    mx.random.seed(42)
    model.generate_audio(state, text, copy_state=False)
    d3 = state_digest(state)
    print(f"state digest after copy_state=False run: {d3} "
          f"{'MUTATED (as expected)' if d3 != d0 else 'unchanged?!'}")

    # a fresh voice state + same seed reproduces run1 bit-for-bit
    state_fresh = model.get_state_for_audio_prompt(
        "/Volumes/T7/Temp/models/Microsoft Brian.wav")
    d_fresh = state_digest(state_fresh)
    mx.random.seed(42)
    a4 = np.array(model.generate_audio(state_fresh, text))
    same14 = bool((a1.shape == a4.shape) and np.array_equal(a1, a4))
    print(f"fresh voice state digest={d_fresh} (orig {d0}) equal={d_fresh == d0}; "
          f"run1 vs fresh-state run: bit-identical={same14}")


if __name__ == "__main__":
    main()
