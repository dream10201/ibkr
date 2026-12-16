FROM docker.io/library/rust:1-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/main.rs && cargo fetch --locked
COPY src/ src/
COPY web/ web/
RUN cargo build --release --locked

FROM docker.io/library/debian:trixie-slim
COPY --from=build /src/target/release/ibkr /usr/local/bin/ibkr
WORKDIR /data
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/ibkr"]
