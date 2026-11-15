"""Stage A2 (2): export FlowLM main backbone step to CoreML MLProgram FP32 (macOS13).

Functional wrapper: caches are explicit inputs/outputs; cache grows by concat
(no capacity, no in-place writes). Query step S=1 (no mask needed: query attends
to full history). Weights are shared with the original modules.

Usage:
  PYTHONPATH=third_party/pocket-tts ./venv-coreml/bin/python scripts/coreml_flow_main.py \
      --model /Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2/Shtorm_PocketTTS_RU_v2_fast
"""
import argparse
import math
import os
import time

import numpy as np
import torch
import torch.nn.functional as F
from torch import nn
import coremltools as ct

OUT_DIR = "results/coreml"

import math as _math
def _apply_rope_ct(q, k, offset, max_period, half):
    """Converter-friendly apply_rope; half = D//2 baked as a constant."""
    ds = torch.arange(half, dtype=torch.float32)
    scale = -_math.log(max_period) * 2.0 / float(2 * half)
    freqs = torch.exp(ds * scale)
    ts = torch.arange(q.shape[1], dtype=torch.float32) + offset  # broadcast [1]
    ts = ts.unsqueeze(-1).unsqueeze(-1)
    q5 = q.unflatten(-1, (half, 2))
    k5 = k.unflatten(-1, (half, 2))
    qr, qi = q5[..., 0], q5[..., 1]
    kr, ki = k5[..., 0], k5[..., 1]
    rotr, roti = torch.cos(freqs * ts), torch.sin(freqs * ts)
    qo = torch.stack([qr * rotr - qi * roti, qr * roti + qi * rotr], dim=-1).flatten(-2)
    ko = torch.stack([kr * rotr - ki * roti, kr * roti + ki * rotr], dim=-1).flatten(-2)
    return qo, ko


def _patch_rope(module):
    for sub in module.modules():
        if type(sub).__name__ == "RotaryEmbedding":
            sub.forward = lambda q, k, offset, _s=sub: _apply_rope_ct(q, k, offset, _s.max_period, _s.max_period and 32)




class FlowLMMainStep(nn.Module):
    """One generation step: (sequence[1,S,ldim] with S dynamic, text_emb[1,T,dim],
    k_cache[L,1,H,Cap,D], v_cache[...], offset scalar fp32) -> (hidden[1,S,dim], eos_logit,
    k_cache_out, v_cache_out, offset_out).

    Implements the same math as FlowLMModel.backbone + attention forward, but
    functional: cache = concat(old, new); attention with explicit softmax.
    Causal mask: only when the query block extends the history do we need it —
    for S=1 generation steps all keys are visible (no mask); for prefill S>1 we
    pass a static-shaped causal mask built here (queries are the tail of cache).
    """

    def __init__(self, flow_lm):
        super().__init__()
        self.fl = flow_lm
        self.L = len(flow_lm.transformer.layers)

    def forward(self, sequence, text_emb, k_cache, v_cache, offset):
        fl = self.fl
        # NaN latents mark BOS positions
        sequence = torch.where(torch.isnan(sequence), fl.bos_emb, sequence)
        x = fl.input_linear(sequence)
        x = torch.cat([text_emb, x], dim=1)
        S = x.shape[1]
        ks_out = []
        vs_out = []
        for i, layer in enumerate(fl.transformer.layers):
            attn = layer.self_attn
            x_in = x
            h = layer.norm1(x)
            projected = attn.in_proj(h)  # [1,S,attn_dim + 2*kv]
            b, t, _ = projected.shape
            d = attn.dim_per_head
            q = projected[..., : attn.attn_dim].unflatten(-1, (attn.num_heads, d))
            kv = projected[..., attn.attn_dim :].unflatten(-1, (2, attn.num_kv_heads, d))
            k, v = torch.unbind(kv, dim=2)
            q, k = attn.rope(q, k, offset=offset)
            # [1,H,T,D]
            k_t = k.permute(0, 2, 1, 3)
            v_t = v.permute(0, 2, 1, 3)
            kc = torch.cat([k_cache[i], k_t], dim=2)
            vc = torch.cat([v_cache[i], v_t], dim=2)
            ks_out.append(kc)
            vs_out.append(vc)
            if attn.num_kv_heads != attn.num_heads:
                kc = kc.repeat_interleave(attn.num_heads // attn.num_kv_heads, dim=1)
                vc = vc.repeat_interleave(attn.num_heads // attn.num_kv_heads, dim=1)
            qh = q.transpose(1, 2)  # [1,H,S,D]
            scores = torch.matmul(qh, kc.transpose(-1, -2)) * (1.0 / math.sqrt(d))
            # queries are the last S rows of the full causal history
            T_total = kc.shape[2]
            pos_q = offset.view(1, 1) + torch.arange(t, dtype=torch.float32).view(1, -1)
            pos_k = torch.arange(T_total, dtype=torch.float32).view(1, -1)
            mask = (pos_k[:, None, :] >= 0) & ((pos_q[:, :, None] - pos_k[:, None, :]) >= 0)
            scores = scores + torch.where(mask[:, None], 0.0, float("-inf"))
            a = torch.softmax(scores, dim=-1)
            o = torch.matmul(a, vc)  # [1,H,S,D]
            o = o.transpose(1, 2).flatten(-2)
            o = attn.out_proj(o)
            x = x_in + o  # layer_scale None -> Identity
            # FF block
            x_in2 = x
            h2 = layer.norm2(x)
            upd = layer.linear2(F.gelu(layer.linear1(h2), approximate="tanh"))
            x = x_in2 + upd
        out = fl.out_norm(x)
        if fl.z_proj is not None:
            out = fl.z_proj(out)
        # keep only the latent-part outputs (drop text prefix)
        out = out[:, out.shape[1] - sequence.shape[1] :]
        eos = fl.out_eos(out[:, -1])
        new_offset = offset + x.shape[1]  # all tokens (text prefix included) advance the cache
        k_out = torch.stack(ks_out, dim=0)
        v_out = torch.stack(vs_out, dim=0)
        return out, eos, k_out, v_out, new_offset


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    ap.add_argument("--skip-export", action="store_true")
    args = ap.parse_args()
    os.makedirs(OUT_DIR, exist_ok=True)

    from pocket_tts import TTSModel
    os.chdir(args.model)
    model = TTSModel.load_model(config="config.yaml")
    model.eval()
    fl = model.flow_lm

    _patch_rope(fl)
    wrap = FlowLMMainStep(fl).eval()

    # reference modules for parity check
    from pocket_tts.modules.stateful_module import init_states

    # --- build example inputs from real data path ---
    import soundfile as sf
    audio, sr = sf.read("/Volumes/T7/Temp/models/Microsoft Brian.wav", dtype="float32")
    a = torch.from_numpy(audio)
    if a.dim() == 1:
        a = a.unsqueeze(0)          # mono -> [1,T]
    elif a.shape[1] == 1:
        pass                         # already [1,T]
    else:
        a = a.T                      # [T,C] -> [C,T]
    audio = a.unsqueeze(0)  # [1,C,T]
    latents = model.mimi.encode_to_latent(audio)  # [1,Tm,C]
    text = "Привет, это проверка численной точности."
    tokens = fl.conditioner.prepare(text)  # already [1,T]
    text_emb = fl.conditioner(tokens)

    L = len(fl.transformer.layers)
    attn0 = fl.transformer.layers[0].self_attn
    H, D = attn0.num_kv_heads, attn0.dim_per_head
    Tm = latents.shape[1]

    # run reference backbone prefill with real state
    state = init_states(fl, batch_size=1, sequence_length=Tm + tokens.shape[1] + 64)
    seq = latents.clone()
    # mark first latent as BOS (NaN) like generation does
    seq[:, 0] = float("nan")
    seq_bos = torch.where(torch.isnan(seq), fl.bos_emb, seq)  # forward() does this before input_linear
    with torch.no_grad():
        ref_out = fl.backbone(fl.input_linear(seq_bos), text_emb, seq_bos, model_state=state)
        ref_eos = fl.out_eos(ref_out[:, -1])

    # functional wrapper: caches start empty
    k_cache = torch.zeros(L, 1, H, 0, D)
    v_cache = torch.zeros(L, 1, H, 0, D)
    offset = torch.zeros(1)
    with torch.no_grad():
        out, eos, k_out, v_out, off_out = wrap(seq, text_emb, k_cache, v_cache, offset)

    print("prefill parity: out max abs diff", float((out - ref_out).abs().max()),
          "eos diff", float((eos - ref_eos).abs().max()),
          "nan(ref/out):", int(torch.isnan(ref_out).sum()), int(torch.isnan(out).sum()))
    print("cache shapes", k_out.shape, "offset", float(off_out))

    # one generation step parity
    state2 = state  # advance offsets like the generation loop does after each call
    from pocket_tts.modules.stateful_module import increment_steps
    increment_steps(fl, state2, increment=135)
    nxt = latents[:, -1:].clone()
    nxt_bos = torch.where(torch.isnan(nxt), fl.bos_emb, nxt)
    with torch.no_grad():
        ref2 = fl.backbone(fl.input_linear(nxt_bos), torch.zeros(1, 0, fl.dim), nxt_bos, model_state=state2)
        ref2_eos = fl.out_eos(ref2[:, -1])
        out2, eos2, k2, v2, o2 = wrap(nxt, torch.zeros(1, 0, fl.dim), k_out, v_out, off_out)
    print("step parity: max abs diff", float((out2 - ref2).abs().max()),
          "eos diff", float((eos2 - ref2_eos).abs().max()))

    if args.skip_export:
        return

    # --- CoreML export with flexible cache length ---
    Cap = ct.RangeDim(1, 4096)
    Tdim = ct.RangeDim(1, 512)
    Sdim = ct.RangeDim(1, 512)
    t0 = time.time()
    with torch.no_grad():
        example = (seq, text_emb, k_cache, v_cache, offset)
        traced = torch.jit.trace(wrap, example)
    mlmodel = ct.convert(
        traced,
        inputs=[
            ct.TensorType(name="sequence", shape=(1, Sdim, fl.ldim), dtype=np.float32),
            ct.TensorType(name="text_emb", shape=(1, Tdim, fl.dim), dtype=np.float32),
            ct.TensorType(name="k_cache", shape=(L, 1, H, Cap, D), dtype=np.float32),
            ct.TensorType(name="v_cache", shape=(L, 1, H, Cap, D), dtype=np.float32),
            ct.TensorType(name="offset", shape=(1,), dtype=np.float32),
        ],
        convert_to="mlprogram",
        compute_precision=ct.precision.FLOAT32,
        minimum_deployment_target=ct.target.macOS13,
    )
    print(f"converted in {time.time()-t0:.1f}s")
    path = os.path.join(OUT_DIR, "flow_lm_main_step.mlpackage")
    mlmodel.save(path)
    print("saved", path)

    # numeric check vs CoreML
    for tag, (seq_, te_, kc, vc, off) in {
        "prefill": (seq, text_emb, k_cache, v_cache, offset),
        "step": (nxt, torch.zeros(1, 0, fl.dim), k_out, v_out, off_out),
    }.items():
        pred = mlmodel.predict({
            "sequence": seq_.numpy(), "text_emb": te_.numpy(),
            "k_cache": kc.numpy(), "v_cache": vc.numpy(), "offset": off.numpy()})
        with torch.no_grad():
            o_ref = wrap(seq_, te_, kc, vc, off)[0].numpy()
        var = [k for k in pred if "out" in k or "358" in k][0]
        got = pred[var]
        print(tag, "coreml vs torch: MAE", float(np.abs(got - o_ref).mean()),
              "max", float(np.abs(got - o_ref).max()))


if __name__ == "__main__":
    main()
