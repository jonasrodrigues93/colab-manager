#!/usr/bin/env bash
set -euo pipefail

# vLLM on a single Colab TPU via vllm-torchtpu, serving a quantized
# Qwen4-35B-A3B (INT4/AWQ-class W4A16 checkpoint; this script downloads it
# on the VM — nothing is baked into the template).
#
# DEFAULT CHECKPOINT: Tech2wild/Qwen4-35B-A3B-W4A16-FP8PLE
#   Routed experts INT4 (W4A16, compressed-tensors, group 32), rest BF16,
#   20.5 GB FP8 n-gram/PLE table in separate files. Published fit: ~24 GiB
#   core weights at TP1 with the PLE table disk-offloaded (start.sh passes
#   --engram-config.disk_offload true), i.e. a v6e-1 (32 GB HBM) is the
#   smallest Colab TPU that can hold it; a v5e-1 (16 GB) cannot. The FP8
#   release (Qwen/Qwen4-35B-A3B-FP8, ~35-38 GB core) fits neither chip.
#   UNVERIFIED on TPU: vLLM's Engram docs list CUDA/XPU support, so whether
#   vllm-torchtpu honors disk_offload (vs. loading the 20.5 GB table into
#   HBM, or rejecting the flag) can only be settled on a real TPU run —
#   start.sh fails fast in the service log either way.
# Alternatives (set QWEN4_MODEL): Mohammed-nabulsi/Qwen4-35B-A3B-AWQ-W4A16
#   (AWQ INT4 g32 experts, 38 GB download, also needs engram disk_offload),
#   or your GPU twin template's checkpoint. GGUF/NVFP4 are not defaulted:
#   GGUF goes through vLLM's GGUF plugin (extra-quant) with an unverified
#   TPU dequant path, and NVFP4 checkpoints are NVIDIA-only.
#
# Overrides (set in the VM env before install, e.g. via a secrets.env edit):
#   QWEN4_MODEL           HF repo to download (default: the INT4 repo above)
#   QWEN4_SKIP_TPU_CHECK  "1" to skip the TPU-device fail-fast below

MODEL_REPO="${QWEN4_MODEL:-Tech2wild/Qwen4-35B-A3B-W4A16-FP8PLE}"
MODEL_DIR=/content/models/qwen4-tpu

mkdir -p "$MODEL_DIR" /content/cm

if [ -f /content/cm/secrets.env ]; then
  set -a; . /content/cm/secrets.env; set +a
fi

# Fail fast before spending minutes on pip: a GPU/CPU VM can never serve
# this template. Accept any usual Colab TPU signal; bypass only explicitly.
if [ "${QWEN4_SKIP_TPU_CHECK:-}" != "1" ]; then
  if ! ls /dev/accel* >/dev/null 2>&1 \
     && ! python3 -c "import libtpu" >/dev/null 2>&1 \
     && ! python3 -c "import torch_xla, torch; assert torch_xla._XLAC._xla_get_devices()" >/dev/null 2>&1; then
    echo "error: no TPU device found on this VM." >&2
    echo "Allocate a TPU runtime (cm pod create ... --gpu v6e1), or set QWEN4_SKIP_TPU_CHECK=1 to override." >&2
    exit 1
  fi
fi

# Fit warning (do not silently swap in a different model than requested):
# the INT4 core needs ~24 GiB HBM at TP1 with the PLE table offloaded, so
# only v6e-1 (32 GB) is in range; v5e-1 (16 GB) and any FP8/BF16 checkpoint
# (~35-38 / ~70 GB) will OOM.
echo "warning: $MODEL_REPO — expect ~24 GiB core weights on the accelerator" >&2
echo "with the 20.5 GB PLE table disk-offloaded (start.sh default). That fits" >&2
echo "a v6e-1 (32 GB HBM) only; a v5e-1 (16 GB) will OOM." >&2

# Environment report first: the previous failure was an opaque pip build
# error with `-q` hiding every version involved. Never suppress pip again.
echo "== versions =="
python3 --version || true
python3 -m pip --version || true
uname -m || true
ldd --version 2>/dev/null | head -n 1 || true

# vllm-torchtpu publishes wheels ONLY for CPython 3.12 (every release so
# far: cp312 manylinux; vllm-torchtpu-core requires >=3.12,<3.13). On any
# other interpreter pip falls back to the sdist and dies building it
# ("Getting requirements to build wheel did not run successfully"), which
# is exactly the failure this template hit on a non-3.12 Colab image.
# Select (or apt-install) a 3.12 interpreter and build /content/venv with
# it; start.sh serves from that venv.
PY312=""
for cand in python3.12 python3; do
  command -v "$cand" >/dev/null 2>&1 || continue
  ver="$("$cand" -c 'import sys; print(f"{sys.version_info.major}.{sys.version_info.minor}")' 2>/dev/null || true)"
  if [ "$ver" = "3.12" ]; then PY312="$cand"; break; fi
done
if [ -z "$PY312" ] && command -v apt-get >/dev/null 2>&1; then
  echo "no Python 3.12 found; trying apt-get install python3.12 python3.12-venv"
  DEBIAN_FRONTEND=noninteractive apt-get update -qq || true
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq python3.12 python3.12-venv || true
  command -v python3.12 >/dev/null 2>&1 && PY312=python3.12
fi
if [ -z "$PY312" ]; then
  echo "error: vllm-torchtpu needs CPython 3.12 (cp312 wheels only; core requires <3.13)" >&2
  echo "but this VM only provides: $(python3 --version 2>&1). Install python3.12-venv on the image or use a 3.12 runtime." >&2
  exit 1
fi
echo "using $PY312 ($("$PY312" --version 2>&1)) for /content/venv"

VENV=/content/venv
rm -rf "$VENV"
if ! "$PY312" -m venv "$VENV"; then
  DEBIAN_FRONTEND=noninteractive apt-get update -qq || true
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq python3.12-venv python3-venv || true
  "$PY312" -m venv "$VENV"
fi
PY="$VENV/bin/python"

# vLLM TPU backend. Fail fast if the package is unavailable for this
# Python/platform instead of falling back to a backend that cannot use the TPU.
# No -q: a silent pip is how the last failure hid its own cause.
"$PY" -m pip install -U vllm-torchtpu "huggingface_hub[cli]" hf_xet
"$PY" - <<'PY'
import importlib.metadata as md

version = md.version("vllm-torchtpu")  # raises PackageNotFoundError if missing
print(f"vllm-torchtpu {version}")
import vllm  # noqa: F401  (import must succeed for start.sh to have any chance)

print(f"vllm {vllm.__version__}")
PY

# Model download (fresh VM on every start; nothing persists).
HF_BIN="$VENV/bin/hf"
[ -x "$HF_BIN" ] || HF_BIN=hf
"$HF_BIN" download "$MODEL_REPO" --local-dir "$MODEL_DIR"

# Fail fast if the downloaded checkpoint is not actually INT4-quantized:
# an FP8/BF16 repo here would OOM later with a far less clear error.
"$PY" - "$MODEL_DIR/config.json" <<'PY'
import json, sys

cfg = json.load(open(sys.argv[1]))
qc = cfg.get("quantization_config") or {}
groups = (qc.get("config_groups") or {}).values()
bits = {(g.get("weights") or {}).get("num_bits") for g in groups}
bits |= {qc.get("bits")}  # GPTQ-style configs carry a top-level bit count
bits.discard(None)
ple = bool(cfg.get("ple_layer_ids") or (cfg.get("text_config") or {}).get("ple_layer_ids"))
print(f"quantization_config: method={qc.get('quant_method') or qc.get('method')} bits={sorted(bits)} ple_layers={ple}")
if bits and bits != {4}:
    sys.exit(f"error: checkpoint is {sorted(bits)}-bit, not INT4; point QWEN4_MODEL at an INT4/AWQ repo")
if not bits:
    print("warning: no quantization_config bits found; checkpoint may be FP8/BF16 and will not fit one TPU chip")
PY

ls -lh "$MODEL_DIR" | head -n 30
echo "install ok"
