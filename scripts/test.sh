#!/bin/sh
# Runs all tests (`make test`): BLOOD=<compiler> sh scripts/test.sh [OPTION...]
# With TEST_SHARD=1/2 it runs the first half of them, with 2/2 the second (CI).
#
# Most tests wait for servers, leases and time limits, but Blood runs only as
# many at once as there are cores. So this starts it several times, each with
# a part of the tests, and checks that every test ran. Each part
# has a slot of its own in Blood's cache, which is locked while in use.
set -eu
: "${BLOOD:=blood}"
parts=4
# Blood counts what it runs on the whole machine.
export BLOOD_JOBSERVER_SLOTS="${BLOOD_JOBSERVER_SLOTS:-16}"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
grep -rhE '^ *test "' src tests | sed 's/^ *test "\(.*\)" {$/\1/' | sort > "$work/all"

# By the letters of the name: a new test moves no other one to another part,
# which would compile that again.
pick='{
  sum = length($0)
  for (i = 1; i <= length($0); i++) sum += i * index("abcdefghijklmnopqrstuvwxyz ", substr($0, i, 1))
} sum % parts == part'

shard=${TEST_SHARD:-1/1}
first=$((${shard%/*} - 1))
step=${shard#*/}
[ "$first" -ge 0 ] && [ "$first" -lt "$step" ] && [ $((parts % step)) -eq 0 ] || { echo "error: TEST_SHARD=$shard" >&2; exit 2; }

part=$first
while [ "$part" -lt "$parts" ]; do
  awk -v part="$part" -v parts="$parts" "$pick" "$work/all" > "$work/$part.names"
  (
    while IFS= read -r name; do set -- "$@" -k "$name"; done < "$work/$part.names"
    "$BLOOD" test --slot "part-$part" --exact "$@"
  ) > "$work/$part.log" 2>&1 && touch "$work/$part.ok" &
  part=$((part + step))
done
wait

failed=0
part=$first
while [ "$part" -lt "$parts" ]; do
  cat "$work/$part.log"
  [ -e "$work/$part.ok" ] || failed=1
  part=$((part + step))
done
total=$(cat "$work"/*.names | wc -l)
ran=$(sed -n 's/.* passed=\([0-9]*\) .*/\1/p' "$work"/*.log | awk '{ n += $1 } END { print n + 0 }')
echo "$ran of $total tests passed"
[ "$ran" -eq "$total" ] || failed=1
exit "$failed"
