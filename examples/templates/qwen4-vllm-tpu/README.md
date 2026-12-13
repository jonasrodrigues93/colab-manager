# qwen4-vllm-tpu

colab-manager template: an OpenAI-compatible [vLLM](https://github.com/vllm-project/vllm)
server serving a **quantized** Qwen4-35B-A3B through the `vllm-torchtpu`
backend on a single Google Colab TPU. The model is downloaded by
`install.sh` on the VM at every start; nothing is baked into the template.

## Quantized checkpoint (default)

`Tech2wild/Qwen4-35B-A3B-W4A16-FP8PLE` — the same checkpoint the GPU twin
template (`qwen4-vllm`) uses:

- routed experts: **INT4 W4A16**, compressed-tensors, group 32 (rest BF16)
- 20.5 GB FP8 n-gram/PLE embedding table in separate files, kept off the
  accelerator with `--engram-config.disk_offload true` (start.sh default)
- published fit: checkpoint 45.7 GB on disk, **~24 GiB core weights at TP1**

Fit against one Colab TPU chip:

| | HBM | INT4 core (~24 GiB, PLE offloaded) |
|---|---|---|
| TPU v5e-1 | 16 GB | does not fit |
| TPU v6e-1 | 32 GB | fits, leaving ~8 GB for KV cache/activations |

`vllm-torchtpu` 0.34 lists INT4, GPTQ/AWQ and compressed-tensors support
(PyPI metadata), and quantization is auto-detected from the checkpoint's
`quantization_config` — `install.sh` re-checks that the downloaded repo
really is 4-bit and fails fast otherwise.

**Unverified on TPU:** vLLM's Engram docs list CUDA/XPU support for the PLE
table offload. If the torchtpu build rejects `--engram-config.disk_offload`
or loads the table into HBM, startup fails/OOMs immediately in
`/content/cm/service.log` (`cm logs qwen4-tpu`). Retry knobs:
`QWEN4_EXTRA_ARGS=""` (no extra flags) or another checkpoint:

- `Mohammed-nabulsi/Qwen4-35B-A3B-AWQ-W4A16` — AWQ INT4 g32 experts,
  38 GB download, likewise tested on a 32 GB GPU with engram offload
- `Qwen/Qwen4-35B-A3B-FP8` — will **not** fit one chip (~35–38 GB core)
- GGUF builds (e.g. unsloth `UD-Q4_K_M`, ~35 GB) need vLLM's GGUF plugin
  (`vllm-torchtpu[extra-quant]`) with an unverified TPU dequant path;
  NVFP4 checkpoints are NVIDIA-only. Neither is defaulted.

**Python 3.12 is required.** `vllm-torchtpu` publishes CPython 3.12 wheels
only (its `-core` package requires `>=3.12,<3.13`); on any other interpreter
pip falls back to building the sdist and fails with the opaque
"Getting requirements to build wheel did not run successfully" — the exact
failure this template first hit in Colab, hidden by `pip -q`. `install.sh`
now logs all versions, selects or apt-installs `python3.12`, installs into
`/content/venv`, and `start.sh` serves from that venv.

Defaults that assume the tight HBM budget: `--max-model-len 32768`,
`--max-num-seqs 1`, FP8 KV cache. Override with `QWEN4_MAX_MODEL_LEN`,
`QWEN4_MAX_NUM_SEQS`, and `QWEN4_EXTRA_ARGS` (see `start.sh`).

## Install the template

```bash
cm secret set HF_TOKEN --template qwen4-vllm-tpu   # if the model is gated
cm template create qwen4-vllm-tpu \
  --from-yaml examples/templates/qwen4-vllm-tpu/template.yaml \
  --install-file examples/templates/qwen4-vllm-tpu/install.sh \
  --start-file examples/templates/qwen4-vllm-tpu/start.sh
# equivalently: cp -r examples/templates/qwen4-vllm-tpu ~/.config/colab-manager/templates/
```

## Run it

```bash
cm pod create qwen4-vllm-tpu --name qwen4-tpu --gpu v6e1 --wait
curl http://127.0.0.1:18082/v1/models
curl http://127.0.0.1:18082/v1/chat/completions -d '{
  "model": "qwen4-35b-a3b",
  "messages": [{"role": "user", "content": "Hello"}]}'
cm pod stop qwen4-tpu
```

`--gpu` is required: the template supports two hardware tiers and
colab-manager never picks (or falls back) for you. `v6e1` needs a paid
Colab tier; an unentitled TPU allocation fails the session at allocation
(the `eligibleGpus` list Colab reports does not cover TPUs).

## Notes

- `install.sh` fails fast when no TPU device is present, and when the
  `vllm-torchtpu` package cannot be installed/imported — no silent fallback
  to a GPU/CPU backend. Set `QWEN4_SKIP_TPU_CHECK=1` only to debug installs.
- The VM resource probe uses `nvidia-smi`, which does not exist on a TPU VM:
  VRAM/utilisation read as empty and TPU busy-ness does not count as pod
  activity for idle shutdown. Requests through the bridge do.
- `high_mem` is `false` and ignored for `v5e1`/`v6e1` (single machine shape).
