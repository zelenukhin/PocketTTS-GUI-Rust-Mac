"""Stage B2/B3: Shtorm-PocketTTS-RU v2 full synthesis through pocket-tts-mlx (MLX/Metal, FP32).

Also validates numeric parity of one flow_lm backbone call vs PyTorch (same
fixed inputs, no RNG) before synthesis.

Usage:
  PYTHONPATH=third_party/pocket-tts-mlx:third_party/pocket-tts \
  ./venv-mlx/bin/python scripts/mlx_synth.py \
      --model /Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2/Shtorm_PocketTTS_RU_v2_fast \
      --out wav/mlx_fast.wav
"""
import argparse
import json
import os
import resource
import time

import numpy as np


def peak_rss_mb():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1048576.0


VOICE = "/Volumes/T7/Temp/models/Microsoft Brian.wav"
TEXT = ("Съешь же ещё этих мягких французских булок да выпей чаю. "
        "Синтез речи на MacBook Air M1 работает через MLX.")


REF_SNIPPET = r"""
import numpy as np, torch
from pocket_tts import TTSModel
from pocket_tts.modules.stateful_module import init_states as t_init, increment_steps as t_inc
model = TTSModel.load_model(config="config.yaml")
tfl = model.flow_lm
te = torch.from_numpy(np.load("/tmp/mlx_par_te.npy"))
seq_t = torch.from_numpy(np.load("/tmp/mlx_par_seq.npy"))
with torch.no_grad():
    tstate = t_init(tfl, batch_size=1, sequence_length=64)
    tseq = torch.where(torch.isnan(seq_t), tfl.bos_emb, seq_t)
    tout1 = tfl.backbone(tfl.input_linear(tseq), te, tseq, model_state=tstate)
    t_inc(tfl, tstate, increment=tseq.shape[1] + te.shape[1])
    tnxt = seq_t[:, -1:]
    tout2 = tfl.backbone(fl_in := tfl.input_linear(tnxt), torch.zeros(1, 0, 1024), tnxt,
                         model_state=tstate)
np.save("/tmp/mlx_par_tout1.npy", tout1.numpy())
np.save("/tmp/mlx_par_tout2.npy", tout2.numpy())
print("ok")
"""


def parity_check(model, here):
    """One prefill + one step, identical inputs through MLX and PyTorch."""
    import mlx.core as mx
    import subprocess
    from pocket_tts_mlx.modules.stateful_module import init_states, increment_steps

    fl = model.flow_lm
    rng = np.random.RandomState(0)
    te_np = rng.randn(1, 7, 1024).astype(np.float32)
    seq_np = rng.randn(1, 5, 32).astype(np.float32)

    te = mx.array(te_np)
    seq = mx.array(seq_np)
    state = init_states(fl, batch_size=1, sequence_length=64)
    out1 = fl.backbone(fl.input_linear(seq), te, seq, model_state=state)
    increment_steps(fl, state, increment=seq.shape[1] + te.shape[1])
    nxt = mx.array(seq_np[:, -1:])
    out2 = fl.backbone(fl.input_linear(nxt), mx.zeros((1, 0, 1024)), nxt,
                       model_state=state)
    mx.eval(out1, out2)

    np.save("/tmp/mlx_par_te.npy", te_np)
    np.save("/tmp/mlx_par_seq.npy", seq_np)
    env = {**os.environ,
           "PYTHONPATH": os.path.join(here, "third_party", "pocket-tts")}
    ref = subprocess.run([os.path.join(here, "venv-coreml", "bin", "python"),
                          "-c", REF_SNIPPET], capture_output=True, text=True,
                         cwd=os.getcwd(), env=env)
    if ref.returncode != 0:
        print("reference subprocess failed:", ref.stderr[-400:])
        return None
    t1 = np.load("/tmp/mlx_par_tout1.npy")
    t2 = np.load("/tmp/mlx_par_tout2.npy")
    d1 = float(np.abs(np.array(out1) - t1).max())
    d2 = float(np.abs(np.array(out2) - t2).max())
    print(f"MLX vs PyTorch backbone: prefill max|diff| {d1:.3e}, step max|diff| {d2:.3e}")
    return d1, d2


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--text", default=TEXT)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--skip-parity", action="store_true")
    args = ap.parse_args()
    args.out = os.path.abspath(args.out)
    os.chdir(args.model)

    import mlx.core as mx
    from pocket_tts_mlx.models.tts_model import TTSModel
    import soundfile as sf

    t0 = time.time()
    model = TTSModel.load_model(config="config.yaml")
    load_s = time.time() - t0

    if not args.skip_parity:
        here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
        parity_check(model, here)

    state = model.get_state_for_audio_prompt(VOICE)
    print(f"load: {load_s:.1f}s, peak RSS {peak_rss_mb():.0f} MB")

    results = []
    for run in range(args.runs):
        mx.random.seed(42)
        t1 = time.time()
        audio = model.generate_audio(state, args.text)
        mx.eval(audio)  # MLX is lazy: force evaluation before stopping the timer
        dt = time.time() - t1
        audio_np = np.array(audio)
        dur = audio_np.shape[-1] / model.sample_rate
        rtf = dt / dur
        results.append({"run": run, "gen_s": dt, "audio_s": dur, "rtf": rtf})
        print(f"run {run}: {dt:.2f}s for {dur:.2f}s audio, RTF {rtf:.3f}")
        if run == args.runs - 1:
            a = audio_np.squeeze()
            sf.write(args.out, a / max(1.0, float(np.abs(a).max())) * 0.95,
                     model.sample_rate)
    med = sorted(r["rtf"] for r in results)[len(results)//2]
    summary = {"model": args.model, "load_s": load_s,
               "peak_rss_mb": peak_rss_mb(), "runs": results,
               "rtf_median": med, "sample_rate": model.sample_rate}
    with open(args.out.replace(".wav", ".json"), "w") as f:
        json.dump(summary, f, indent=2)
    print("median RTF", round(med, 3), "->", args.out)


if __name__ == "__main__":
    main()
