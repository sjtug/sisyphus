FROM rust:1.95-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY crates/sisyphus-schema ./crates/sisyphus-schema
RUN cargo build --release --locked --package sisyphus

FROM debian:12-slim
COPY --from=builder /src/target/release/sisyphus /usr/local/bin/sisyphus
ENTRYPOINT ["/usr/local/bin/sisyphus"]
