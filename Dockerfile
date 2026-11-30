# syntax=docker/dockerfile:1
#
# Multi-arch build (linux/amd64 + linux/arm64) without emulation: the build
# stage always runs on the builder's native platform and cross-compiles a
# static musl binary for $TARGETPLATFORM using tonistiigi/xx. The runtime
# stage has no RUN steps, so no QEMU is needed for either architecture.
#
#   docker buildx build --platform linux/amd64,linux/arm64 -t doodkin/tinylb:X.Y.Z --push .

FROM --platform=$BUILDPLATFORM tonistiigi/xx:1.6.1 AS xx

FROM --platform=$BUILDPLATFORM rust:1.83-alpine AS build
COPY --from=xx / /
RUN apk add --no-cache clang lld musl-dev file
ARG TARGETPLATFORM
RUN xx-apk add --no-cache musl-dev gcc
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN xx-cargo build --release --locked \
 && OUT=target/$(xx-cargo --print-target-triple)/release/tinylb \
 && xx-verify --static "$OUT" \
 && cp "$OUT" /tinylb

FROM alpine:3.20
# alpine's base image already includes the CA bundle (ca-certificates-bundle).
COPY --from=build /tinylb /usr/local/bin/tinylb
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/tinylb"]
CMD ["/etc/tinylb/lb.toml"]
