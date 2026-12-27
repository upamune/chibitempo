#!/bin/sh
# Makes Blood's cache smaller before CI saves it (.github/actions/blood).
set -eu
cache=${BLOOD_CACHE_DIR:-$HOME/.cache/blood}
# Copies of what is in objs/, which Blood takes from there.
rm -rf "$cache"/v1/ws/*/*/k2-objects
# Blood removes little by itself: start over rather than grow without end.
size=$(du -sm "$cache" | cut -f 1)
echo "$cache: $size MiB"
if [ "$size" -gt 2000 ]; then rm -rf "$cache"; fi
