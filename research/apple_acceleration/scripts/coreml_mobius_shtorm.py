"""FluidInference mobius-style CoreML export for Shtorm-PocketTTS-RU v2 (FP32, macOS13).

Reuses the proven static-shape design from FluidInference/mobius
(feat/pocket-tts-flowlm-ane @ 210d6b6): cond_step fills a fixed-size KV cache
one conditioning token at a time; flowlm_step generates one latent frame per
call. All tensor shapes are STATIC, which sidesteps every dynamic-shape
conversion blocker we hit with the concat-cache design.

Differences vs mobius defaults, required by the experiment constraints:
  - compute_precision = FLOAT32 (they ship fp16);
  - minimum_deployment_target = macOS13 (they use iOS17);
  - max_seq_len = 512 (they use 200; Shtorm chunks can exceed 59 frames);
  - Shtorm `insert_bos_before_voice: true`: conditioning order is
    [bos_before_voice, voice, text] (they have no bos for English packs).

Phases (each cached, --phase selects):
  parity   — eager mobius wrappers vs reference fl.backbone (torch, FP32)
  export   — jit.trace + ct.convert to .mlpackage
  verify   — CoreML predict vs eager wrappers, several positions/steps
  bench    — latency of flowlm_step/cond_step predict (CPU_AND_GPU, CPU_ONLY)

Usage:
  PYTHONPATH=third_party/pocket-tts:third_party/mobius/models/tts/pocket_tts/coreml/convert_models/traceable \
  ./venv-coreml/bin/python scripts/coreml_mobius_shtorm.py --model .../Shtorm_PocketTTS_RU_v2_fast --phase all
"""
import argparse
import os
import sys
import time

import numpy as np
import torch
import coremltools as ct
import soundfile as sf

OUT_ROOT = None  # resolved in main() to an absolute path BEFORE chdir(model_dir)
MAX_SEQ_LEN = 256
VOICE = "/Volumes/T7/Temp/models/Microsoft Brian.wav"
TEXT = "Привет, это проверка численной точности портативного синтеза речи."

MOBIUS_TRACEABLE = os.path.join(
    "third_party", "mobius", "models", "tts", "pocket_tts", "coreml",
    "convert_models", "traceable")


def load_all(model_dir):
    from pocket_tts import TTSModel
    os.chdir(model_dir)
    model = TTSModel.load_model(config="config.yaml")
    model.eval()
    return model


def build_conditioning(model):
    """[bos_before_voice?, voice cond, text emb] and reference latents."""
    fl = model.flow_lm
    audio, sr = sf.read(VOICE, dtype="float32")
    a = torch.from_numpy(audio)
    if a.dim() == 1:
        a = a.unsqueeze(0)
    with torch.no_grad():
        return _build_cond_inner(model, fl, a)

def _build_cond_inner(model, fl, a):
    audio24 = a.unsqueeze(0)  # [1,1,T]; VOICE is 24kHz mono like mimi
    prompt = model._encode_audio(audio24.to(torch.float32))
    if fl.insert_bos_before_voice:
        prompt = torch.cat([fl.bos_before_voice, prompt], dim=1)
    tokens = fl.conditioner.prepare(TEXT)
    text_emb = fl.conditioner(tokens)
    return prompt, tokens, text_emb


def init_caches(num_layers, max_len, n_heads=16, head_dim=64):
    caches = [torch.full((2, 1, max_len, n_heads, head_dim), float("NaN"))
              for _ in range(num_layers)]
    positions = [torch.zeros(1) for _ in range(num_layers)]
    return caches, positions


def ref_prefill_and_steps(fl, prompt, tokens, text_emb, n_steps=3, seed=42):
    """Drive the reference backbone exactly like generate_audio_stream does:
    voice prefill -> text prefill -> per-frame steps (first frame = NaN BOS)."""
    from pocket_tts.modules.stateful_module import init_states, increment_steps
    g = torch.Generator().manual_seed(seed)
    empty_seq = torch.empty(1, 0, fl.ldim)
    state = init_states(fl, batch_size=1, sequence_length=MAX_SEQ_LEN)
    outs = []
    with torch.no_grad():
        # voice prefill (text_embeddings slot carries the voice prompt)
        fl.backbone(torch.empty(1, 0, fl.dim), prompt, empty_seq, model_state=state)
        increment_steps(fl, state, increment=prompt.shape[1])
        # text prefill
        fl.backbone(torch.empty(1, 0, fl.dim), text_emb, empty_seq, model_state=state)
        increment_steps(fl, state, increment=text_emb.shape[1])
        # generation steps; first frame NaN(BOS), then random latents
        frames = [torch.full((1, 1, fl.ldim), float("nan"))]
        for _ in range(n_steps - 1):
            frames.append(torch.randn(1, 1, fl.ldim, generator=g))
        for f in frames:
            f_bos = torch.where(torch.isnan(f), fl.bos_emb, f)
            out = fl.backbone(fl.input_linear(f_bos), torch.empty(1, 0, fl.dim),
                              f_bos, model_state=state)
            outs.append((out, fl.out_eos(out[:, -1])))
            increment_steps(fl, state, increment=1)
    return outs, frames


def mobius_path(fl, prompt, text_emb, frames, num_layers):
    from traceable_cond_step import TraceableCondStep  # local copy: exact tanh gelu
    from traceable_flowlm_step import TraceableFlowLMStep
    cond = TraceableCondStep.from_flowlm(fl, max_seq_len=MAX_SEQ_LEN).eval()
    step = TraceableFlowLMStep.from_flowlm(fl, max_seq_len=MAX_SEQ_LEN).eval()
    caches, positions = init_caches(num_layers, MAX_SEQ_LEN)
    with torch.no_grad():
        for t in range(prompt.shape[1]):
            args = tuple(x for pair in zip(caches, positions) for x in pair)
            res = cond(prompt[:, t:t+1], *args)
            caches, positions = list(res[0::2]), list(res[1::2])
        for t in range(text_emb.shape[1]):
            args = tuple(x for pair in zip(caches, positions) for x in pair)
            res = cond(text_emb[:, t:t+1], *args)
            caches, positions = list(res[0::2]), list(res[1::2])
        outs = []
        for f in frames:
            args = tuple(x for pair in zip(caches, positions) for x in pair)
            res = step(f, fl.bos_emb.detach(), *args)
            outs.append((res[0], res[1]))
            new_tail = res[2:]
            caches, positions = list(new_tail[0::2]), list(new_tail[1::2])
    return outs, cond, step, caches, positions


def phase_parity(model, fl):
    prompt, tokens, text_emb = build_conditioning(model)
    ref_outs, frames = ref_prefill_and_steps(fl, prompt, tokens, text_emb, n_steps=4)
    mob_outs, cond, step, caches, positions = mobius_path(
        fl, prompt, text_emb, frames, len(fl.transformer.layers))
    for i, ((r, re), (m, me)) in enumerate(zip(ref_outs, mob_outs)):
        print(f"step {i}: hidden max|diff| {float((r - m).abs().max()):.3e}  "
              f"eos |diff| {float((re - me).abs().max()):.3e}")
    return cond, step, prompt, text_emb, frames



def split_outputs(pred, L):
    """Named outputs (set at conversion); fallback: classify by shape."""
    if f"new_cache0" in pred and f"new_position{L-1}" in pred:
        caches = [pred[f"new_cache{i}"] for i in range(L)]
        positions = [pred[f"new_position{i}"] for i in range(L)]
        hidden = pred.get("hidden")
        eos = pred.get("eos_logit")
        return caches, positions, hidden, eos
    caches, positions, hidden, eos = [], [], None, None
    for name, arr in pred.items():
        sh = tuple(arr.shape)
        if len(sh) == 5:
            caches.append(arr)
        elif sh == (1,):
            positions.append(arr)
        elif sh == (1, 1, 1024):
            hidden = arr
        elif len(sh) == 3:
            eos = arr
    return caches, positions, hidden, eos

def ct_spec(name, shape, dtype=np.float32):
    return ct.TensorType(name=name, shape=shape, dtype=dtype)


def trace_friendly_args(L, max_len, trace_pos=100):
    """FluidInference recipe: trace with a partially filled cache at a mid
    position. Tracing with an all-NaN cache at position 0 collapses the
    attention mask to one position and mis-leads coremltools' const folding
    (reshape type-inference failure downstream)."""
    caches, positions = [], []
    for _ in range(L):
        c = torch.zeros(2, 1, max_len, 16, 64)
        c[:, :, :trace_pos] = torch.randn(2, 1, trace_pos, 16, 64)
        caches.append(c)
        positions.append(torch.tensor([float(trace_pos)]))
    return caches, positions


def phase_export(fl, cond, step, out_dir, tag):
    os.makedirs(out_dir, exist_ok=True)
    L = len(fl.transformer.layers)
    models = {}
    # cond_step
    caches, positions = trace_friendly_args(L, MAX_SEQ_LEN)
    args = tuple(x for pair in zip(caches, positions) for x in pair)
    with torch.no_grad():
        traced = torch.jit.trace(cond, (torch.randn(1, 1, 1024), *args))
    # ORDER MUST MATCH the traced signature: interleaved (cache0, position0, ...)
    inputs = [ct_spec("conditioning", (1, 1, 1024))]
    for i in range(L):
        inputs.append(ct_spec(f"cache{i}", (2, 1, MAX_SEQ_LEN, 16, 64)))
        inputs.append(ct_spec(f"position{i}", (1,)))
    outputs = []
    for i in range(L):
        outputs.append(ct.TensorType(name=f"new_cache{i}", dtype=np.float32))
        outputs.append(ct.TensorType(name=f"new_position{i}", dtype=np.float32))
    t0 = time.time()
    ml = ct.convert(traced, inputs=inputs, outputs=outputs, convert_to="mlprogram",
                    compute_precision=ct.precision.FLOAT32,
                    minimum_deployment_target=ct.target.macOS13)
    p = os.path.join(out_dir, f"{tag}_cond_step.mlpackage")
    ml.save(p)
    print(f"cond_step converted in {time.time()-t0:.1f}s -> {p}")
    models["cond"] = (ml, p)

    # flowlm_step
    with torch.no_grad():
        traced = torch.jit.trace(step, (torch.randn(1, 1, 32), torch.randn(32), *args))
    # ORDER MUST MATCH the traced signature: interleaved (cache0, position0, ...)
    inputs = [ct_spec("sequence", (1, 1, 32)), ct_spec("bos_emb", (32,))]
    for i in range(L):
        inputs.append(ct_spec(f"cache{i}", (2, 1, MAX_SEQ_LEN, 16, 64)))
        inputs.append(ct_spec(f"position{i}", (1,)))
    outputs = [ct.TensorType(name="hidden", dtype=np.float32),
               ct.TensorType(name="eos_logit", dtype=np.float32)]
    for i in range(L):
        outputs.append(ct.TensorType(name=f"new_cache{i}", dtype=np.float32))
        outputs.append(ct.TensorType(name=f"new_position{i}", dtype=np.float32))
    t0 = time.time()
    ml = ct.convert(traced, inputs=inputs, outputs=outputs, convert_to="mlprogram",
                    compute_precision=ct.precision.FLOAT32,
                    minimum_deployment_target=ct.target.macOS13)
    p = os.path.join(out_dir, f"{tag}_flowlm_step.mlpackage")
    ml.save(p)
    print(f"flowlm_step converted in {time.time()-t0:.1f}s -> {p}")
    models["step"] = (ml, p)
    return models


def np_caches_positions(L):
    caches = [np.full((2, 1, MAX_SEQ_LEN, 16, 64), np.nan, dtype=np.float32)
              for _ in range(L)]
    positions = [np.zeros(1, dtype=np.float32) for _ in range(L)]
    return caches, positions


def phase_verify(ml_models, fl, cond, step, prompt, text_emb, frames, tag, n_steps=3):
    """Full CoreML-vs-eager verification: hidden, EOS, every KV cache and
    position, across prefill and several generation steps."""
    L = len(fl.transformer.layers)
    ml_cond = ml_models["cond"][0] or ct.models.MLModel(ml_models["cond"][1])
    ml_step = ml_models["step"][0] or ct.models.MLModel(ml_models["step"][1])

    def run_cond_coreml(tok_t, tc, tp):
        ins = {"conditioning": tok_t.numpy()}
        for i in range(L):
            ins[f"cache{i}"] = tc[i].numpy()
            ins[f"position{i}"] = tp[i].numpy()
        pred = ml_cond.predict(ins)
        pc, pp, _, _ = split_outputs(pred, L)
        return [torch.from_numpy(x) for x in pc], [torch.from_numpy(x) for x in pp]

    # eager wrappers as ground truth (already 5e-7 vs reference backbone)
    with torch.no_grad():
        ec, ep = init_caches(L, MAX_SEQ_LEN)
        tc, tp = init_caches(L, MAX_SEQ_LEN)
        seq_all = []
        for t in range(prompt.shape[1]):
            tok = prompt[:, t:t+1]
            ec, ep = run_cond_eager(cond, ec, ep, tok)
            tc, tp = run_cond_coreml(tok, tc, tp)
            seq_all.append(("cond_voice", t))
        for t in range(text_emb.shape[1]):
            tok = text_emb[:, t:t+1]
            ec, ep = run_cond_eager(cond, ec, ep, tok)
            tc, tp = run_cond_coreml(tok, tc, tp)
        # after prefill: strict NaN-aware comparison (raises on divergence)
        for i in range(L):
            d = assert_cache_close(f"prefill cache{i}", ec[i], tc[i])
            print(f"prefill cache{i}: max|diff| {d:.3e} (nan-aware, asserted)")
        for i in range(L):
            assert float(ep[i][0]) == float(tp[i][0]), (
                f"prefill position{i}: {float(ep[i][0])} vs {float(tp[i][0])}")
        print(f"prefill positions: exact match {[float(x) for x in tp]} (asserted)")

        # generation steps via flowlm_step (coreml vs eager)
        for si, f in enumerate(frames[:n_steps]):
            ins = {"sequence": f.numpy(), "bos_emb": fl.bos_emb.detach().numpy()}
            for i in range(L):
                ins[f"cache{i}"] = tc[i].numpy()
                ins[f"position{i}"] = tp[i].numpy()
            pred = ml_step.predict(ins)
            pc, pp, h, e = split_outputs(pred, L)
            args = tuple(x for pair in zip(ec, ep) for x in pair)
            res = step(f, fl.bos_emb.detach(), *args)
            # eager outputs: (x, is_eos, cache0, pos0, ...)
            eh = res[0].numpy(); ec = list(res[2::2]); ep = list(res[3::2])
            mae = float(np.abs(h - eh).mean()); mx = float(np.abs(h - eh).max())
            print(f"step {si}: hidden MAE {mae:.3e} max {mx:.3e} "
                  f"eos_coreml={float(e.flatten()[0]):.4f} eos_eager={float(res[1].flatten()[0]):.4f} "
                  f"nan={int(np.isnan(h).sum())}")
            tc, tp = [torch.from_numpy(x) for x in pc], [torch.from_numpy(x) for x in pp]
            for i in range(L):
                d = assert_cache_close(f"step {si} cache{i}", ec[i], tc[i])
            for i in range(L):
                assert float(ep[i][0]) == float(tp[i][0]), (
                    f"step {si} position{i} mismatch")
            assert np.isfinite(h).all(), f"step {si}: NaN/Inf in hidden"
            assert float(np.abs(h - eh).max()) < 5e-3, (
                f"step {si}: hidden max|diff| {float(np.abs(h - eh).max()):.3e} > 5e-3")
            print(f"  step {si}: caches asserted (max {d:.1e}), positions exact")



def assert_cache_close(name, a, b, atol=1e-3, rtol=1e-3):
    """NaN-aware strict comparison: NaN masks must match EXACTLY, finite
    values must satisfy allclose, otherwise raise AssertionError."""
    a, b = torch.as_tensor(a), torch.as_tensor(b)
    assert a.shape == b.shape, f"{name}: shape {a.shape} vs {b.shape}"
    nan_a, nan_b = torch.isnan(a), torch.isnan(b)
    assert bool((nan_a == nan_b).all()), (
        f"{name}: NaN pattern mismatch at "
        f"{int((nan_a != nan_b).sum())} positions")
    fa, fb = a[~nan_a], b[~nan_b]
    ok = torch.allclose(fa, fb, atol=atol, rtol=rtol)
    if not ok:
        d = (fa - fb).abs()
        raise AssertionError(f"{name}: finite values differ: max {float(d.max()):.3e} "
                             f"mean {float(d.mean()):.3e} over {fa.numel()} elems")
    return float((fa - fb).abs().max())


def run_cond_eager(cond, ec, ep, tok):
    args = tuple(x for pair in zip(ec, ep) for x in pair)
    res = cond(tok, *args)
    return list(res[0::2]), list(res[1::2])


def phase_bench(ml_models, prompt, tag):
    import coremltools.models.utils as ctu
    L = 6
    results = {}
    for unit_name, unit in [("cpu_and_gpu", ct.ComputeUnit.CPU_AND_GPU),
                            ("cpu_only", ct.ComputeUnit.CPU_ONLY)]:
        try:
            cond_ml = ct.models.MLModel(ml_models["cond"][1], compute_units=unit)
            step_ml = ct.models.MLModel(ml_models["step"][1], compute_units=unit)
        except Exception as e:
            print(f"{unit_name}: load failed: {e}")
            continue
        # cond bench: feed 141 tokens from position 0 (cold caches)
        caches, positions = np_caches_positions(L)
        t0 = time.time()
        tc, tp = [], []
        first = None
        for t in range(prompt.shape[1]):
            ins = {"conditioning": prompt[:, t:t+1].numpy()}
            for i in range(L):
                ins[f"cache{i}"] = caches[i]
                ins[f"position{i}"] = positions[i]
            pred = cond_ml.predict(ins)
            if first is None:
                first = time.time() - t0
            pc, pp, _, _ = split_outputs(pred, L)
            caches, positions = list(pc), list(pp)
        cond_total = time.time() - t0

        # step bench: 100 steps from a filled cache
        ins = {"sequence": np.zeros((1, 1, 32), dtype=np.float32),
               "bos_emb": np.zeros(32, dtype=np.float32)}
        for i in range(L):
            ins[f"cache{i}"] = caches[i]
            ins[f"position{i}"] = positions[i]
        step_ml.predict(ins)  # warmup/compile
        n = 100
        t0 = time.time()
        for _ in range(n):
            step_ml.predict(ins)
        step_ms = (time.time() - t0) / n * 1000
        results[unit_name] = {"cond_first_s": first, "cond_total_s": cond_total,
                              "cond_ms_per_token": cond_total / prompt.shape[1] * 1000,
                              "flowlm_step_ms": step_ms}
        print(f"{unit_name}: cond {cond_total/prompt.shape[1]*1000:.2f} ms/token "
              f"(first {first*1000:.0f} ms), flowlm_step {step_ms:.2f} ms")
    return results


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--phase", default="all",
                    choices=["all", "parity", "export", "verify", "bench"])
    ap.add_argument("--tag", default=None)
    args = ap.parse_args()
    global OUT_ROOT
    OUT_ROOT = os.path.abspath(os.path.join("research", "apple_acceleration", "results", "coreml")) \
        if os.path.isdir(os.path.join("research", "apple_acceleration")) \
        else os.path.abspath("results/coreml")  # fallback
    tag = args.tag or os.path.basename(os.path.normpath(args.model)).replace("Shtorm_PocketTTS_RU_v2_", "shtorm_")
    out_dir = os.path.join(OUT_ROOT, tag)
    sys.path.insert(0, os.path.join("scripts", "traceable_shtorm"))  # patched copies (tanh gelu)

    model = load_all(args.model)
    fl = model.flow_lm
    L = len(fl.transformer.layers)
    print(f"model={tag} layers={L} max_seq_len={MAX_SEQ_LEN}")

    cond = step = None
    prompt = text_emb = frames = None
    ml_models = None
    if args.phase in ("all", "parity", "export", "verify"):
        cond, step, prompt, text_emb, frames = phase_parity(model, fl)
    elif args.phase == "bench":
        prompt, _tok, _te = build_conditioning(model)
    if args.phase in ("all", "export"):
        ml_models = phase_export(fl, cond, step, out_dir, tag)
    if ml_models is None:
        ml_models = {
            "cond": (None, os.path.join(out_dir, f"{tag}_cond_step.mlpackage")),
            "step": (None, os.path.join(out_dir, f"{tag}_flowlm_step.mlpackage")),
        }
    if args.phase in ("all", "verify"):
        phase_verify(ml_models, fl, cond, step, prompt, text_emb, frames, tag)
    if args.phase in ("all", "bench"):
        phase_bench(ml_models, prompt, tag)


if __name__ == "__main__":
    main()
