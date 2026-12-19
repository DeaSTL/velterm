# syntax=docker/dockerfile:1
FROM rust:1-slim AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/core crates/core
COPY crates/peer crates/peer
# Workspace members stubbed so cargo resolves only core + peer cleanly
RUN sed -i '/"crates\/daemon"/d; /"crates\/ui"/d; /"crates\/ctl"/d; /vellum =/d' Cargo.toml \
 && cargo build --release -p velterm-peer

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder /src/target/release/velterm-peer /usr/local/bin/velterm-peer
ENV VELTERM_PEER_LISTEN=0.0.0.0:7680
EXPOSE 7680
ENTRYPOINT ["/usr/local/bin/velterm-peer"]
