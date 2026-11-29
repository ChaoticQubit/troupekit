#!/bin/sh
set -eu
script="$(cd "$(dirname "$0")" && pwd)/no-warnings.sh"
fails=0

fail() {
  echo "FAIL: $1" >&2
  fails=$((fails + 1))
}

run() {
  code=0
  out="$(sh "$script" "$@" 2>&1)" || code=$?
}

run sh -c 'echo "   Compiling a"; echo "    Finished dev"'
[ "$code" -eq 0 ] || fail "clean output exited $code"
printf '%s\n' "$out" | grep -q 'Finished dev' || fail "clean output was not passed through"

run sh -c 'echo "warning: \`package.homepage\` is redundant with \`package.repository\`" >&2'
[ "$code" -eq 1 ] || fail "plain warning on stderr exited $code"
printf '%s\n' "$out" | grep -q 'is redundant' || fail "warning text was not passed through"

run sh -c 'printf "\033[1m\033[33mwarning\033[0m\033[1m: unused variable: \`x\`\033[0m\n"'
[ "$code" -eq 1 ] || fail "coloured warning exited $code"

run sh -c 'echo "warning: x"; exit 3'
[ "$code" -eq 3 ] || fail "failing command with a warning exited $code, not its own 3"

run sh -c 'exit 4'
[ "$code" -eq 4 ] || fail "failing command exited $code, not its own 4"

run sh -c 'echo "  = note: warning: inside a note"; echo "test warning::a ... ok"'
[ "$code" -eq 0 ] || fail "warning text not at line start exited $code"

run
[ "$code" -eq 2 ] || fail "no command exited $code"

[ "$fails" -eq 0 ] || { echo "$fails failed" >&2; exit 1; }
echo "no-warnings ok"
