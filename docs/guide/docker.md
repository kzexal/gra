# Docker

The published image is `ghcr.io/maxylev/gra` (multi-arch: `linux/amd64`,
`linux/arm64`). It packages the release binary on a minimal Alpine base —
nothing but CA certificates, libgcc/libstdc++, tzdata and a non-root user at
runtime. The binary is ~9 MB.

## Run

```sh
docker run -d --name gra \
  -v "$PWD/data:/data" \
  -e GRA_BOT_TOKEN="123456:..." \
  --restart unless-stopped \
  ghcr.io/maxylev/gra:latest
```

The container runs as uid `10001`; the image pre-creates `/data` owned by
that user. If you mount a host directory, make it writable:

```sh
chown -R 10001 data      # or: chmod -R a+w data
```

## Config file

Mount a `gra.toml` instead of environment variables:

```sh
docker run -d --name gra \
  -v "$PWD/gra.toml:/gra.toml:ro" \
  -v "$PWD/data:/data" \
  ghcr.io/maxylev/gra:latest
```

## Admin commands

The same image is a full CLI:

```sh
docker run --rm -v "$PWD/data:/data" ghcr.io/maxylev/gra:latest doctor --cookies ...
docker run --rm -v "$PWD/data:/data" ghcr.io/maxylev/gra:latest global list
```

## Build locally

```sh
docker build -t gra:local .
```

Requires Docker BuildKit (default). The build stage uses
`rust:1.97-alpine` with musl, cmake/perl/clang (BoringSSL, via the
`instagram` crate's `wreq` HTTP stack) and links against musl dynamically
(`RUSTFLAGS="-C target-feature=-crt-static"`).
