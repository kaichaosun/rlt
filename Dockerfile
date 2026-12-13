FROM rust:1-slim-bookworm AS build

WORKDIR /app
RUN apt-get update && apt-get install --assume-yes pkg-config libssl-dev
COPY ./Cargo.lock ./Cargo.lock
COPY ./Cargo.toml ./Cargo.toml

ADD ./server ./server
ADD ./client ./client
ADD ./cli ./cli
RUN OPENSSL_NO_VENDOR=1 cargo build --release --locked


FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install --assume-yes --no-install-recommends libssl3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/target/release/localtunnel /usr/local/bin
