#!/usr/bin/env bash
set -euo pipefail

count_rule=.config/ast-grep/test-rules/debug-assert-direct-invocation.yml

reject_counting_rule_suppressions() {
  if rg -q --glob '*.rs' \
    'ast-grep-ignore[^:]*:.*debug-assert-direct-invocation' "$@"
  then
    echo "production source must not suppress the debug_assert counting rule" >&2
    return 1
  fi
}

reject_whole_file_suppressions() {
  local file
  local first_line
  local second_line
  for file; do
    first_line=$(sed -n '1p' "$file")
    second_line=$(sed -n '2p' "$file")
    if [[ $first_line =~ ast-grep-ignore[^:]*:.*debug-assert-expression-must-not-mutate ]] &&
      [[ -z ${second_line//[[:space:]]/} ]]
    then
      echo "whole-file debug_assert suppression is forbidden: $file" >&2
      return 1
    fi
  done
}

check_multiple_direct_invocations() {
  ast-grep scan --json=stream --rule "$count_rule" "$@" |
    python3 -c '
import json
import sys
from collections import Counter

locations = Counter(
    (match["file"], match["range"]["start"]["line"])
    for line in sys.stdin
    if (match := json.loads(line))
)
duplicates = [location for location, count in locations.items() if 1 < count]
if duplicates:
    for file, line in duplicates:
        print(f"multiple direct debug_assert! invocations on one line: {file}:{line + 1}")
    raise SystemExit(1)
'
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  reject_counting_rule_suppressions crates
  mapfile -d '' rust_files < <(git ls-files -z -- 'crates/**/*.rs')
  reject_whole_file_suppressions "${rust_files[@]}"
  check_multiple_direct_invocations crates
fi
