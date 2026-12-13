#!/usr/bin/env bash
set -euo pipefail

# Start vLLM (vllm-torchtpu) in the background on :8000 and return; the
# manager polls contract.health (/health). Quantization (INT4 W4A16) is
# auto-detected from the checkpoint's quantization_config; vllm-torchtpu
# 0.34 lists INT4/GPTQ/AWQ/compressed-tensors support. The one extra flag
# that matters for fit is engram disk_offload by default: without it the
# 20.5 GB FP8 PLE table lands in HBM and nothing fits a 32 GB v6e-1. NOTE:
# vLLM's Engram docs list CUDA/XPU only — if the torchtpu build rejects the
# flag, the watchdog log (/content/cm/service.log) says so immediately and
# you can retry with QWEN4_EXTRA_ARGS="" (table resident, expect OOM).
#
# Overrides:
#   QWEN4_MODEL           HF repo / local dir (install.sh default applies)
#   QWEN4_MAX_MODEL_LEN   context length (default 32768; single-chip HBM
#                         cannot hold the GPU template's 500k KV cache)
#   QWEN4_MAX_NUM_SEQS    concurrent sequences (default 1)
#   QWEN4_EXTRA_ARGS      extra vLLM flags, word-split; unset = engram
#                         disk_offload default above, "" = no extra flags

# install.sh builds /content/venv with CPython 3.12 (the only interpreter
# vllm-torchtpu ships wheels for). Serve from that venv when present.
if [ -x /content/venv/bin/python ]; then
  PY=/content/venv/bin/python
else
  PY=python3
fi

MODEL_DIR="${QWEN4_MODEL_DIR:-/content/models/qwen4-tpu}"
MAX_MODEL_LEN="${QWEN4_MAX_MODEL_LEN:-32768}"
MAX_NUM_SEQS="${QWEN4_MAX_NUM_SEQS:-1}"
EXTRA_ARGS="${QWEN4_EXTRA_ARGS---engram-config.disk_offload true}"

mkdir -p /content/cm

# shellcheck disable=SC2086
nohup "$PY" -m vllm.entrypoints.openai.api_server \
  --model "$MODEL_DIR" \
  --served-model-name qwen4-35b-a3b \
  --trust-remote-code \
  --host 127.0.0.1 --port 8000 \
  --tensor-parallel-size 1 \
  --max-model-len "$MAX_MODEL_LEN" \
  --max-num-seqs "$MAX_NUM_SEQS" \
  --kv-cache-dtype fp8 \
  $EXTRA_ARGS \
  > /content/cm/service.log 2>&1 &
echo "vllm (torchtpu) started (pid $!)"
