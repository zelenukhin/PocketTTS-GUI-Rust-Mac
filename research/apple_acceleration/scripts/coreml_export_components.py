"""Stage A2 (1): export stateless components (text_conditioner, flow_net) to CoreML ML Program FP32.

Usage:
  PYTHONPATH=third_party/pocket-tts ./venv-coreml/bin/python scripts/coreml_export_components.py \
      --model /Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2/Shtorm_PocketTTS_RU_v2_fast
"""
import argparse
import json
import os
import time

import numpy as np
import torch
import coremltools as ct

OUT_DIR = "results/coreml"


class ConditionerWrap(torch.nn.Module):
    def __init__(self, conditioner):
        super().__init__()
        self.conditioner = conditioner

    def forward(self, tokens):  # [1, T] int32/int64
        return self.conditioner(tokens.long())


class FlowNetWrap(torch.nn.Module):
    """SimpleMLPAdaLN wrapper: (cond [1,D], t0, t1, x [N, ldim]) -> u [N, ldim].

    lsd flow uses two time conditions; times are scalar tensors [1].
    """

    def __init__(self, net, num_time_conds):
        super().__init__()
        self.net = net
        self.n = num_time_conds

    def forward(self, c, t0, t1, x):
        ts = (t0, t1) if self.n == 2 else ()
        return self.net(c, *ts, x)


def export(model, name, wrapper, example_inputs, out_dir, range_dim=None):
    wrapper.eval()
    traced = torch.jit.trace(wrapper, tuple(example_inputs.values()))
    t0 = time.time()
    mlmodel = ct.convert(
        traced,
        inputs=[ct.TensorType(name=k, shape=v.shape, dtype=np.float32 if v.dtype == torch.float32 else np.int32)
                for k, v in example_inputs.items()],
        convert_to="mlprogram",
        compute_precision=ct.precision.FLOAT32,
        minimum_deployment_target=ct.target.macOS13,
    )
    path = os.path.join(out_dir, f"{name}.mlpackage")
    mlmodel.save(path)
    print(f"{name}: converted+saved in {time.time()-t0:.1f}s -> {path}")
    return path, mlmodel


def compare(name, wrapper, example_inputs, mlmodel, out_dir):
    with torch.no_grad():
        ref = wrapper(*example_inputs.values())
    coreml_in = {k: v.numpy() for k, v in example_inputs.items()}
    pred = mlmodel.predict(coreml_in)
    out_key = list(pred.keys())[0]
    a, b = ref.numpy(), pred[out_key]
    mae = float(np.abs(a - b).mean()); mx = float(np.abs(a - b).max())
    print(f"{name}: MAE {mae:.3e} max {mx:.3e} shape {a.shape}")
    return {"name": name, "mae": mae, "max": mx}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    args = ap.parse_args()
    os.makedirs(OUT_DIR, exist_ok=True)

    from pocket_tts import TTSModel
    os.chdir(args.model)
    model = TTSModel.load_model(config="config.yaml")
    model.eval()

    fl = model.flow_lm
    cfg = json.load(open("config.yaml")) if False else None

    # --- text conditioner ---
    cond_w = ConditionerWrap(fl.conditioner)
    tokens = torch.randint(0, fl.conditioner.embed.num_embeddings - 1, (1, 12), dtype=torch.int32)
    # --- flow net ---
    n_time = fl.flow_net.num_time_conds
    flow_w = FlowNetWrap(fl.flow_net, n_time)
    cond = torch.randn(1, fl.dim)
    t0 = torch.tensor([0.4])
    t1 = torch.tensor([0.6])
    x = torch.randn(16, fl.ldim)

    report = []
    path, mlm = export(model, "text_conditioner", cond_w, {"tokens": tokens}, OUT_DIR)
    report.append(compare("text_conditioner", cond_w, {"tokens": tokens}, mlm, OUT_DIR))
    path, mlm = export(model, "flow_lm_flow", flow_w, {"c": cond, "t0": t0, "t1": t1, "x": x}, OUT_DIR)
    report.append(compare("flow_lm_flow", flow_w, {"c": cond, "t0": t0, "t1": t1, "x": x}, mlm, OUT_DIR))

    with open(os.path.join(OUT_DIR, "stateless_report.json"), "w") as f:
        json.dump(report, f, indent=2)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
