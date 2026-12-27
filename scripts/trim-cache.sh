#!/bin/sh
# Makes Blood's cache smaller before CI saves it (.github/actions/blood).
set -eu
cache=${BLOOD_CACHE_DIR:-$HOME/.cache/blood}
# What Blood knows about the workspace holds only on the machine that found it
# out. The compiled objects, in objs/, do not depend on that.
rm -rf "$cache/v1/ws" "$cache/v1/locks"
# Blood removes little by itself: start over rather than grow without end.
size=$(du -sm "$cache" | cut -f 1)
echo "$cache: $size MiB"
if [ "$size" -gt 1000 ]; then rm -rf "$cache"; fi
