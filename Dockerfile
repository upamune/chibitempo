# syntax=docker/dockerfile:1
#
# Pulse server image: one statically linked binary on an empty base.
#
#   docker build -t pulse .
#   docker run -d --name pulse -p 127.0.0.1:7777:7777 -v pulse:/data \
#     --read-only --cap-drop ALL --security-opt no-new-privileges \
#     -e PULSE_AUTH_TOKEN=change-me pulse
#
# Runtime contents: /usr/local/bin/pulse, /etc/passwd + /etc/group (for
# the unprivileged user 65532), an empty /data volume, and in
# /usr/share/doc/pulse LICENSE and THIRD_PARTY_LICENSES (the notices of
# what is compiled into the binary: Blood's runtime and packages, glibc
# and the time zone database) with the text of the LGPL. No shell, no libc files, no package manager.
# The time zone database used by cron schedules is compiled into the binary.
# The only writable path is /data, so the container runs fine with
# --read-only.
#
# The image listens on 0.0.0.0 and therefore refuses to start without an auth
# token (anyone who can reach the port would control the server). Pass
# PULSE_AUTH_TOKEN, or mount a token file and set
# PULSE_AUTH_TOKEN_FILE. PULSE_INSECURE_NO_AUTH=true runs it without
# one; only do that on a network nobody else can reach.
#
# Use a new local data volume for bsqlite (schema 1002). Stop the server
# before taking a snapshot of the entire volume. See docs/operations.md.

# Builder: Debian, pinned by digest so that a re-pushed tag cannot change what
# gets built (Dependabot bumps it). Override with --build-arg BUILD_IMAGE=...
# (e.g. a registry mirror).
ARG BUILD_IMAGE=docker.io/library/debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

FROM ${BUILD_IMAGE} AS build
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

# clang and lld link the Blood binary. libc6-dev supplies the
# static glibc (see scripts/static-cc.sh); git fetches the packages of package.lock.
# hadolint ignore=DL3008
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates clang curl git libc6-dev lld \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# The compiler and the packages of package.lock in a layer of their own:
# fetched again only when those change.
COPY package.blood package.lock ./
COPY scripts/blood.sha256 scripts/install-blood.sh scripts/
ENV PATH="/root/.blood/bin:${PATH}"
RUN sh scripts/install-blood.sh

# BLOOD_CPU: Blood's default needs a CPU with AVX2.
ENV BLOOD_CPU=generic BLOOD_CC=/src/scripts/static-cc.sh

COPY scripts/static-cc.sh scripts/
COPY src ./src
RUN blood build -o /pulse \
 # Refuse to ship a binary that needs a dynamic loader or shared libraries.
 && if readelf --program-headers /pulse | grep -q INTERP \
       || readelf --dynamic /pulse | grep -q NEEDED; then \
      echo "pulse is not statically linked" >&2; exit 1; \
    fi \
 && /pulse --version \
 && install -D -m 0755 /pulse /rootfs/usr/local/bin/pulse \
 && install -d -m 0700 -o 65532 -g 65532 /rootfs/data \
 && install -d -m 0755 /rootfs/etc \
 && echo 'pulse:x:65532:65532:pulse:/data:/sbin/nologin' > /rootfs/etc/passwd \
 && echo 'pulse:x:65532:' > /rootfs/etc/group

COPY LICENSE ./
COPY scripts/third-party-licenses.sh scripts/
RUN install -D -m 0644 LICENSE /rootfs/usr/share/doc/pulse/LICENSE \
 && sh scripts/third-party-licenses.sh /rootfs/usr/share/doc/pulse/THIRD_PARTY_LICENSES

FROM scratch

ARG VERSION=dev
ARG REVISION=unknown
ARG CREATED
LABEL org.opencontainers.image.title="Pulse" \
      org.opencontainers.image.description="A single-node durable workflow engine written in Blood with bsqlite storage" \
      org.opencontainers.image.source="https://github.com/upamune/pulse" \
      org.opencontainers.image.documentation="https://github.com/upamune/pulse#readme" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}" \
      org.opencontainers.image.created="${CREATED}"

COPY --from=build /rootfs/ /

ENV PULSE_LISTEN=0.0.0.0:7777 \
    PULSE_DB=/data/pulse.db
USER 65532:65532
WORKDIR /data
VOLUME ["/data"]
EXPOSE 7777
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/pulse", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/pulse"]
CMD ["serve"]
