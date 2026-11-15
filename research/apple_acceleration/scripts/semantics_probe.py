"""B4-3: instrument one full generate_audio run and dump the SEMANTICS:
token ids, text preparation/chunking, conditioning length, per-call roles
(voice prefill / text prefill / generation step), frames per chunk, eos params,
sampling params, audio duration.

Framework-agnostic: --framework torch|mlx (run under the matching venv).

Usage:
  PYTHONPATH=third_party/pocket-tts     ./venv-coreml/bin/python scripts/semantics_probe.py --framework torch --model <fast-dir> --text-file texts.json
  PYTHONPATH=third_party/pocket-tts-mlx ./venv-mlx/bin/python    scripts/semantics_probe.py --framework mlx   --model <fast-dir> --text-file texts.json
"""
import argparse
import json
import os
import sys


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--framework", choices=["torch", "mlx"], required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--text-file", required=True)
    ap.add_argument("--eos-threshold", type=float, default=None,
                    help="explicitly override (default: framework defaults)")
    ap.add_argument("--frames-after-eos", type=int, default=None)
    ap.add_argument("--max-tokens", type=int, default=None)
    args = ap.parse_args()
    args.text_file = os.path.abspath(args.text_file)
    os.chdir(args.model)

    texts = json.load(open(args.text_file))
    report = {"framework": args.framework, "model": os.path.basename(os.getcwd()),
              "overrides": {k: v for k, v in
                            {"eos_threshold": args.eos_threshold,
                             "frames_after_eos": args.frames_after_eos,
                             "max_tokens": args.max_tokens}.items() if v is not None},
              "texts": {}}

    if args.framework == "torch":
        import torch
        from pocket_tts import TTSModel
        model = TTSModel.load_model(config="config.yaml")
        ar = torch
    else:
        import mlx.core as mx
        from pocket_tts_mlx.models.tts_model import TTSModel
        model = TTSModel.load_model(config="config.yaml")
        ar = mx

    # defaults actually in force
    report["params"] = {
        "temp": model.temp if hasattr(model, "temp") else None,
        "eos_threshold": args.eos_threshold if args.eos_threshold is not None
                         else getattr(model, "eos_threshold", None),
        "sampler_decode_steps": getattr(model, "sampler_decode_steps", None)
                                or getattr(model, "lsd_decode_steps", None),
        "noise_clamp": getattr(model, "noise_clamp", None),
    }

    fl = model.flow_lm
    # tokenizer ids
    for name, text in texts.items():
        toks = fl.conditioner.prepare(text)
        raw = getattr(toks, "tokens", toks)
        try:
            ids = [int(x) for x in raw.flatten().tolist()]
        except AttributeError:
            ids = [int(x) for x in list(raw)]
        report["texts"][name] = {"text": text, "token_ids": ids,
                                 "n_tokens": len(ids)}
    # dump tokenizer ids for cross-check
    print(json.dumps({"token_ids": {k: v["token_ids"] for k, v in report["texts"].items()}}))

    # instrument _run_flow_lm_and_increment_step
    calls = []
    orig = model._run_flow_lm_and_increment_step

    def wrapped(model_state, text_tokens=None, backbone_input_latents=None,
                audio_conditioning=None):
        n_text = 0 if text_tokens is None else int(text_tokens.shape[1])
        n_lat = 0 if backbone_input_latents is None else int(backbone_input_latents.shape[1])
        n_aud = 0 if audio_conditioning is None else int(audio_conditioning.shape[1])
        out = orig(model_state, text_tokens=text_tokens,
                   backbone_input_latents=backbone_input_latents,
                   audio_conditioning=audio_conditioning)
        calls.append({"text": n_text, "latents_in": n_lat, "audio_cond": n_aud})
        return out

    model._run_flow_lm_and_increment_step = wrapped

    # instrument chunking (framework-specific module)
    chunk_log = []
    if args.framework == "torch":
        import pocket_tts.models.text_chunking as tc
        for fname in ("chunk_text",):
            if hasattr(tc, fname):
                origf = getattr(tc, fname)
                def wrapf(text, *a, _o=origf, _n=fname, **kw):
                    res = _o(text, *a, **kw)
                    chunk_log.append({"fn": _n, "input": text, "output": [str(c) for c in res]})
                    return res
                setattr(tc, fname, wrapf)
    else:
        import pocket_tts_mlx.models.text_chunking as tc
        for fname in dir(tc):
            if "chunk" in fname.lower():
                origf = getattr(tc, fname)
                if not callable(origf):
                    continue
                def wrapf(*a, _o=origf, _n=fname, **kw):
                    res = _o(*a, **kw)
                    chunk_log.append({"fn": _n, "input": str(a[0])[:120] if a else "",
                                      "output": str(res)[:300]})
                    return res
                setattr(tc, fname, wrapf)

    for name, text in texts.items():
        calls.clear(); chunk_log.clear()
        if args.framework == "torch":
            import torch
            torch.manual_seed(42)
        else:
            import mlx.core as mx
            mx.random.seed(42)
        state = model.get_state_for_audio_prompt(
            "/Volumes/T7/Temp/models/Microsoft Brian.wav")
        kw = {}
        if args.frames_after_eos is not None:
            kw["frames_after_eos"] = args.frames_after_eos
        if args.max_tokens is not None:
            kw["max_tokens"] = args.max_tokens
        if args.eos_threshold is not None and args.framework == "torch":
            model.eos_threshold = args.eos_threshold
        if args.eos_threshold is not None and args.framework == "mlx":
            model.eos_threshold = args.eos_threshold
        audio = model.generate_audio(state, text, **kw)
        if args.framework == "mlx":
            import mlx.core as mx
            mx.eval(audio)
            import numpy as np
            audio_np = np.array(audio)
        else:
            audio_np = audio.numpy()
        dur = audio_np.shape[-1] / model.sample_rate
        gen_frames = sum(c["latents_in"] for c in calls)
        voice_prefill = next((c["audio_cond"] for c in calls if c["audio_cond"]), 0)
        text_prefills = [c["text"] for c in calls if c["text"]]
        entry = report["texts"][name]
        # full bursts: generation runs between prefills (no truncation)
        bursts, cur = [], None
        for c in calls:
            if c["text"] or c["audio_cond"]:
                if cur is not None:
                    bursts.append(cur)
                cur = {"text": c["text"], "audio_cond": c["audio_cond"],
                       "frames": 0, "steps": 0}
            elif cur is not None:
                cur["frames"] += c["latents_in"]
                cur["steps"] += 1 if c["latents_in"] else 0
        if cur is not None:
            bursts.append(cur)
        entry.update({
            "audio_s": round(float(dur), 2),
            "n_frames_total": gen_frames,
            "voice_cond_tokens": voice_prefill,
            "text_prefill_tokens_per_chunk": text_prefills,
            "n_calls": len(calls),
            "bursts": bursts,
            "chunks": chunk_log[:12],
        })
        print(f"{args.framework}/{name}: {dur:.2f}s, frames={gen_frames}, "
              f"voice={voice_prefill}, text_prefills={text_prefills}")

    out_path = os.path.join(os.path.dirname(os.path.abspath(__file__)),
                            "..", "results",
                            f"semantics_{args.framework}.json")
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w") as f:
        json.dump(report, f, indent=2, ensure_ascii=False)
    print("wrote", os.path.abspath(out_path))


if __name__ == "__main__":
    main()
