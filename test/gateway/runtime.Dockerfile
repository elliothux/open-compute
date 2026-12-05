FROM rust:1.100.1-bookworm@sha256:49b7b30d7c9511319995d1d5f6ad7a1859588064d6d8cb67dac487c548d71d86 AS build

RUN apt-get update && apt-get install -y --no-install-recommends clang cmake pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
ENV OPEN_COMPUTE_BUILD_WORKERD_ARCHIVE=/src/.temp/runtime-inputs/workerd/workerd-linux-64.gz
ENV OPEN_COMPUTE_BUILD_CADDY=/src/.temp/runtime-inputs/caddy/caddy
RUN cargo build --locked -p open-compute-service --bin ocd

FROM ubuntu:24.04@sha256:008173c23f95b170204355c12626cb5a965d779a7e1283b09e9cffbb1bf33ca3
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libgcc-s1 passwd procps \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/debug/ocd /usr/local/bin/ocd
COPY test/gateway/runtime-smoke.sh /usr/local/bin/gateway-smoke
RUN useradd --create-home --uid 10001 ocd
USER ocd
ENV HOME=/home/ocd
RUN --network=none sh /usr/local/bin/gateway-smoke /usr/local/bin/ocd
