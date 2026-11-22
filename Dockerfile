FROM rust:1.95-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY src ./src
RUN cargo build --release --package sisyphus

FROM debian:12-slim
WORKDIR /app
COPY --from=builder /src/target/release/sisyphus /app/sisyphus
ENTRYPOINT ["/app/sisyphus"]
