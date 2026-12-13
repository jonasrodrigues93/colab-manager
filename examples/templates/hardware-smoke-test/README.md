# hardware-smoke-test

Minimal colab-manager template with **no specific installation**, covering
**every hardware tier** colab-manager can allocate: `t4`, `l4`, `g4`, `a100`,
`h100`, `v5e1`, `v6e1` and `cpu`. `install.sh` only prints what the VM
actually has (GPU via `nvidia-smi` when present, TPU via `/dev/accel*` when
present, plus RAM/disk/CPU count) and `start.sh` is a no-op. Its only job is
to prove Colab VM creation works per tier, without packages or downloads.

Test every available tier (skips nothing; an unentitled tier fails its
session at allocation, which is the result you want to see):

```bash
for gpu in t4 l4 g4 a100 h100 v5e1 v6e1 cpu; do
  echo "=== $gpu ==="
  cm pod create hardware-smoke-test --name smoke-$gpu --gpu $gpu --wait
  cm logs smoke-$gpu
  cm pod stop smoke-$gpu
  cm pod delete smoke-$gpu
done
```

Notes:

- `--gpu` is required on every run because the template supports several
  tiers and colab-manager never picks or falls back for you.
- `service: shell` with no ports/health: reaching `ready` means allocation,
  the (no-op) install and user-folder restore all succeeded.
- `cm status --json` reports `eligible_gpus` for GPU tiers; TPU entitlement
  is decided by `colab new --tpu ...` at allocation time.
