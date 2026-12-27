# Stage 1: Builder - compile the server binary in a full Rust toolchain.
# Pinned to 1.94: the `rerank-local` feature compiled in below needs it on
# amd64 (candle-core 0.11.1 uses AVX-512 intrinsics, #900). Earlier pins:
# 1.88 for the `time` dependency (task 00163), 1.85 before that.
FROM rust:1.94-slim-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY Cargo.toml Cargo.lock* build.rs version_resolve.rs cbindgen.toml ./
COPY src/ src/
# Phase 7 slice 1 promoted the storage-agnostic core into a `drevo-core`
# workspace member that `drevo` depends on (`pub use drevo_core::model`), so -
# unlike `drevo-py` below, which is copied only so the workspace manifest parses -
# its source is genuinely compiled into `drevo-server`. Copy the whole crate.
# `drevo-auth` (users, passwords, roles) is compiled in the same way.
# Locked by `tests/dockerfile_tests.rs::dockerfile_copies_every_workspace_member_dir`.
COPY drevo-core/ drevo-core/
COPY drevo-auth/ drevo-auth/
# Cargo parses every `[[bench]]` / `[[bin]]` / `[[test]]` declaration in
# Cargo.toml even when we ask it to build a single bin - the file must
# exist or the manifest fails to parse with:
#   error: can't find `<name>` bench at `benches/<name>.rs`
# Copying the bench sources costs ~tens of KB and is exercised purely
# by manifest parsing (we never run `cargo bench` in this stage).
# Locked by `tests/dockerfile_tests.rs::dockerfile_copies_every_cargo_manifest_target_dir`.
COPY benches/ benches/
# The `[[example]]` blocks (`rerank_latency`, #900) are parsed the same way.
COPY examples/ examples/
# Phase 16 task 00115 promoted the repo to a Cargo workspace with
# `drevo-py` as the second member. Cargo refuses to load *any* workspace
# manifest if a declared member's Cargo.toml is missing - even when the
# target being built (`--bin drevo-server`) does not depend on the
# member. Without this COPY, `cargo build` fails inside the container
# with:
#   error: failed to load manifest for workspace member `/build/drevo-py`
# The `drevo-py` source itself is never compiled in this stage -
# `cargo build --bin drevo-server` filters the dep graph to the server
# binary, so pyo3 / pythonize do not enter the build. The COPY is
# strictly for manifest parsing.
# Locked by `tests/dockerfile_tests.rs::dockerfile_copies_every_workspace_member_dir`.
COPY drevo-py/ drevo-py/

# The embedded Web UI (Phase 15 task 00092) is compiled INTO the binary via
# `include_str!("../static/web/…")` in src/web_ui.rs, so these assets must be in
# the build context or the release compile fails with "couldn't read
# static/web/styles.css" (task 00163).
COPY static/ static/

# Build only the server binary in release mode.
# cbindgen feature is excluded - no C header needed in the container.
#
# The compiled Cargo feature set is a build ARG. The deploy image ships the
# FULL server, INCLUDING `embeddings-proxy`, so the OpenAI-compatible
# `/v1/embeddings` endpoint (issue #217) is available out of the box - there is
# no point shipping a deploy image without its functionality. It stays
# runtime-gated (answers 503 until `DREVO_EMBEDDINGS_UPSTREAM` is configured), so
# nothing is forced on and the "opt-in at runtime" contract holds. The extra
# HTTP client uses pure-Rust `rustls` on the `ring` provider (no aws-lc-rs / no
# extra system deps). The optional HTTP body formats (CBOR / MessagePack, issue
# #581) and the binary write-ahead-log encodings (#582) are compiled in for the
# same reason and are likewise runtime-gated: they are used only once listed in
# `DREVO_HTTP_FORMATS` / set in `DREVO_WAL_FORMAT`. The gRPC API (#583) is
# compiled in and served only when `DREVO_GRPC_PORT` is set, and so is the Arrow
# Flight endpoint (#584) with `DREVO_FLIGHT_PORT`. User management (`auth`,
# #633) keeps the server's users in `<data dir>/security.json`, seeded from
# `DREVO_AUTH`. TLS (`bolt-tls`) serves HTTPS and `bolt+s://` once
# `DREVO_TLS_CERT` / `DREVO_TLS_KEY` name a certificate. Identity provider
# logins (`oidc`) take bearer tokens once `DREVO_OIDC_ISSUER` is set.
# Override to a lean build via:
#   docker build --build-arg CARGO_FEATURES="http" .
# (The Cargo library default stays dependency-free; this opinionated default is
# the deploy image only.) Locked by
# `tests/dockerfile_tests.rs::dockerfile_features_are_build_arg_overridable`.
ARG CARGO_FEATURES="http,embeddings-proxy,format-cbor,format-msgpack,wal-zstd,grpc,arrow-flight,auth,bolt-tls,oidc,encryption,rerank-local,embeddings-local,ner-local"
# The version the built server reports (`/`, `/status`, Bolt `server` agent,
# metrics). `.git` is excluded from the build context, so `build.rs` cannot run
# `git describe` here and would fall back to `CARGO_PKG_VERSION` (0.0.0, since the
# release flow keeps the version in the git tag, not Cargo.toml). `scripts/release.sh`
# passes `--build-arg DREVO_VERSION=<next>` so the deployed image reports the real
# released version. Locked by
# `tests/dockerfile_tests.rs::dockerfile_threads_the_version_build_arg`.
ARG DREVO_VERSION=""
ENV DREVO_VERSION=${DREVO_VERSION}
# Build metadata surfaced by `CALL drevo.info()` (issue #303). `.git` is excluded
# from the build context, so - like the version - the release flow passes these
# as build-args (`scripts/release.sh`); empty defaults resolve to `null` in
# `drevo.info()`.
ARG DREVO_GIT_SHA=""
ENV DREVO_GIT_SHA=${DREVO_GIT_SHA}
ARG DREVO_BUILD_DATE=""
ENV DREVO_BUILD_DATE=${DREVO_BUILD_DATE}
RUN cargo build --release --bin drevo-server \
        --no-default-features --features "${CARGO_FEATURES}"

# Stage 2: Runtime - minimal Debian image with just the binary
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        wget \
    && rm -rf /var/lib/apt/lists/*

# Create a non-root user for the server process
RUN groupadd --system drevo && \
    useradd --system --gid drevo --create-home drevo

# Data directory for the native-durable write-ahead log (`native.wal`)
RUN mkdir -p /data && chown drevo:drevo /data
VOLUME ["/data"]

COPY --from=builder /build/target/release/drevo-server /usr/local/bin/drevo-server

USER drevo

ENV DREVO_HOST=0.0.0.0
ENV DREVO_PORT=8080
ENV DREVO_DATA_DIR=/data
# Enable the Neo4j-compatible Bolt listener by default in the container
# (task 00163) so Neo4j drivers / Cypher tools can connect. It shares the same
# single drevo-server process + native-durable store as the HTTP API.
ENV DREVO_BOLT_PORT=7687
# glibc malloc keeps one arena per busy thread, and memory freed in them stays
# resident: deleting and rewriting a large graph left the process at twice
# the graph's size until a restart. Two arenas give it back.
ENV MALLOC_ARENA_MAX=2

EXPOSE 8080 7687

# Healthy once the store is open and Bolt accepts connections: GET /ready
# answers 503 with the startup step until then, and 503 again while the
# server shuts down. A large store can take minutes to open; failed probes in
# the start period do not count. With DREVO_TLS_CERT the port serves HTTPS.
HEALTHCHECK --interval=10s --timeout=5s --start-period=10m --retries=3 \
    CMD wget -qO /dev/null --no-check-certificate "http${DREVO_TLS_CERT:+s}://127.0.0.1:${DREVO_PORT:-8080}/ready" || exit 1

# Use exec form so the binary receives SIGTERM directly from Docker
ENTRYPOINT ["drevo-server"]
