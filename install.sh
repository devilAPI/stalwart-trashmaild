#!/usr/bin/env bash
# Wrapper around install.py (interactive installer for stalwart-trashmaild).
# Usage: sudo ./install.sh            (interactive)
#        ./install.sh --help          (all options)
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec python3 "${DIR}/install.py" "$@"
