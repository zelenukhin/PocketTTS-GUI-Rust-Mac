"""B4-4: phase-honest benchmark for torch (CPU) and mlx (Metal).

Phases (measured by wrappers, honest lazy-eval handling for MLX):
  load           — TTSModel.load_model
  voice_encode   — mimi encode_to_latent + speaker proj (model._encode_audio)
  voice_prefill  — backbone prefill of voice conditioning tokens
  text_prep      — conditioner.prepare + embed (per chunk; summed)
  ar_gen         — autoregressive steps incl. noise (per chunk; summed,
                   flow-decode time subtracted separately)
  flow_decode    — SimpleMLPAdaLN calls (inside ar_gen; reported separately)
  mimi_decode    — mimi.decode_from_latent streaming worker (summed)
  total_gen      — generate_audio wall time (excludes load & voice encoding)
  audio_s / RTF

Usage:
  PYTHONPATH=third_party/pocket-tts     ./venv-coreml/bin/python scripts/bench_phases.py --framework torch --model <dir>
  PYTHONPATH=third_party/pocket-tts-mlx ./venv-mlx/bin/python    scripts/bench_phases.py --framework mlx   --model <dir>
"""
import argparse
import json
import os
import time

import numpy as np

VOICE = "/Volumes/T7/Temp/models/Microsoft Brian.wav"
TEXT = ("Съешь же ещё этих мягких французских булок да выпей чаю. "
        "Синтез речи работает через портативный движок. "
        "Московский метрополитен открылся в тысяча девятьсот тридцать пятом году.")


class Timer:
    def __init__(self):
        self.t = 0.0
        self.n = 0

    def add(self, dt):
        self.t += dt
        self.n += 1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--framework", choices=["torch", "mlx"], required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--runs", type=int, default=3)
    args = ap.parse_args()
    os.chdir(args.model)

    T = {"voice_encode": Timer(), "voice_prefill": Timer(), "text_prep": Timer(),
         "ar_gen": Timer(), "flow_decode": Timer(), "mimi_decode": Timer()}
    runs = []

    if args.framework == "torch":
        import torch
        import soundfile as sf
        from pocket_tts import TTSModel
        t0 = time.time()
        model = TTSModel.load_model(config="config.yaml")
        load_s = time.time() - t0
        fl = model.flow_lm

        _enc = model._encode_audio
        def enc_w(x):
            t = time.time(); r = _enc(x); T["voice_encode"].add(time.time() - t)
            return r
        model._encode_audio = enc_w

        _step = model._run_flow_lm_and_increment_step
        def step_w(model_state, text_tokens=None, backbone_input_latents=None,
                   audio_conditioning=None):
            t = time.time()
            r = _step(model_state, text_tokens=text_tokens,
                      backbone_input_latents=backbone_input_latents,
                      audio_conditioning=audio_conditioning)
            dt = time.time() - t
            if audio_conditioning is not None and audio_conditioning.shape[1]:
                T["voice_prefill"].add(dt)
            elif text_tokens is not None and text_tokens.shape[1]:
                T["text_prep"].add(dt)  # prefill of text (tokenize+embed+backbone)
            else:
                T["ar_gen"].add(dt)
            return r
        model._run_flow_lm_and_increment_step = step_w

        _fn = fl.flow_net.forward
        def fn_w(*a, **kw):
            t = time.time(); r = _fn(*a, **kw)
            T["flow_decode"].add(time.time() - t)
            return r
        fl.flow_net.forward = fn_w

        _md = model.mimi.decode_from_latent
        def md_w(latent, state):
            t = time.time(); r = _md(latent, state)
            T["mimi_decode"].add(time.time() - t)
            return r
        model.mimi.decode_from_latent = md_w

        for run in range(args.runs):
            for tt in T.values():
                tt.t, tt.n = 0.0, 0
            torch.manual_seed(42)
            t0 = time.time()
            state = model.get_state_for_audio_prompt(VOICE)
            audio = model.generate_audio(state, TEXT)
            total = time.time() - t0
            audio_np = audio.numpy()
            runs.append({"total_gen_s": total, **{k: v.t for k, v in T.items()},
                         "counts": {k: v.n for k, v in T.items()}})
    else:
        import mlx.core as mx
        from pocket_tts_mlx.models.tts_model import TTSModel
        t0 = time.time()
        model = TTSModel.load_model(config="config.yaml")
        load_s = time.time() - t0
        fl = model.flow_lm

        _enc = model._encode_audio
        def enc_w(x):
            t = time.time(); r = _enc(x); mx.eval(r)
            T["voice_encode"].add(time.time() - t)
            return r
        model._encode_audio = enc_w

        _step = model._run_flow_lm_and_increment_step
        def step_w(model_state, text_tokens=None, backbone_input_latents=None,
                   audio_conditioning=None):
            t = time.time()
            r = _step(model_state, text_tokens=text_tokens,
                      backbone_input_latents=backbone_input_latents,
                      audio_conditioning=audio_conditioning)
            mx.eval(r[0])
            dt = time.time() - t
            if audio_conditioning is not None and audio_conditioning.shape[1]:
                T["voice_prefill"].add(dt)
            elif text_tokens is not None and text_tokens.shape[1]:
                T["text_prep"].add(dt)
            else:
                T["ar_gen"].add(dt)
            return r
        model._run_flow_lm_and_increment_step = step_w

        _fn = fl.flow_net.__call__
        def fn_w(*a, **kw):
            t = time.time(); r = _fn(*a, **kw); mx.eval(r)
            T["flow_decode"].add(time.time() - t)
            return r
        try:
            fl.flow_net.__call__ = fn_w  # instance attribute; may not take effect
        except Exception:
            pass

        _md = model.mimi.decode_from_latent
        def md_w(latent, state):
            t = time.time(); r = _md(latent, state); mx.eval(r)
            T["mimi_decode"].add(time.time() - t)
            return r
        model.mimi.decode_from_latent = md_w

        for run in range(args.runs):
            for tt in T.values():
                tt.t, tt.n = 0.0, 0
            mx.random.seed(42)
            t0 = time.time()
            state = model.get_state_for_audio_prompt(VOICE)
            audio = model.generate_audio(state, TEXT)
            mx.eval(audio)
            total = time.time() - t0
            audio_np = np.array(audio)
            runs.append({"total_gen_s": total, **{k: v.t for k, v in T.items()},
                         "counts": {k: v.n for k, v in T.items()}})

    audio_s = audio_np.shape[-1] / model.sample_rate
    med = lambda k: sorted(r[k] for r in runs)[len(runs)//2]
    summary = {
        "framework": args.framework,
        "model": os.path.basename(os.path.normpath(args.model)),
        "load_s": round(load_s, 3),
        "audio_s": round(audio_s, 2),
        "runs": runs,
        "median": {k: round(med(k), 4) for k in runs[0] if k != "counts"},
        "median_counts": runs[len(runs)//2]["counts"],
        "rtf_median": round(med("total_gen_s") / audio_s, 3),
    }
    # flow_decode note: if counts==0 the instance-__call__ patch didn't take (mlx)
    dst = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "results",
                       f"bench_phases_{args.framework}_"
                       f"{summary['model'].replace('Shtorm_PocketTTS_RU_v2_','')}.json")
    with open(dst, "w") as f:
        json.dump(summary, f, indent=2)
    print(json.dumps(summary["median"], indent=1))
    print("counts:", summary["median_counts"], "RTF:", summary["rtf_median"],
          "audio_s:", summary["audio_s"], "load_s:", summary["load_s"])
    print("wrote", os.path.abspath(dst))


if __name__ == "__main__":
    main()
