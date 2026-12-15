#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
EXT_SRC="${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev"
OUT_DIR="${1:-${ROOT_DIR}/dist}"
ZIP_PATH="${OUT_DIR}/corpeti-cast@corpeti.dev.shell-extension.zip"

mkdir -p "${OUT_DIR}"
rm -f "${ZIP_PATH}"

# Package strictly metadata.json + extension.js + stylesheet.css as required by extensions.gnome.org
python3 - "${EXT_SRC}" "${ZIP_PATH}" <<'PY'
import os, sys, zipfile
src, dst = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(dst, "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for name in ("metadata.json", "extension.js", "stylesheet.css"):
        zf.write(os.path.join(src, name), arcname=name)
print(f"Created EGO bundle: {dst}")
PY
