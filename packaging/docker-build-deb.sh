#!/usr/bin/env bash
set -euo pipefail

export HUSHMIC_BUILD_MODEL=/usr/share/hushmic/models/dpdfnet8_48khz_hr.onnx
export HUSHMIC_BUILD_DYLIB=/usr/lib/hushmic/libonnxruntime.so

PYTHON="${PYTHON:-python3.11}" bash scripts/setup-assets.sh

OPUS_A="$(readlink -f "$(gcc -print-file-name=libopus.a)")"
export OPUS_LIB_STATIC=true
export OPUS_LIB_DIR="$(dirname "$OPUS_A")"
echo "Using OPUS_LIB_DIR=$OPUS_LIB_DIR"

if [ "${SKIP_TESTS:-0}" != "1" ]; then
  cargo check --workspace --all-targets --features hushmic/speakers,hushmic/opus
  cargo test --workspace --lib --features hushmic/speakers
fi

cargo build --release --features hushmic/opus,hushmic/speakers
cargo deb -p hushmic --no-build

mkdir -p dist
rm -f dist/hushmic_*.deb
deb_files=(target/debian/hushmic_*.deb)
if [ "${#deb_files[@]}" -ne 1 ] || [ ! -f "${deb_files[0]}" ]; then
  echo "Expected exactly one .deb under target/debian, got: ${deb_files[*]}" >&2
  exit 1
fi
cp "${deb_files[0]}" dist/
cp "${deb_files[0]}" dist/hushmic_amd64.deb
dpkg-deb --info dist/hushmic_amd64.deb
ls -lh dist/hushmic_*.deb
