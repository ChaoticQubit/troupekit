#!/bin/sh
set -eu

ID=qwen3-0.6b-q4-k-m
BYTES=396705472
SHA256=ac2d97712095a558e31573f62f466a3f9d93990898b0ec79d7c974c1780d524a
URL="https://huggingface.co/unsloth/Qwen3-0.6B-GGUF/resolve/50968a4468ef4233ed78cd7c3de230dd1d61a56b/Qwen3-0.6B-Q4_K_M.gguf"

case "${1:-chat}" in
  chat) ;;
  embed)
    ID=all-minilm-l6-v2-q8-0
    BYTES=25008064
    SHA256=263215c3cadd6e16740741a7624ab4cbb6c8e777688bd5331ecfbf5681c2f8ed
    URL="https://huggingface.co/second-state/All-MiniLM-L6-v2-Embedding-GGUF/resolve/544f204f2eaa2d71361ffc74d6df7170285b286a/all-MiniLM-L6-v2-Q8_0.gguf"
    ;;
  *)
    echo "fetch-test-model: unknown model $1, want chat or embed" >&2
    exit 2
    ;;
esac

if [ -n "${TROUPEKIT_MODEL_DIR:-}" ]; then
  dir="$TROUPEKIT_MODEL_DIR"
elif [ -n "${HOME:-}" ]; then
  dir="$HOME/.cache/troupekit/models"
else
  echo "fetch-test-model: set TROUPEKIT_MODEL_DIR or HOME" >&2
  exit 1
fi
dest="$dir/$ID-$SHA256.gguf"

sha_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

if [ -f "$dest" ] && [ "$(sha_of "$dest")" = "$SHA256" ]; then
  echo "$dest"
  exit 0
fi

umask 077
mkdir -p "$dir"
part=$(mktemp "$dest.XXXXXX")
trap 'rm -f "$part"' EXIT
trap 'exit 1' INT TERM
curl --proto '=https' --tlsv1.2 -fsSL --max-filesize "$BYTES" -o "$part" "$URL"

got=$(sha_of "$part")
if [ "$got" != "$SHA256" ]; then
  echo "fetch-test-model: SHA-256 mismatch for $URL: got $got, want $SHA256" >&2
  exit 1
fi
mv "$part" "$dest"
trap - EXIT INT TERM
echo "$dest"
