FROM rust:1-slim-bookworm AS build
WORKDIR /w
COPY . .
RUN cargo build --release --workspace

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
	&& apt-get install -y --no-install-recommends git ca-certificates \
	&& rm -rf /var/lib/apt/lists/*
COPY --from=build /w/target/release/factory /usr/local/bin/factory
ENTRYPOINT ["/usr/local/bin/factory"]
