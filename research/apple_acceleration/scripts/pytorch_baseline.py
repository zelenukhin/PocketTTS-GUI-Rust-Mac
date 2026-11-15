"""PyTorch baseline for Shtorm-PocketTTS-RU v2 fast/slow on M1 (CPU and MPS).

Usage:
  PYTHONPATH=third_party/pocket-tts ./venv-coreml/bin/python scripts/pytorch_baseline.py \
      --model /Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2/Shtorm_PocketTTS_RU_v2_fast \
      --device cpu --out wav/baseline_fast_cpu.wav
"""
import argparse
import json
import os
import resource
import sys
import time

import numpy as np
import soundfile as sf
import torch

MODELS_ROOT = "/Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2"
VOICE = "/Volumes/T7/Temp/models/Microsoft Brian.wav"
TEXT = ("Съешь же ещё этих мягких французских булок да выпей чаю. "
        "Синтез речи на MacBook Air M1 работает через PyTorch.")


def peak_rss_mb():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1048576.0  # macOS: bytes


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--device", default="cpu", choices=["cpu", "mps"])
    ap.add_argument("--out", required=True)
    ap.add_argument("--text", default=TEXT)
    ap.add_argument("--runs", type=int, default=2)
    ap.add_argument("--eos-threshold", type=float, default=None)
    args = ap.parse_args()

    from pocket_tts import TTSModel

    args.out = os.path.abspath(args.out)
    # pocket-tts resolves weights_path/tokenizer_path relative to CWD
    os.chdir(args.model)
    args.model = "."
    t0 = time.time()
    model = TTSModel.load_model(config=os.path.join(args.model, "config.yaml"))
    load_s = time.time() - t0
    dev = torch.device(args.device)
    model.to(dev)
    model.eval()

    state = model.get_state_for_audio_prompt(VOICE)
    print(f"load: {load_s:.1f}s, peak RSS {peak_rss_mb():.0f} MB")

    results = []
    for run in range(args.runs):
        torch.manual_seed(42)
        np.random.seed(42)
        t1 = time.time()
        audio = model.generate_audio(state, args.text)
        dt = time.time() - t1
        dur = audio.shape[-1] / model.sample_rate
        rtf = dt / dur
        results.append({"run": run, "gen_s": dt, "audio_s": dur, "rtf": rtf})
        print(f"run {run}: {dt:.2f}s for {dur:.2f}s audio, RTF {rtf:.3f}")
        if run == args.runs - 1:
            sf.write(args.out, audio.detach().cpu().numpy().T, model.sample_rate)

    summary = {
        "model": args.model, "device": args.device,
        "load_s": load_s, "peak_rss_mb": peak_rss_mb(),
        "sample_rate": model.sample_rate, "runs": results,
    }
    out_json = args.out.replace(".wav", ".json")
    with open(out_json, "w") as f:
        json.dump(summary, f, indent=2)
    print("wrote", args.out, "and", out_json)


if __name__ == "__main__":
    main()
