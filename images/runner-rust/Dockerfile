# Agent runner for Rust repos (config/repos.toml names the runner image per
# repo): cargo toolchain + git + the omp agent binary, baked. Staged build:
#   cp ~/.local/bin/omp images/runner-rust/.omp-binary
#   docker build -t factory-runner-rust:local images/runner-rust
# Task containers start from this image with ONLY their worktree mounted and
# env scrubbed to the registry allowlist (docs/specs/11A).
ARG RUST_IMAGE=rust:1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc
FROM ${RUST_IMAGE}
RUN apt-get update \
	&& apt-get install -y --no-install-recommends git ca-certificates ripgrep python3 \
	&& rm -rf /var/lib/apt/lists/*
# Repo gates (`cargo fmt --check`, `cargo clippy -D warnings`) run inside this
# image — rust:slim ships without the components. python3 rides along for the
# CI-repro commands the M3 fix packet replays (`repos.toml` `ci_repro`, e.g.
# DiscordMod's `python3 scripts/check_floorplan.py` floorplan gate).
RUN rustup component add rustfmt clippy
COPY .omp-binary /usr/local/bin/omp
RUN chmod +x /usr/local/bin/omp && sha256sum /usr/local/bin/omp && omp --version
ENTRYPOINT ["omp"]
