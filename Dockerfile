# syntax=docker/dockerfile:1
# Fully static (musl) build of the server in a scratch-sized image.
#
# The image listens on 0.0.0.0 and therefore refuses to start without an auth
# token (anyone who can reach the port would control the server):
#
#   docker run -p 127.0.0.1:7777:7777 -v chibitempo:/data \
#     -e CHIBITEMPO_AUTH_TOKEN=... chibitempo
#
# or mount a token file and set CHIBITEMPO_AUTH_TOKEN_FILE. Setting
# CHIBITEMPO_INSECURE_NO_AUTH=true runs it without one; only do that on a
# network nobody else can reach.
#
# Restore a backup with the container stopped (never copy it over the file):
#
#   docker run --rm -v chibitempo:/data -v "$PWD":/backup chibitempo \
#     restore /backup/chibitempo-backup.db

# The builder is pinned by digest (tag kept for readability) so that a
# re-pushed tag cannot change what gets built; bump both together.
FROM rust:1-alpine@sha256:7cc1c22d77d9432f7fe012a70e6d3e555af54c2a6832700ed7d553f1769ae89f AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY ui ./ui
RUN cargo build --release --locked && mkdir -p /data

FROM scratch
COPY --from=build /src/target/release/chibitempo /chibitempo
COPY --from=build --chown=65532:65532 /data /data
ENV CHIBITEMPO_LISTEN=0.0.0.0:7777 \
    CHIBITEMPO_DB=/data/chibitempo.db
VOLUME ["/data"]
EXPOSE 7777
USER 65532:65532
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/chibitempo", "healthcheck"]
ENTRYPOINT ["/chibitempo"]
CMD ["serve"]
