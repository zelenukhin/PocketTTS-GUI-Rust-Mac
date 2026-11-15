"""Full CoreML FP32 synthesis prototype for Shtorm-PocketTTS-RU v2 (macOS13).

Pipeline: SentencePiece/numpy conditioning -> cond_step.mlpackage prefill ->
flowlm_step.mlpackage autoregressive frames (EOS from runtime.json) -> LSD flow
decode (PyTorch eager, 1 step by default) -> Mimi decode (PyTorch eager).
CoreML runs the two heavy graphs; small heads stay eager for the prototype.

Usage:
  PYTHONPATH=third_party/pocket-tts ./venv-coreml/bin/python scripts/coreml_full_synth.py \
      --model /Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2/Shtorm_PocketTTS_RU_v2_fast \
      --out wav/coreml_fast.wav
"""
import argparse
import json
import os
import resource
import time

import numpy as np
import torch
import coremltools as ct
import soundfile as sf

MAX_SEQ_LEN = 256
L = 6
VOICE = "/Volumes/T7/Temp/models/Microsoft Brian.wav"
TEXT = "Съешь же ещё этих мягких французских булок, да выпей чаю."


def peak_rss_mb():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1048576.0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--max-frames", type=int, default=200)
    ap.add_argument("--compute", default="cpu_and_gpu",
                    choices=["cpu_and_gpu", "cpu_only"])
    args = ap.parse_args()
    args.out = os.path.abspath(args.out)

    pkg_dir = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                           "results", "coreml")
    from pocket_tts import TTSModel
    os.chdir(args.model)
    model = TTSModel.load_model(config="config.yaml")
    model.eval()
    fl = model.flow_lm
    rt = json.load(open("runtime.json"))
    eos_threshold = rt.get("eos_threshold", -4.0)
    frames_after_eos = rt.get("frames_after_eos", 0)
    print(f"eos_threshold={eos_threshold} frames_after_eos={frames_after_eos}")

    unit = {"cpu_and_gpu": ct.ComputeUnit.CPU_AND_GPU,
            "cpu_only": ct.ComputeUnit.CPU_ONLY}[args.compute]
    tag = "shtorm_fast_flowlm_step"
    cond_pkg = os.path.join(pkg_dir, "shtorm_fast", "shtorm_fast_cond_step.mlpackage")
    step_pkg = os.path.join(pkg_dir, "shtorm_fast", os.path.basename(args.model).replace(
        "Shtorm_PocketTTS_RU_v2_", "shtorm_") + "_flowlm_step.mlpackage")
    ml_cond = ct.models.MLModel(cond_pkg, compute_units=unit)
    ml_step = ct.models.MLModel(step_pkg, compute_units=unit)

    # conditioning
    audio, sr = sf.read(VOICE, dtype="float32")
    a = torch.from_numpy(audio)
    if a.dim() == 1:
        a = a.unsqueeze(0)
    with torch.no_grad():
        prompt = model._encode_audio(a.unsqueeze(0))
        if fl.insert_bos_before_voice:
            prompt = torch.cat([fl.bos_before_voice, prompt], dim=1)
        tokens = fl.conditioner.prepare(TEXT)
        text_emb = fl.conditioner(tokens)
    print(f"cond tokens: voice {prompt.shape[1]} + text {text_emb.shape[1]}")

    caches = [np.full((2, 1, MAX_SEQ_LEN, 16, 64), np.nan, dtype=np.float32) for _ in range(L)]
    positions = [np.zeros(1, dtype=np.float32) for _ in range(L)]

    t0 = time.time()
    for t in range(prompt.shape[1]):
        ins = {"conditioning": prompt[:, t:t+1].numpy()}
        for i in range(L):
            ins[f"cache{i}"] = caches[i]
            ins[f"position{i}"] = positions[i]
        pred = ml_cond.predict(ins)
        for i in range(L):
            caches[i] = pred[f"new_cache{i}"]
            positions[i] = pred[f"new_position{i}"]
    for t in range(text_emb.shape[1]):
        ins = {"conditioning": text_emb[:, t:t+1].numpy()}
        for i in range(L):
            ins[f"cache{i}"] = caches[i]
            ins[f"position{i}"] = positions[i]
        pred = ml_cond.predict(ins)
        for i in range(L):
            caches[i] = pred[f"new_cache{i}"]
            positions[i] = pred[f"new_position{i}"]
    prefill_s = time.time() - t0
    print(f"prefill: {prefill_s:.2f}s ({(prompt.shape[1]+text_emb.shape[1])} tokens)")

    # generation loop
    from functools import partial
    torch.manual_seed(42)
    np.random.seed(42)
    g = torch.Generator().manual_seed(42)
    temp = 0.3
    eos_step = None
    latents = []
    t1 = time.time()
    first_audio_mark = None
    frame = np.full((1, 1, fl.ldim), np.nan, dtype=np.float32)
    bos = fl.bos_emb.detach().numpy()
    for step_i in range(args.max_frames):
        ins = {"sequence": frame, "bos_emb": bos}
        for i in range(L):
            ins[f"cache{i}"] = caches[i]
            ins[f"position{i}"] = positions[i]
        pred = ml_step.predict(ins)
        hidden = torch.from_numpy(pred["hidden"]).reshape(1, -1)  # [1,1024]
        eos = float(pred["eos_logit"].flatten()[0]) > eos_threshold
        for i in range(L):
            caches[i] = pred[f"new_cache{i}"]
            positions[i] = pred[f"new_position{i}"]
        # flow decode (1 LSD step default)
        with torch.no_grad():
            noise = torch.empty(1, fl.ldim)
            noise.normal_(0.0, temp ** 0.5, generator=g)
            v = partial(fl.flow_net, hidden)
            s = torch.zeros(1, 1)
            t = torch.ones(1, 1)
            latent = (noise + v(s, t, noise)).reshape(1, fl.ldim)  # lsd_decode num_steps=1
        if first_audio_mark is None:
            first_audio_mark = time.time() - t1
        latents.append(latent)
        if eos and eos_step is None:
            eos_step = step_i
        if eos_step is not None and step_i >= eos_step + frames_after_eos:
            break
        frame = latent.numpy().reshape(1, 1, fl.ldim).astype(np.float32)
    gen_s = time.time() - t1
    print(f"generated {len(latents)} frames in {gen_s:.2f}s "
          f"(eos at {eos_step}, first frame {first_audio_mark:.2f}s)")

    # mimi decode (offline, full sequence)
    from pocket_tts.modules.stateful_module import init_states
    all_lat = torch.cat(latents, dim=0).unsqueeze(0)  # [1,T,ldim]
    t2 = time.time()
    with torch.no_grad():
        mimi_state = init_states(model.mimi, batch_size=1, sequence_length=all_lat.shape[1] * 16 + 64)
        audio_out = model.mimi.decode_from_latent(all_lat, mimi_state)
    dec_s = time.time() - t2
    total = prefill_s + gen_s + dec_s
    dur = audio_out.shape[-1] / model.sample_rate
    sf.write(args.out, audio_out.detach().cpu().numpy().squeeze(), model.sample_rate)
    print(f"mimi decode {dec_s:.2f}s; total {total:.2f}s for {dur:.2f}s audio, "
          f"RTF {total/dur:.3f}, peak RSS {peak_rss_mb():.0f} MB -> {args.out}")
    with open(args.out.replace(".wav", ".json"), "w") as f:
        json.dump({"prefill_s": prefill_s, "gen_s": gen_s, "decode_s": dec_s,
                   "frames": len(latents), "eos_step": eos_step,
                   "audio_s": dur, "rtf": total / dur, "compute": args.compute,
                   "peak_rss_mb": peak_rss_mb()}, f, indent=2)


if __name__ == "__main__":
    main()
