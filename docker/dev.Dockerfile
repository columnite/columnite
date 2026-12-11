# SPDX-License-Identifier: AGPL-3.0-only
#
# Linux test environment for the io_uring backend (ADR 0011).
#
# Everything is pinned: the base image by digest (the multi-arch index of
# rust:1.98.1-bookworm, matching rust-toolchain.toml), the test tools by
# version and SHA-256. To upgrade, change a version and its checksums
# together.

FROM rust:1.98.1-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e

ARG TARGETARCH
ARG NEXTEST=0.9.152
ARG LLVM_COV=0.9.4
RUN set -eu; \
    case "$TARGETARCH" in \
      arm64) triple=aarch64-unknown-linux-gnu; \
             nextest_sum=ca1f81a5b86533eb45ab97e0064aa88e925e53aab9a698ca6331a7cad1f85f07; \
             cov_sum=ec696360f94e7fca7ab941f4ac234edb5e6172c3132eff7fd6458b240f8d22b9 ;; \
      amd64) triple=x86_64-unknown-linux-gnu; \
             nextest_sum=d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a; \
             cov_sum=d01fe75620737e7319bedcee93cd3a44d312ed0c0702cff6d4ea3e1a1f98b482 ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    cd /tmp; \
    curl -fsSLo nextest.tgz "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-$NEXTEST/cargo-nextest-$NEXTEST-$triple.tar.gz"; \
    curl -fsSLo llvm-cov.tgz "https://github.com/taiki-e/cargo-llvm-cov/releases/download/v$LLVM_COV/cargo-llvm-cov-$triple.tar.gz"; \
    printf '%s  nextest.tgz\n%s  llvm-cov.tgz\n' "$nextest_sum" "$cov_sum" | sha256sum -c -; \
    tar zxf nextest.tgz -C /usr/local/cargo/bin; \
    tar zxf llvm-cov.tgz -C /usr/local/cargo/bin; \
    rm nextest.tgz llvm-cov.tgz

COPY rust-toolchain.toml /tmp/toolchain/
RUN cd /tmp/toolchain && rustup toolchain install

WORKDIR /work
ENV CARGO_TARGET_DIR=/target \
    COLUMNITE_TEST_DIR=/target/columnite-test
