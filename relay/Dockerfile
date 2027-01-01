FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM scratch
COPY --from=build /src/target/release/tj-relay /tj-relay
USER 65534:65534
ENTRYPOINT ["/tj-relay"]
