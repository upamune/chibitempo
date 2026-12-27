#!/bin/sh
# clang for `make static` and the Dockerfile (BLOOD_CC): links against the
# static glibc, position-independent, and passes everything else to cc.sh.
#
# Blood itself links static binaries only against musl, whose allocator and
# string routines cost chibitempo about a third of its throughput. Static
# glibc can resolve host names without shared libraries since 2.34.
for arg in "$@"; do
  case $arg in
    # Not a link: compiling, preprocessing or a question about the compiler.
    -c | -E | -S | -v | --version | -print-* | --print-* | '-###') exec "$(dirname "$0")/cc.sh" "$@" ;;
  esac
done
exec clang -static-pie "$@"
