# The factory daemon + cli runtime. The binary is compiled in-container
# against the shared target volume (`make release-bin`); this image ships
# ONLY the artifact — no toolchain, no build stage. The multi-stage build
# committed a multi-GB build layer per rebuild; the host disk is finite and
# the target volume already is the build cache.
ARG BASE_IMAGE=debian:bookworm-slim
FROM ${BASE_IMAGE}
# docker-cli: task containers are launched as siblings on the mounted socket;
# openssh-client: git push over the deploy key (11A §3).
RUN apt-get update \
	&& apt-get install -y --no-install-recommends git ca-certificates docker.io openssh-client \
	&& rm -rf /var/lib/apt/lists/*
COPY .docker-bin/factory /usr/local/bin/factory
# Stage prompts + repo registry travel with the binary (policy outside the worktree).
COPY prompts /opt/factory/prompts
COPY config /opt/factory/config
ENTRYPOINT ["/usr/local/bin/factory"]
