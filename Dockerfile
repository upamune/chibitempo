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
# the unprivileged user 65532), an empty /data volume, and the licenses in
# /usr/share/doc/chibitempo: LICENSE, THIRD_PARTY_LICENSES (the notices of the
# crates, the Rust standard library and the GNU C Library compiled into the
# binary), and LGPL-2.1 and glibc-copyright (the license and the copyright file
# of the statically linked glibc). No shell, no libc files, no package
# manager. The time zone database used by cron schedules is
# compiled into the binary. The only writable path is /data, so the container
# runs fine with --read-only.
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

# Builder: Debian + Rust (the release in rust-toolchain.toml, which CI and the
# release workflow build with), pinned by digest so that a re-pushed tag cannot
# change what gets built (bump tag and digest together; Renovate/Dependabot
# can do it). Override with --build-arg RUST_IMAGE=... (e.g. a registry mirror).
ARG RUST_IMAGE=docker.io/library/rust:1.94-slim-trixie@sha256:cf09adf8c3ebaba10779e5c23ff7fe4df4cccdab8a91f199b0c142c53fef3e1a

# The license notices, in a stage of their own: BuildKit builds it in
# parallel with the binary, and a new cargo-about release does not rebuild the
# dependencies below. cargo-about collects the notices of the crates compiled
# into the binary (default features, as built below; about.toml) from
# Cargo.toml and Cargo.lock alone, so they are regenerated only when the
# dependencies change. The script also records this image's Rust and glibc
# releases (the same as the build stage's) and copies glibc's license files.
FROM ${RUST_IMAGE} AS licenses
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
ARG CARGO_ABOUT_VERSION=0.9.2
RUN cargo install --locked --quiet cargo-about --version "${CARGO_ABOUT_VERSION}" --features cli
WORKDIR /src
COPY Cargo.toml Cargo.lock LICENSE about.toml about.hbs ./
COPY scripts/third-party-licenses.sh scripts/
RUN mkdir src \
 && echo 'fn main() {}' > src/main.rs \
 && : > src/lib.rs \
 && install -d -m 0755 /licenses \
 && sh scripts/third-party-licenses.sh /licenses/THIRD_PARTY_LICENSES \
 && install -m 0644 LICENSE /licenses/LICENSE

FROM ${RUST_IMAGE} AS build
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]

# cargo-auditable embeds the dependency list into the binary, so image
# scanners (Trivy, Grype, Syft) can report vulnerable crates in it.
ARG CARGO_AUDITABLE_VERSION=0.7.6
RUN cargo install --locked --quiet cargo-auditable --version "${CARGO_AUDITABLE_VERSION}"

# Static glibc rather than musl: the program never needs NSS (no DNS lookups,
# no user database), which is the one thing a static glibc cannot do, and
# glibc's allocator and string routines give about 1.8x the throughput of musl
# in tests/bench.rs. RUSTFLAGS only reach the target artifacts because
# --target is given explicitly (proc macros stay dynamic).
ARG TARGETARCH
ENV CARGO_TERM_COLOR=never \
    CARGO_NET_RETRY=10 \
    RUSTFLAGS="-C target-feature=+crt-static"
WORKDIR /src
RUN case "${TARGETARCH:-amd64}" in \
      amd64) echo x86_64-unknown-linux-gnu ;; \
      arm64) echo aarch64-unknown-linux-gnu ;; \
      *) echo "unsupported architecture: ${TARGETARCH}" >&2; exit 1 ;; \
    esac > /rust-target

# Dependencies first, in their own layer: rebuilt only when Cargo.toml or
# Cargo.lock change, not on every source edit.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
 && echo 'fn main() {}' > src/main.rs \
 && : > src/lib.rs \
 && cargo auditable build --release --locked --target "$(cat /rust-target)" \
 && rm -rf src

COPY build.rs ./
COPY src ./src
COPY ui ./ui
# The Claude Code skill is embedded in the binary (`chibitempo guide --skill`).
COPY skills ./skills
RUN target="$(cat /rust-target)" \
 # The placeholder crate above left fresh-looking artifacts behind.
 && cargo clean --release --target "${target}" --package chibitempo \
 && cargo auditable build --release --locked --target "${target}" \
 && bin="target/${target}/release/chibitempo" \
 # Refuse to ship a binary that needs a dynamic loader or shared libraries.
 && if readelf --program-headers "${bin}" | grep -q INTERP \
       || readelf --dynamic "${bin}" | grep -q NEEDED; then \
      echo "chibitempo is not statically linked" >&2; exit 1; \
    fi \
 && "${bin}" --version \
 && install -D -m 0755 "${bin}" /rootfs/usr/local/bin/chibitempo \
 && install -d -m 0700 -o 65532 -g 65532 /rootfs/data \
 && install -d -m 0755 /rootfs/etc \
 && echo 'chibitempo:x:65532:65532:chibitempo:/data:/sbin/nologin' > /rootfs/etc/passwd \
 && echo 'chibitempo:x:65532:' > /rootfs/etc/group
COPY --from=licenses /licenses/ /rootfs/usr/share/doc/chibitempo/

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

# MALLOC_ARENA_MAX: few malloc arenas, so that memory freed after a large
# request is reused instead of staying resident (the binary is statically
# linked glibc, like the release; chibitempo.service sets the same).
ENV CHIBITEMPO_LISTEN=0.0.0.0:7777 \
    CHIBITEMPO_DB=/data/chibitempo.db \
    MALLOC_ARENA_MAX=2
USER 65532:65532
WORKDIR /data
VOLUME ["/data"]
EXPOSE 7777
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/chibitempo", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/chibitempo"]
CMD ["serve"]
