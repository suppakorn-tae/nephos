# Multi-stage image for the nephos server binary (NFR-05): Rust builder, then a slim runtime.
FROM rust:1.100-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p nephos

# Migrations are embedded in the binary (sqlx `migrate` feature, `sqlx::migrate!`),
# so no migrations directory needs to be copied into the runtime stage.
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --gid 10001 nephos \
    && useradd --uid 10001 --gid 10001 --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin nephos \
    && install -d -o nephos -g nephos -m 0750 /var/lib/nephos
COPY --from=build /src/target/release/nephos /usr/local/bin/nephos
USER 10001
ENV NEPHOS_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/nephos"]
CMD ["serve"]
