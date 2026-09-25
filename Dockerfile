# syntax=docker/dockerfile:1
# Fully static (musl) build of the server in a scratch-sized image.

FROM rust:1-alpine AS build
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
