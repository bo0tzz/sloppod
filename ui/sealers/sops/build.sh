#!/usr/bin/env bash
# Builds the sops sealer's browser half (ADR 36) into ui/static/sealers (or the directory given): sops's own packages
# compiled to WebAssembly, with the key sources it doesn't link swapped for the stand-ins in _linked/ (which Go's
# `./...` skips), and Go's JavaScript glue for it. Go won't build over files in its module cache, so the swap
# happens in a vendored copy, in a scratch directory. Needs Go (mise.toml).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
out="$(mkdir -p "${1:-$here/../../static/sealers}" && cd "${1:-$here/../../static/sealers}" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cp -r "$here/go.mod" "$here/go.sum" "$here/main.go" "$here/seal" "$work/"
cd "$work"
go mod vendor
sops=vendor/github.com/getsops/sops/v3
for source in kms gcpkms azkv hcvault hckms pgp; do
  cp "$here/_linked/$source/keysource.go" "$sops/$source/keysource.go"
done
cp "$here/_linked/audit/audit.go" "$sops/audit/audit.go"
rm "$sops/publish/gcs.go" "$sops/publish/s3.go" "$sops/publish/vault.go"
cp "$here/_linked/publish/destinations.go" "$sops/publish/"
GOOS=js GOARCH=wasm go build -mod=vendor -trimpath -ldflags="-s -w" -o "$out/sops.wasm" .
cp "$(go env GOROOT)/lib/wasm/wasm_exec.js" "$out/wasm_exec.js"
# The runtime serves it gzipped to a browser that takes it: about a quarter of the size.
gzip -9 -k -f "$out/sops.wasm"
