# Hermex — native Rust image.
#
# Multi-stage: a Rust builder compiles the locked binary, the runtime image is
# distroless and runs as nonroot. No profile, config.yaml, credentials, or
# build toolchain is copied into the final image.
#
#   docker build -t hermex .
#   docker run --rm -v hermex-data:/data hermex --version
#
# The image embeds no profile: mount HERMEX_HOME (default
# /home/nonroot/.hermex) to persist a profile across containers.

FROM rust:1.99-bookworm AS builder
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets

RUN cargo build --release --locked --bin hermes-agent-rs

FROM gcr.io/distroless/cc-debian12:nonroot

COPY --from=builder /src/target/release/hermes-agent-rs /usr/local/bin/hermex
COPY --from=builder /src/target/release/hermes-agent-rs /usr/local/bin/hermes-agent-rs

ENV HOME=/home/nonroot
ENV HERMEX_HOME=/home/nonroot/.hermex

USER nonroot:nonroot
VOLUME ["/home/nonroot/.hermex"]

HEALTHCHECK --interval=30s --timeout=10s --start-period=20s --retries=3 CMD ["/usr/local/bin/hermex", "status"]

ENTRYPOINT ["/usr/local/bin/hermex"]
CMD ["gateway", "run"]
