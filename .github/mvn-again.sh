#!/usr/bin/env bash
# Runs mvn with the arguments given, and runs it again, twice at most,
# when it failed because Maven Central answered 429: Central turns busy
# runners away for minutes at a time, longer than Maven's own retries
# wait. Any other failure is the build's own, and is returned at once.
set -u
log=$(mktemp)
status=1
for try in 1 2 3; do
  mvn "$@" 2>&1 | tee "$log"
  status=${PIPESTATUS[0]}
  if [ "$status" = 0 ] || ! grep -q 'HTTP Status: 429\|status code: 429' "$log"; then
    break
  fi
  if [ "$try" != 3 ]; then
    echo "::warning::Maven Central answered 429; running mvn again in two minutes"
    sleep 120
  fi
done
rm -f "$log"
exit "$status"
