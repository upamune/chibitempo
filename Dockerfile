# syntax=docker/dockerfile:1
#
# chibitempo server image: one statically linked binary on an empty base.
#
#   docker build -t chibitempo .
#   docker run -d --name chibitempo -p 127.0.0.1:7777:7777 -v chibitempo:/data \
#     --read-only --cap-drop ALL --security-opt no-new-privileges \
#     -e CHIBITEMPO_AUTH_TOKEN=change-me chibitempo
#
# Runtime contents: /usr/local/bin/chibitempo, /etc/passwd + /etc/group (for
# the unprivileged user 65532), an empty /data volume, and in
# /usr/share/doc/chibitempo LICENSE and THIRD_PARTY_LICENSES (the notices of
# what is compiled into the binary: Blood's runtime and packages, glibc, SQLite
# and the time zone database) with the text of the LGPL. No shell, no libc files, no package manager.
# The time zone database used by cron schedules is compiled into the binary.
# The only writable path is /data, so the container runs fine with
# --read-only.
#
# The image listens on 0.0.0.0 and therefore refuses to start without an auth
# token (anyone who can reach the port would control the server). Pass
# CHIBITEMPO_AUTH_TOKEN, or mount a token file and set
# CHIBITEMPO_AUTH_TOKEN_FILE. CHIBITEMPO_INSECURE_NO_AUTH=true runs it without
# one; only do that on a network nobody else can reach.
#
# Back up while running:
#   docker exec chibitempo chibitempo backup --db /data/chibitempo.db /data/backup.db
# Restore with the container stopped (never copy a file over the database);
# a backup brought in from the host must be readable by uid 65532:
#   docker run --rm -v chibitempo:/data chibitempo \
#     restore --db /data/chibitempo.db /data/backup.db

# Builder: Debian, pinned by digest so that a re-pushed tag cannot change what
# gets built (Dependabot bumps it). Override with --build-arg BUILD_IMAGE=...
# (e.g. a registry mirror).
ARG BUILD_IMAGE=docker.io/library/debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

FROM ${BUILD_IMAGE} AS build
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

# clang and lld link what Blood compiles and build SQLite; libc6-dev has the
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

# SQLite takes longer to compile than all the rest. An empty program with the
# same package.blood leaves it in the cache of scripts/cc.sh, in a layer that
# changes of src/ do not touch. Blood's own state (v1/ws) goes: it renames
# directories, which overlayfs refuses for those of an earlier layer.
COPY vendor ./vendor
COPY scripts/cc.sh scripts/static-cc.sh scripts/
RUN mkdir src \
 && printf 'namespace chibitempo\n\nfn main() {}\n' > src/main.blood \
 && blood build -o /tmp/empty \
 && rm -r src /tmp/empty /root/.cache/blood/v1/ws

COPY src ./src
RUN blood build -o /chibitempo \
 # Refuse to ship a binary that needs a dynamic loader or shared libraries.
 && if readelf --program-headers /chibitempo | grep -q INTERP \
       || readelf --dynamic /chibitempo | grep -q NEEDED; then \
      echo "chibitempo is not statically linked" >&2; exit 1; \
    fi \
 && /chibitempo --version \
 && install -D -m 0755 /chibitempo /rootfs/usr/local/bin/chibitempo \
 && install -d -m 0700 -o 65532 -g 65532 /rootfs/data \
 && install -d -m 0755 /rootfs/etc \
 && echo 'chibitempo:x:65532:65532:chibitempo:/data:/sbin/nologin' > /rootfs/etc/passwd \
 && echo 'chibitempo:x:65532:' > /rootfs/etc/group

COPY LICENSE ./
COPY scripts/third-party-licenses.sh scripts/
RUN install -D -m 0644 LICENSE /rootfs/usr/share/doc/chibitempo/LICENSE \
 && sh scripts/third-party-licenses.sh /rootfs/usr/share/doc/chibitempo/THIRD_PARTY_LICENSES

FROM scratch

ARG VERSION=dev
ARG REVISION=unknown
ARG CREATED
LABEL org.opencontainers.image.title="chibitempo" \
      org.opencontainers.image.description="A tiny, single-node durable execution engine backed by SQLite" \
      org.opencontainers.image.source="https://github.com/upamune/chibitempo" \
      org.opencontainers.image.documentation="https://github.com/upamune/chibitempo#readme" \
      org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}" \
      org.opencontainers.image.created="${CREATED}"

COPY --from=build /rootfs/ /

ENV CHIBITEMPO_LISTEN=0.0.0.0:7777 \
    CHIBITEMPO_DB=/data/chibitempo.db
USER 65532:65532
WORKDIR /data
VOLUME ["/data"]
EXPOSE 7777
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/chibitempo", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/chibitempo"]
CMD ["serve"]
