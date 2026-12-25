# Keep the actual Linux x86_64 release ABI below Ubuntu 22.04's glibc 2.35.
# The host can remain a supported GitHub Ubuntu 24.04 runner; no deprecated
# runner image or production machine is needed. Both amd64 image manifests
# are explicitly pinned; apt fetches distribution-signed security updates.
FROM rust:1.92.0-slim-bookworm@sha256:bde68fd7fcfddd031989211a8f565421857aed3bac848f9c429a98d8da7bae31 AS rust-toolchain
RUN rustup component add --toolchain 1.92.0 rustfmt clippy && \
    test -x /usr/local/rustup/toolchains/1.92.0-x86_64-unknown-linux-gnu/bin/rustc

FROM ubuntu:22.04@sha256:9040fa528ca1bf83869d9572c53fa2047335e980ac5606774b369d3363d97591 AS runtime
RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends libstdc++6 libgcc-s1 ca-certificates && \
    rm -rf /var/lib/apt/lists/*

FROM runtime AS builder
RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends build-essential cmake clang libclang-dev pkg-config git && \
    rm -rf /var/lib/apt/lists/*
COPY --from=rust-toolchain /usr/local/rustup/toolchains/1.92.0-x86_64-unknown-linux-gnu /opt/rust
ENV PATH="/opt/rust/bin:$PATH"
RUN rustc --version && cargo --version && ldd --version | head -n 1 && g++ --version | head -n 1
