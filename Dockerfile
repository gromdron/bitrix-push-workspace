FROM rust:1.98-bookworm AS builder

WORKDIR /usr/src/push-server

RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive \
    apt-get install --no-install-recommends --assume-yes \
      protobuf-compiler \
 && rm -rf /var/lib/apt/lists/*

COPY . .

RUN cargo install --path . --locked

FROM debian:bookworm-slim

WORKDIR /usr/src/push-server

LABEL version="2.1.0" maintainer="Andrei Nikolaev <gromdron@yandex.ru>"

COPY --from=builder /usr/local/cargo/bin/bitrix-push-workspace /usr/local/bin/push-server

COPY --from=builder /usr/src/push-server/push_config.toml /usr/src/push-server/push_config.toml

CMD ["push-server"]
