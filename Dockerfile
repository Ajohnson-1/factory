# The factory daemon + cli runtime. The binary is compiled in-container
# against the shared target volume (`make release-bin`); this image ships
# ONLY the artifact — no toolchain, no build stage. The multi-stage build
# committed a multi-GB build layer per rebuild; the host disk is finite and
# the target volume already is the build cache.
ARG BASE_IMAGE=debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
FROM ${BASE_IMAGE}
# docker-cli: task containers are launched as siblings on the mounted socket;
# openssh-client: git push over the deploy key (11A §3); iptables+nftables+
# iproute2: the daemon installs the FACTORY-Egress nft rules for the M4 egress
# firewall (factory-exec/egress.rs; the nftables package also carries the
# nft-CLI fallback, iproute2 the netns inspection the exit runs use).
RUN apt-get update \
	&& apt-get install -y --no-install-recommends git ca-certificates docker.io openssh-client iptables nftables iproute2 \
	&& rm -rf /var/lib/apt/lists/*
# Host-uid entry (2026-12-19): the repo gates run as 1000:996 (Makefile
# CARGO -u); the daemon/foreman/bridge stay ROOT (the egress-chain sync
# needs netfilter — runc clears CapEff for non-root users; see compose).
# The entry keeps the image consistent for any non-root run and costs
# nothing. Direct appends, not useradd/groupadd: bookworm-slim's
# docker.io package already owns a 'docker' group at a different gid, and
# useradd refuses a -g gid with no group entry. Guarded + deterministic.
RUN getent group 996 >/dev/null 2>&1 || printf 'hostdocker:x:996:\n' >> /etc/group; \
	getent passwd 1000 >/dev/null 2>&1 || printf 'factory:x:1000:996:factory:/home/factory:/bin/sh\n' >> /etc/passwd
COPY .docker-bin/factory /usr/local/bin/factory
# Stage prompts + repo registry travel with the binary (policy outside the worktree).
COPY prompts /opt/factory/prompts
COPY config /opt/factory/config
ENTRYPOINT ["/usr/local/bin/factory"]
