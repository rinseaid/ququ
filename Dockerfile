# QuQu: one service binary, plus git for the pushes and curl for the APIs.
# Build:  docker build -t ququ .
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM alpine:3
RUN apk add --no-cache git curl ca-certificates
COPY --from=build /src/target/release/ququ /usr/local/bin/ququ
WORKDIR /work
ENTRYPOINT ["ququ"]
