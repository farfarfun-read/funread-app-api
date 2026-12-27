#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
revision=$(cat core.rev)
[[ "$revision" =~ ^[0-9a-f]{40}$ ]]
git clone --depth=1 --revision="$revision" https://github.com/farfarfun-read/funread-app-core.git ../funread-app-core
