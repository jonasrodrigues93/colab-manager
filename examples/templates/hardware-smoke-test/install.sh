#!/usr/bin/env bash
set -euo pipefail

# Smoke test only: report what kind of VM was allocated, install nothing.
# Works unchanged on GPU, TPU and CPU VMs — each section simply reports
# what that VM actually has.
echo "== VM =="
hostname || true
uname -a || true
echo
echo "== GPU (nvidia-smi) =="
if command -v nvidia-smi >/dev/null 2>&1; then
  nvidia-smi --query-gpu=name,memory.total,driver_version --format=csv,noheader || true
else
  echo "(no nvidia-smi: not a GPU VM)"
fi
echo
echo "== TPU accelerator devices =="
ls -l /dev/accel* 2>/dev/null || echo "(none: /dev/accel* absent)"
ls /dev/vfio 2>/dev/null || true
echo
echo "== Memory / disk =="
free -h || true
df -h /content || true
nproc || true
echo "install ok (no-op)"
