#!/bin/sh
# clang for Blood (BLOOD_CC in the Makefile), with a cache for C sources.
#
# Blood keeps what it compiled itself, but compiles SQLite again for every
# build and test run: half a minute on one core. This keeps the objects in
# build/cc-cache (or $CHIBITEMPO_CC_CACHE), keyed as ccache does by the
# compiler's version, the flags and the preprocessed source, so a change of
# any of them, a system header included, compiles again. Everything else goes
# to clang as it is.
set -eu

source='' compile=''
for arg in "$@"; do
  case $arg in
    -c) compile=1 ;;
    *.c) source=$arg ;;
  esac
done
if [ -z "$compile" ] || [ -z "$source" ]; then exec clang "$@"; fi

cache=${CHIBITEMPO_CC_CACHE:-$(dirname "$0")/../build/cc-cache}
mkdir -p "$cache"
work=$(mktemp -d "$cache/.work.XXXXXX")
trap 'rm -rf "$work"' EXIT

# The arguments without the output (Blood gives its name after some of them).
object='' previous=''
count=$#
while [ "$count" -gt 0 ]; do
  arg=$1
  shift
  count=$((count - 1))
  case $previous in
    -o) object=$arg ;;
    -MF) set -- "$@" -MF "$arg" ;;
    *)
      case $arg in
        -o | -MF) ;;
        *)
          set -- "$@" "$arg"
          printf '%s\n' "$arg" >> "$work/flags"
          ;;
      esac
      ;;
  esac
  previous=$arg
done
if [ -z "$object" ]; then exec clang "$@"; fi

# Preprocess; this also writes the list of headers (-MD), if one is wanted.
clang -E -MT "$object" -o "$work/source.i" "$@"
if command -v sha256sum >/dev/null 2>&1; then sum=sha256sum; else sum='shasum -a 256'; fi
# Blood names further outputs after the object, whose name differs every time.
key=$({ clang --version; grep -vF -e "$object" "$work/flags"; cat "$work/source.i"; } | $sum)
cached=$cache/${key%% *}.o

if [ -f "$cached" ]; then
  touch "$cached"
else
  clang -o "$work/object.o" "$@"
  # Atomic: builds that run at the same time never see half an object.
  mv "$work/object.o" "$cached"
  find "$cache" -name '*.o' -mtime +30 -exec rm -f {} +
fi
cp "$cached" "$object"
