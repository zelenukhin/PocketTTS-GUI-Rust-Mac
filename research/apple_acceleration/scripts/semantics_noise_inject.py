"""B4-3 (decisive): inject the SAME noise bank into both frameworks.

If the flow_lm math is equivalent (parity ~1e-6), identical noise sequences
must produce identical latent trajectories, identical EOS timing and identical
frame counts. Any remaining divergence is a real semantic difference.

Usage:
  PYTHONPATH=third_party/pocket-tts     ./venv-coreml/bin/python scripts/semantics_noise_inject.py --framework torch --model <dir> --text-file results/texts.json
  PYTHONPATH=third_party/pocket-tts-mlx ./venv-mlx/bin/python    scripts/semantics_noise_inject.py --framework mlx   --model <dir> --text-file results/texts.json
"""
import argparse
import json
import os

import numpy as np

BANK_PATH = "/tmp/shtorm_noise_bank.npy"
N_STEPS = 4096


def make_bank():
    rng = np.random.RandomState(2024)
    bank = rng.standard_normal((N_STEPS, 1, 32)).astype(np.float32)
    np.save(BANK_PATH, bank)
    return bank


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--framework", choices=["torch", "mlx"], required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--text-file", required=True)
    args = ap.parse_args()
    args.text_file = os.path.abspath(args.text_file)
    os.chdir(args.model)

    bank = make_bank()  # deterministic, same in both processes
    pos = {"i": 0}

    texts = json.load(open(args.text_file))

    if args.framework == "torch":
        import torch
        from pocket_tts import TTSModel
        from pocket_tts.models import flow_lm as torch_flow_lm

        model = TTSModel.load_model(config="config.yaml")

        # pocket-tts fills noise via torch.nn.init.normal_(noise, 0, std)
        _orig_normal = torch.nn.init.normal_

        def patched_normal_(tensor, mean=0.0, std=1.0):
            chunk = bank[pos["i"] % N_STEPS]
            pos["i"] += 1
            tensor.copy_(torch.from_numpy(chunk * std).view(tensor.shape))

        torch.nn.init.normal_ = patched_normal_
    else:
        import mlx.core as mx
        from pocket_tts_mlx.models import flow_lm as mlx_flow_lm_mod
        from pocket_tts_mlx.models.tts_model import TTSModel

        model = TTSModel.load_model(config="config.yaml")

        _orig_normal = mx.random.normal

        def patched_normal(shape, *a, **kw):
            chunk = bank[pos["i"] % N_STEPS]
            pos["i"] += 1
            return mx.array(chunk.reshape(shape))

        mx.random.normal = patched_normal

    calls = []
    orig = model._run_flow_lm_and_increment_step

    def wrapped(model_state, text_tokens=None, backbone_input_latents=None,
                audio_conditioning=None):
        n_text = 0 if text_tokens is None else int(text_tokens.shape[1])
        n_lat = 0 if backbone_input_latents is None else int(backbone_input_latents.shape[1])
        out = orig(model_state, text_tokens=text_tokens,
                   backbone_input_latents=backbone_input_latents,
                   audio_conditioning=audio_conditioning)
        calls.append({"text": n_text, "lat": n_lat})
        return out

    model._run_flow_lm_and_increment_step = wrapped

    out = {}
    for name, text in texts.items():
        calls.clear(); pos["i"] = 0
        if args.framework == "torch":
            torch.manual_seed(0)
        else:
            import mlx.core as mx
            mx.random.seed(0)
        state = model.get_state_for_audio_prompt(
            "/Volumes/T7/Temp/models/Microsoft Brian.wav")
        audio = model.generate_audio(state, text)
        if args.framework == "mlx":
            mx.eval(audio)
            audio_np = np.array(audio)
        else:
            audio_np = audio.numpy()
        bursts, cur = [], None
        for c in calls:
            if c["text"]:
                if cur is not None:
                    bursts.append(cur)
                cur = {"text": c["text"], "frames": 0}
            elif cur is not None:
                cur["frames"] += c["lat"]
        if cur is not None:
            bursts.append(cur)
        audio_path = f"/tmp/sem_noise_{args.framework}_{name}.wav"
        import soundfile as sf
        a = audio_np.squeeze()
        sf.write(audio_path, a / max(1.0, float(np.abs(a).max())) * 0.95,
                 model.sample_rate)
        out[name] = {"bursts": bursts,
                     "frames_total": sum(c["lat"] for c in calls),
                     "audio_s": round(float(audio_np.shape[-1] / model.sample_rate), 3),
                     "wav": audio_path}
        print(f"{args.framework}/{name}: {out[name]['audio_s']}s frames={out[name]['frames_total']} "
              f"bursts={[(b['text'], b['frames']) for b in bursts]}")

    dst = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "results",
                       f"noise_inject_{args.framework}.json")
    with open(dst, "w") as f:
        json.dump(out, f, indent=2, ensure_ascii=False)
    print("wrote", os.path.abspath(dst))


if __name__ == "__main__":
    main()
