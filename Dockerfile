# syntax=docker/dockerfile:1

# ---- build stage: Alpine (musl) ----
FROM rust:1.97-alpine AS build
# BoringSSL (via wreq) needs cmake/perl/clang (bindgen) + git to build.
RUN apk add --no-cache build-base musl-dev cmake perl clang clang22-libclang git
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# bindgen (used by btls-sys) dlopens libclang at build time, which fails in a
# fully-static musl binary; link against musl/libgcc dynamically instead.
ENV RUSTFLAGS="-C target-feature=-crt-static"
RUN cargo build --release --locked \
    && strip target/release/gra

# ---- runtime stage: minimal Alpine ----
FROM alpine:3.24
RUN apk add --no-cache ca-certificates-bundle libgcc libstdc++ tzdata \
    && addgroup -S -g 10001 gra \
    && adduser -S -D -u 10001 -G gra gra \
    && mkdir -p /data \
    && chown gra:gra /data
COPY --from=build /build/target/release/gra /usr/local/bin/gra
USER gra
VOLUME ["/data"]
ENV GRA_DB_PATH=/data/gra.db
ENTRYPOINT ["gra"]
