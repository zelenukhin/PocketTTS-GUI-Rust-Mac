# Минимальные репро блокеров конвертации coremltools 9.0 / torch 2.7.1 (macOS 13)
# Запуск: ./venv-coreml/bin/python scripts/coreml_min_repro.py
import torch, coremltools as ct

def try_convert(name, mod, example, spec):
    t = torch.jit.trace(mod.eval(), example)
    try:
        ct.convert(t, inputs=spec, convert_to="mlprogram",
                   compute_precision=ct.precision.FLOAT32,
                   minimum_deployment_target=ct.target.macOS13)
        print(name, "-> OK")
    except Exception as e:
        print(name, "-> FAIL:", type(e).__name__, str(e)[-120:])

# 1. view с динамическими размерами -> aten::Int -> TypeError (only 0-dim arrays)
class DynView(torch.nn.Module):
    def forward(self, q):
        B, T, H, D = q.shape
        x = q.reshape(B, T, H, D // 2, 2)
        return torch.stack([x[..., 0], x[..., 1]], dim=-1).view(B, T, H, D)
try_convert("dynamic .view/.reshape(5d)", DynView(), (torch.randn(1,3,16,64),),
            [ct.TensorType("q", (1, ct.RangeDim(1,64), 16, 64))])

# 2. unflatten работает (обходной путь)
class Unflatten(torch.nn.Module):
    def forward(self, q):
        x = q.unflatten(-1, (32, 2))
        return torch.stack([x[..., 0], x[..., 1]], dim=-1).flatten(-2)
try_convert("unflatten", Unflatten(), (torch.randn(1,3,16,64),),
            [ct.TensorType("q", (1, ct.RangeDim(1,64), 16, 64))])

# 3. деление на целочисленно-выглядящий double-скаляр (sqrt(64)=8) -> inverse(int32)
class IntLikeDiv(torch.nn.Module):
    def forward(self, scores):
        return scores / 8.0
try_convert("int-like scalar div", IntLikeDiv(), (torch.randn(1,2,3,4),),
            [ct.TensorType("s", (1, 2, 3, 4))])

# 4. умножение на нецелый скаляр работает
class MulScale(torch.nn.Module):
    def forward(self, scores):
        return scores * 0.125
try_convert("mul by 0.125", MulScale(), (torch.randn(1,2,3,4),),
            [ct.TensorType("s", (1, 2, 3, 4))])

# 5. отрицательный слайс по динамической длине
class NegSlice(torch.nn.Module):
    def forward(self, x, s):
        return x[:, x.shape[1] - s.shape[1]:]
try_convert("tail slice", NegSlice(), (torch.randn(1,5,8), torch.randn(1,3,8)),
            [ct.TensorType("x", (1, ct.RangeDim(1,64), 8)), ct.TensorType("s", (1, ct.RangeDim(1,64), 8))])
