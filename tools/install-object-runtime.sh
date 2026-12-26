#!/bin/bash
# Copy a local ONNX Runtime GPU wheel and its CUDA dependencies for the
# isolated worker. No downloads or global loader configuration.
set -euo pipefail
umask 077
if [[ $# != 2 || ! -d "$1" || ! -s "$2" || ! -f "$2" ]]; then
    echo "Usage: $0 /path/to/site-packages /path/to/model.onnx" >&2
    exit 2
fi
data="${XDG_DATA_HOME:-$HOME/.local/share}/kestrel"
[[ "$data" = /* ]] || { echo "Use an absolute data directory." >&2; exit 2; }
mkdir -p -- "$data"
dest="$data/objects"
[[ ! -e "$dest" && ! -L "$dest" ]] || { echo "Object runtime already exists. Leaving it unchanged." >&2; exit 1; }
stage=$(mktemp -d "$data/.objects.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
ort="$1/onnxruntime/capi"
install -m600 -- "$ort/libonnxruntime.so.1.26.0" "$stage/libonnxruntime.so"
for lib in "$ort"/libonnxruntime_providers_{cuda,shared}.so "$1"/nvidia/*/lib/*.so*; do
    [[ -f "$lib" && ! -e "$stage/${lib##*/}" ]] || { echo "Missing or duplicate GPU library." >&2; exit 1; }
    install -m600 -- "$lib" "$stage/"
done
install -m600 -- "$2" "$stage/model.onnx"
mv -Tn -- "$stage" "$dest"
[[ ! -e "$stage" ]] || { echo "Could not install object runtime." >&2; exit 1; }
echo "Installed GPU runtime and model for this user."
