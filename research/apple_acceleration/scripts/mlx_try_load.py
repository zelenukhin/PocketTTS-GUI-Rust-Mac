"""Stage B1: try loading Shtorm-PocketTTS-RU v2 through pocket-tts-mlx.

Runs from the model directory (weights_path/tokenizer_path are CWD-relative).
Usage:
  PYTHONPATH=third_party/pocket-tts-mlx ./venv-mlx/bin/python scripts/mlx_try_load.py \
      --model /Volumes/T7/Temp/models/Shtorm_PocketTTS_RU_v2/Shtorm_PocketTTS_RU_v2_fast
"""
import argparse
import os
import sys


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", required=True)
    args = ap.parse_args()
    os.chdir(args.model)

    from pocket_tts_mlx.models.tts_model import TTSModel
    try:
        model = TTSModel.load_model(config="config.yaml")
    except Exception as e:
        print("LOAD FAIL:", type(e).__name__, str(e)[:2000])
        sys.exit(1)
    print("LOAD OK; sample_rate", model.sample_rate, "dtype", model.flow_lm.dtype)
    n = sum(1 for _ in model.parameters())
    print("param tensors:", n)


if __name__ == "__main__":
    main()
