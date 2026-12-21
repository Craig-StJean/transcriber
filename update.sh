#!/usr/bin/env bash
# Updates a source install: pulls, rebuilds, and installs what changed.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# In braces so that bash has read all of it before the pull replaces this file.
{
    git -C "$REPO" pull --ff-only
    exec bash "$REPO/install.sh"
}
