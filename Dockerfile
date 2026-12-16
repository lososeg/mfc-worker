FROM rust:1.93-bookworm AS build

WORKDIR /src/mfc-worker
COPY Cargo.toml Cargo.lock ./
COPY build.rs ./
COPY protocol/Cargo.toml ./protocol/Cargo.toml
COPY protocol/src/ ./protocol/src/
COPY src/ ./src/
RUN cargo build --locked --release --bin mfc-worker

FROM debian:bookworm-slim

COPY --from=build /src/mfc-worker/target/release/mfc-worker /usr/local/bin/mfc-worker
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/mfc-worker"]
