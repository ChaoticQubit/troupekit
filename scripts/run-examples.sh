#!/bin/sh
set -u

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root" || exit 2

TABLE='troupekit|hello|kit|openai|
troupekit|tool_agent|kit|openai|
troupekit|kill_resume|sqlite|none|
troupekit|support_agent|knowledge|anthropic|How long do I have to return an item?
troupekit|hybrid_latency|knowledge|none|2000 50
troupekit|support_agent_offline|llama,knowledge|gguf|
troupekit|kill_model_call|llama,sqlite|gguf-test|
troupekit-context|embed_fixture|onnx|none|
troupekit-ffi|overhead||none|
troupekit-index|latency||none|
troupekit-index|recall||none|5000
troupekit-kit|kit_loop||none|
troupekit-kit|kit_loop_traced||none|
troupekit-kit|kit_overhead||none|
troupekit-local|local_bench|llama|gguf|--runs 1 --gen-tokens 8
troupekit-store-sqlite|bench_checkpoint||none|normal
troupekit-trace|point_cost||none|
troupekit-cli|ingest||none|
troupekit-cli|trace||none|'

failed=0
results=${E2E_RESULTS:-}

required() {
  case ",${E2E_REQUIRE:-}," in
    *",$1,"*) return 0 ;;
  esac
  return 1
}

feature_prefix() {
  if [ "$1" = troupekit-cli ]; then echo cli; else echo "example.$1"; fi
}

source_of() {
  if [ "$1" = troupekit-cli ]; then
    echo scripts/run-examples.sh
  elif [ -f "crates/$1/examples/$2.rs" ]; then
    echo "crates/$1/examples/$2.rs"
  else
    echo "crates/$1/examples/$2/main.rs"
  fi
}

record() {
  [ -n "$results" ] || return 0
  printf '{"feature":"%s.%s","test":"scripts/run-examples.sh %s/%s","source":"%s","mode":"%s","status":"%s","duration_ms":%s,"cost_usd_micros":null}\n' \
    "$(feature_prefix "$1")" "$2" "$1" "$2" "$(source_of "$1" "$2")" "$3" "$4" "$5" >> "$results"
}

on_disk() {
  for dir in crates/*/examples; do
    crate=$(basename "$(dirname "$dir")")
    for f in "$dir"/*.rs; do
      [ -f "$f" ] && echo "$crate|$(basename "$f" .rs)"
    done
    for f in "$dir"/*/main.rs; do
      [ -f "$f" ] && echo "$crate|$(basename "$(dirname "$f")")"
    done
  done
}

listed=$(printf '%s\n' "$TABLE" | cut -d'|' -f1,2)
for entry in $(on_disk); do
  if ! printf '%s\n' "$listed" | grep -qx "$entry"; then
    echo "FAIL example $entry is on disk but not in scripts/run-examples.sh" >&2
    failed=1
  fi
done
if [ "${1:-}" = "--check" ]; then
  [ "$failed" -eq 0 ] && echo "every example on disk is in the table"
  exit "$failed"
fi

ready() {
  need=$1
  case "$need" in
    none) return 0 ;;
    anthropic) var=ANTHROPIC_API_KEY ;;
    openai) var=OPENAI_API_KEY ;;
    gguf | gguf-test) need=gguf; var=TROUPEKIT_TEST_GGUF ;;
    *) echo "FAIL unknown need $need" >&2; return 2 ;;
  esac
  eval "value=\${$var:-}"
  [ -n "$value" ] && return 0
  if required "$need"; then
    echo "FAIL $need is required by E2E_REQUIRE but $var is not set" >&2
    return 2
  fi
  echo "SKIP $need: set $var to run this example"
  return 1
}

run_cli() {
  out=$(mktemp)
  case "$1" in
    ingest)
      cargo run --release --locked -q -p troupekit-cli -- ingest crates/troupekit/examples/support/docs \
        --db "$(mktemp -d)/kb.db" --embedder hashing:256 > "$out" || return 1
      grep -q ' added, 0 replaced, 0 unchanged, 0 failed' "$out"
      ;;
    trace)
      cargo run --release --locked -q -p troupekit-cli -- trace crates/troupekit-trace/tests/data/sample.jsonl > "$out" || return 1
      grep -q 'tool.call' "$out"
      ;;
    *) return 1 ;;
  esac
}

run_one() {
  crate=$1 name=$2 features=$3 need=$4 args=$5
  if [ "$crate" = troupekit-cli ]; then
    run_cli "$name"
    return
  fi
  set -- --release --locked -q -p "$crate"
  [ -n "$features" ] && set -- "$@" --features "$features"
  case "$need" in
    gguf-test)
      cargo build "$@" --example "$name" && cargo test "$@" --test main -- "$name::"
      return
      ;;
  esac
  set -- "$@" --example "$name" --
  case "$name" in
    support_agent)
      TROUPEKIT_MODEL=anthropic/claude-haiku-5-5 TROUPEKIT_API_KEY="$ANTHROPIC_API_KEY" \
        TROUPEKIT_DB="$(mktemp -d)/support.db" cargo run "$@" "$args"
      ;;
    local_bench)
      cargo run "$@" "$TROUPEKIT_TEST_GGUF" $args
      ;;
    overhead)
      TROUPEKIT_BENCH_N=200 cargo run "$@"
      ;;
    embed_fixture)
      cargo run "$@"
      code=$?
      git checkout -- crates/troupekit-context/tests/fixtures
      return "$code"
      ;;
    *)
      cargo run "$@" $args
      ;;
  esac
}

tab=$(printf '\n.')
tab=${tab%.}
old_ifs=$IFS
IFS=$tab
for line in $TABLE; do
  IFS=$old_ifs
  crate=$(echo "$line" | cut -d'|' -f1)
  name=$(echo "$line" | cut -d'|' -f2)
  features=$(echo "$line" | cut -d'|' -f3)
  need=$(echo "$line" | cut -d'|' -f4)
  args=$(echo "$line" | cut -d'|' -f5-)
  mode=offline
  case "$need" in anthropic | openai) mode=online ;; esac
  ready "$need"
  state=$?
  if [ "$state" -eq 1 ]; then
    record "$crate" "$name" "$mode" skip 0
    IFS=$tab
    continue
  fi
  start=$(date +%s)
  if [ "$state" -eq 0 ] && run_one "$crate" "$name" "$features" "$need" "$args"; then
    status=pass
  else
    status=fail
    failed=1
    echo "FAIL example $crate/$name" >&2
  fi
  record "$crate" "$name" "$mode" "$status" "$(( ($(date +%s) - start) * 1000 ))"
  echo "$status example $crate/$name"
  IFS=$tab
done
IFS=$old_ifs

exit "$failed"
