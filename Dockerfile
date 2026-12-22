# syntax=docker/dockerfile:1.7

ARG RUST_VERSION=1.100.0

# libstylus.so, built from Chaintable/nitro and published as a COPY-only image.
ARG LIBSTYLUS_REV=v3.11.1-ct.5

FROM public.ecr.aws/b2h7a5c4/chaintable/libstylus:${LIBSTYLUS_REV} AS libstylus

FROM rust:${RUST_VERSION}-bookworm AS chef

RUN apt-get update && apt-get install -y --no-install-recommends \
        libclang-dev \
        protobuf-compiler \
        lld \
        clang \
        ca-certificates \
        curl \
        xz-utils \
    && rm -rf /var/lib/apt/lists/* \
    && arch="$(uname -m)" \
    && case "${arch}" in \
        x86_64) sha256="aca691abfbfbbe00d482e0ed2249eec3091b65e96a0ce92947fb5b254d48b16d" ;; \
        aarch64) sha256="cd59b90fce5fa84c4189648fec33404ec5491791eebdb812df5e7fca8336408d" ;; \
        *) echo "unsupported arch: ${arch}" >&2; exit 1 ;; \
    esac \
    && curl -fsSL "https://github.com/LukeMathWalker/cargo-chef/releases/download/v0.1.78/cargo-chef-${arch}-unknown-linux-musl.tar.xz" -o /tmp/cargo-chef.tar.xz \
    && echo "${sha256}  /tmp/cargo-chef.tar.xz" | sha256sum -c - \
    && mkdir -p /usr/local/cargo/bin \
    && tar -xJf /tmp/cargo-chef.tar.xz -C /usr/local/cargo/bin --strip-components=1 "cargo-chef-${arch}-unknown-linux-musl/cargo-chef" \
    && chmod +x /usr/local/cargo/bin/cargo-chef \
    && rm -f /tmp/cargo-chef.tar.xz \
    && cargo chef --version

WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY .cargo ./.cargo
COPY bin ./bin
COPY crates ./crates
COPY vendor ./vendor

RUN cargo chef prepare --recipe-path recipe.json

# amd64 按 x86-64-v3（Haswell 及以后，含 AVX2/BMI2）加 pclmulqdq 编译，同 reth 官方镜像；librocksdb-sys 也据此给 RocksDB 加 -mavx2/-mpclmul。
# arm64 按 neoverse-n1（Graviton2）编译：LSE 原子指令、crc、aes、sha2 等，Graviton2/3/4 都能跑。server-deps、stylus-deps、stylus-tests 和 builder 都继承这里的 RUSTFLAGS，依赖缓存和最终构建用同一组参数。
FROM chef AS cpu-amd64
ENV CPU_RUSTFLAGS="-C target-cpu=x86-64-v3 -C target-feature=+pclmulqdq"

FROM chef AS cpu-arm64
ENV CPU_RUSTFLAGS="-C target-cpu=neoverse-n1"

# BuildKit sets TARGETARCH (amd64 / arm64) for FROM; declaring `ARG TARGETARCH` above would blank it.
FROM cpu-${TARGETARCH} AS common

# lld 加速链接；force-frame-pointers 供 pprof 栈展开使用。
# debuginfo 走 Cargo.toml 的 profile.release.debug="line-tables-only"，链接时用 zlib 压缩调试段且不再 strip，
# RUST_BACKTRACE / panic / pprof 都能拿到 file:line。backtrace crate 默认只能解 zlib（miniz_oxide），不能用 zstd。
# CXXFLAGS：RocksDB 为每个 SST 缓存预处理好的 ZSTD 字典（ROCKSDB_ZSTD_DDICT），同 .cargo/config.toml。
ENV RUSTFLAGS="-C force-frame-pointers=yes -C link-arg=-fuse-ld=lld -C link-arg=-Wl,--compress-debug-sections=zlib --cfg tokio_unstable ${CPU_RUSTFLAGS}" \
    CXXFLAGS="-DZSTD_STATIC_LINKING_ONLY" \
    CARGO_INCREMENTAL=0 \
    CARGO_TERM_COLOR=never

WORKDIR /app

FROM common AS server-deps

COPY --from=planner /app/recipe.json recipe.json
COPY .cargo ./.cargo
COPY vendor ./vendor

# 关键：不用 --mount=type=cache。
# cargo-chef 的 layer cache 模式依赖 target/ 存在 layer 文件系统里，
# cache-to type=gha,mode=max 能完整持久化 layer，cross-runner 恢复。
# cache mount 是 daemon-local，不跨 runner（moby/buildkit#1512），在这个场景反而绕过了 layer cache。
# 只 cook leafage-evm：不编 leafage-bench 和 dev-dependencies，feature 组合也和下面 cargo build 一致，依赖不会被重编。
RUN cargo chef cook --release --locked -p leafage-evm --recipe-path recipe.json

FROM common AS stylus-deps

COPY --from=planner /app/recipe.json recipe.json
COPY .cargo ./.cargo
COPY vendor ./vendor

RUN cargo chef cook --release --locked --tests -p leafage-evm-chains --recipe-path recipe.json

FROM stylus-deps AS stylus-tests

COPY Cargo.toml Cargo.lock ./
COPY .cargo ./.cargo
COPY bin ./bin
COPY crates ./crates
COPY vendor ./vendor
COPY --from=libstylus /libstylus.so /usr/local/lib/libstylus.so

ENV LEAFAGE_ARB_STYLUS_LIB=/usr/local/lib/libstylus.so

RUN cargo test --release --locked -p leafage-evm-chains --lib \
    && cargo test --release --locked -p leafage-evm-chains --lib -- \
        --ignored --test-threads=1

FROM server-deps AS builder

COPY Cargo.toml Cargo.lock ./
COPY .cargo ./.cargo
COPY bin ./bin
COPY crates ./crates
COPY vendor ./vendor

# 源码改动但 recipe 没变时，上面 server-deps 那层命中缓存 → target/ 里 deps 已齐全。
# 这个 RUN 只重编 workspace crates 的增量。
RUN cargo build --release --locked -p leafage-evm \
    && mkdir -p /out \
    && cp /app/target/release/leafage-evm /out/leafage-evm

FROM ubuntu:24.04 AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /out/leafage-evm /usr/local/bin/leafage-evm

# The native Stylus runtime, dlopened on the first Stylus call. If it is missing
# or cannot be loaded, only Arbitrum Stylus execution fails with a node error.
COPY --from=libstylus /libstylus.so /usr/local/lib/libstylus.so

ENV RUST_LOG=info \
    LEAFAGE_ARB_STYLUS_LIB=/usr/local/lib/libstylus.so \
    MALLOC_CONF="narenas:16,dirty_decay_ms:3000"

ENTRYPOINT ["/usr/local/bin/leafage-evm"]
