"""End-to-end Colab Pro A100 runner for Dive-Vision-0.8B v2 (Real-Time Eyes & Foveated Hands).

Pipeline:
1. Verifies GPU & installs/checks Qwen3.5 multimodal deps (`transformers`, `datasets`, `pillow`, `gguf`)
2. Builds v2 5-mode high-res dataset (~60K+ rows: 480p 896px WaveUI + ShowUI-desktop + unpacked ShowUI-web
   + 1:1 native 448x448 foveated zoom crops + continuous `[LIVE EYES]` + 2-frame stream + DOM RIL + OneJev)
3. Full-param BF16 SFT on `OmniJev/OneJev-0.8B` with UNFROZEN ViT (0.35x LR) at 768 vision tokens
4. Evaluates all 5 modes + End-to-End 2-Stage Foveated Grounding + Zero-Shot ScreenSpot Desktop+Web
5. Exports domain-imatrix `Q4_K_M` + `Q5_K_M` GGUFs + fine-tuned `mmproj-Q8_0.gguf` + 4-endpoint smoke test
6. Uploads to `alisharjeell/dive-vision-0.8b` & `alisharjeell/dive-vision-0.8b-gguf`.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

WORK = Path("/content/dive_vision_src/dive_vision")


def run(cmd: list[str], cwd: Path | None = None) -> None:
    print(">>>", " ".join(cmd), flush=True)
    subprocess.run(cmd, cwd=cwd, check=True)


def main() -> None:
    print("=== GPU CHECK ===", flush=True)
    run(["nvidia-smi"])

    print("=== CHECK PYTHON DEPS ===", flush=True)
    need_install = False
    try:
        import datasets, gguf, huggingface_hub, PIL, sentencepiece, transformers  # noqa: F401
        from transformers import AutoConfig, AutoModelForImageTextToText  # noqa: F401
        AutoConfig.from_pretrained("OmniJev/OneJev-0.8B", trust_remote_code=True)
        print(f"[colab-v2] Deps & qwen3_5 ready (transformers={transformers.__version__}, datasets={datasets.__version__})", flush=True)
    except Exception as e:
        print(f"[colab-v2] Installing/upgrading deps for qwen3_5 ({e})...", flush=True)
        need_install = True
    if need_install:
        run([
            sys.executable, "-m", "pip", "install", "-q", "-U",
            "transformers", "datasets>=3.0.0", "accelerate>=1.0.0",
            "huggingface_hub>=0.28.0", "pillow", "sentencepiece", "gguf", "qwen-vl-utils",
        ])

    hf_token = os.environ.get("HF_TOKEN", "").strip()
    if hf_token:
        from huggingface_hub import login
        login(token=hf_token, add_to_git_credential=False)
        print("[colab-v2] Logged in to Hugging Face Hub.", flush=True)

    data_dir = Path("/content/dive_vision_v2_data")
    ckpt_dir = Path("/content/dive_vision_v2_ckpt")
    gguf_dir = Path("/content/dive_vision_v2_gguf")

    import torch
    vram_gb = torch.cuda.get_device_properties(0).total_memory / (1024**3) if torch.cuda.is_available() else 0
    is_t4_class = vram_gb < 20

    print("=== STEP 1: BUILD v2 HIGH-RES 5-MODE DATASET (480p + 1:1 ZOOM + LIVE EYES) ===", flush=True)
    if (data_dir / "train.jsonl").exists() and (data_dir / "val_foveated.jsonl").exists() and (data_dir / "imatrix_calib.txt").exists():
        print(f"[colab-v2] Reusing existing v2 dataset in {data_dir}", flush=True)
    else:
        ds_args = (
            [
                "--max-edge", "768",
                "--n-dom-synth", "3500", "--n-mind2web", "1800",
                "--n-waveui", "6500", "--n-showui-desktop", "3800", "--n-showui-web-pages", "1500",
                "--n-stream", "1600", "--n-gh-highlight", "900", "--n-chess", "700",
                "--n-onejev-voice", "1500", "--n-onejev-visual", "1500", "--n-eyes-states", "1500",
            ]
            if is_t4_class
            else [
                "--max-edge", "896",
                "--n-dom-synth", "7500", "--n-mind2web", "3500",
                "--n-waveui", "12000", "--n-showui-desktop", "6500", "--n-showui-web-pages", "2500",
                "--n-stream", "3200", "--n-gh-highlight", "1200", "--n-chess", "900",
                "--n-onejev-voice", "2800", "--n-onejev-visual", "2600", "--n-eyes-states", "2000",
            ]
        )
        run([sys.executable, str(WORK / "build_vision_dataset.py"), "--out-dir", str(data_dir), *ds_args], cwd=WORK)

    print("=== STEP 2: UNIFIED 5-MODE HIGH-RES SFT (UNFROZEN ViT @ 768 TOKENS) ===", flush=True)
    os.environ["PYTORCH_CUDA_ALLOC_CONF"] = "expandable_segments:True"
    if vram_gb >= 70:
        bs, ga, epochs, lr, max_len, extra = "16", "4", "2.5", "4e-5", "1280", []
    elif vram_gb >= 38:
        bs, ga, epochs, lr, max_len, extra = "8", "8", "2.5", "4e-5", "1280", []
    elif vram_gb >= 20:
        bs, ga, epochs, lr, max_len, extra = "4", "16", "2.0", "4e-5", "1280", []
    else:
        try:
            import peft  # noqa: F401
        except Exception:
            run([sys.executable, "-m", "pip", "install", "-q", "peft"])
        bs, ga, epochs, lr, max_len, extra = "2", "16", "1.5", "1.5e-4", "1024", ["--use-lora", "--lora-r", "64", "--max-vision-tokens", "640"]
    print(
        f"[colab-v2] Detected {vram_gb:.1f} GB VRAM -> bs={bs}, ga={ga}, epochs={epochs}, lr={lr}, max_len={max_len}, extra={extra}",
        flush=True,
    )

    train_cmd = [
        sys.executable, str(WORK / "train_dive_vision.py"),
        "--base-model", "OmniJev/OneJev-0.8B",
        "--data-dir", str(data_dir),
        "--out-dir", str(ckpt_dir),
        "--epochs", epochs,
        "--batch-size", bs,
        "--grad-accum", ga,
        "--lr", lr,
        "--vit-lr-mult", "0.35",
        "--max-len", max_len,
        "--max-vision-tokens", "768",
        *extra,
    ]
    if hf_token:
        train_cmd.extend(["--hf-repo", "alisharjeell/dive-vision-0.8b"])
    run(train_cmd, cwd=WORK)

    best_model = Path((ckpt_dir / "BEST_MODEL_PATH.txt").read_text().strip())
    print(f"=== STEP 3: DOMAIN-IMATRIX GGUF + FINE-TUNED MMPROJ EXPORT ({best_model}) ===", flush=True)
    export_cmd = [
        sys.executable, str(WORK / "export_vision_gguf.py"),
        "--model-dir", str(best_model),
        "--calib-file", str(data_dir / "imatrix_calib.txt"),
        "--metrics-file", str(ckpt_dir / "vision_metrics.json"),
        "--sample-img", str(data_dir / "imgs" / "gh480_00000.jpg"),
        "--out-dir", str(gguf_dir),
    ]
    if hf_token:
        export_cmd.extend(["--hf-repo", "alisharjeell/dive-vision-0.8b-gguf"])
    run(export_cmd, cwd=WORK)

    print("=== DONE! DIVE-VISION-0.8B v2 ARTIFACTS READY ===", flush=True)
    run(["ls", "-lh", str(gguf_dir)])


if __name__ == "__main__":
    main()
