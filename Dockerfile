FROM rust:1-slim-bookworm AS build
WORKDIR /w
COPY . .
RUN cargo build --release --workspace

FROM debian:bookworm-slim AS runtime
# docker-cli: task containers are launched as siblings on the mounted socket;
# openssh-client: git push over the deploy key (11A §3).
RUN apt-get update \
	&& apt-get install -y --no-install-recommends git ca-certificates docker.io openssh-client \
	&& rm -rf /var/lib/apt/lists/*
COPY --from=build /w/target/release/factory /usr/local/bin/factory
# Stage prompts + repo registry travel with the binary (policy outside the worktree).
COPY prompts /opt/factory/prompts
COPY config /opt/factory/config
ENTRYPOINT ["/usr/local/bin/factory"]
