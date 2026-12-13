#!/usr/bin/env bash
set -euo pipefail

# No service to start: the shell contract has no health endpoint to poll.
# Reaching "ready" therefore proves allocation + install + restore only.
echo "start ok (no-op)"
