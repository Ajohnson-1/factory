# Agent runner for Node.js repos (config/repos.toml names the runner image per
# repo): node 22 + git + the omp agent binary, baked. Staged build:
#   cp ~/.local/bin/omp images/runner-node/.omp-binary
#   docker build -t factory-runner-node:local images/runner-node
#   (or: make runner-node)
# Mirror of images/runner-rust for JS repos (discord-bot): the repo gates
# (`npm ci`, `npm test`) run inside this image. npm reaches the registry
# through the repo's `registries` egress allowlist (registry.npmjs.org);
# python3 is absent on purpose — the discord-bot gates do not need it.
ARG NODE_IMAGE=node:22-bookworm-slim@sha256:de170b39439eb0e5a3444ad7d60b015614a381e10fecae2e30ec9e735122f38d
FROM ${NODE_IMAGE}
RUN apt-get update \
	&& apt-get install -y --no-install-recommends git ripgrep \
	&& rm -rf /var/lib/apt/lists/*
COPY .omp-binary /usr/local/bin/omp
RUN chmod +x /usr/local/bin/omp && sha256sum /usr/local/bin/omp && omp --version
ENTRYPOINT ["omp"]
