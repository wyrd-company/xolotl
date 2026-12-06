# syntax=docker/dockerfile:1
# The web UI is plain static files, so build it once on the build platform.
FROM --platform=$BUILDPLATFORM node:26-slim AS ui
WORKDIR /ui
COPY ui/package.json ui/pnpm-lock.yaml ./
# Node.js 25+ ships without corepack. Install the pnpm that package.json pins.
RUN npm install -g "$(node -p 'require("./package.json").packageManager.split("+")[0]')"
RUN --mount=type=cache,target=/root/.local/share/pnpm/store pnpm install --frozen-lockfile
COPY ui ./
RUN pnpm build

FROM rust:1.100-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations
COPY config.example.toml ./
# Embedded into the release binary.
COPY --from=ui /ui/dist ./ui/dist
RUN --mount=type=cache,id=cargo-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=cargo-target-${TARGETARCH},target=/src/target \
    cargo build --release --locked && cp target/release/xolotl /xolotl
# An empty data directory for the runtime image, which has no shell to create it.
RUN mkdir /data

# distroless/cc ships glibc and the CA bundle rustls-platform-verifier needs.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /xolotl /usr/local/bin/xolotl
# Owned by nonroot (65532) so a fresh named volume mounted here is writable.
COPY --from=build --chown=65532:65532 /data /data
# Two glibc malloc arenas, not one per thread: request bodies freed on another
# thread otherwise stay in their arena, and RSS keeps growing under load.
ENV XOLOTL_DATABASE=/data/xolotl.db \
    XOLOTL_LOG_FORMAT=json \
    MALLOC_ARENA_MAX=2
VOLUME ["/data"]
EXPOSE 8317
USER nonroot
ENTRYPOINT ["/usr/local/bin/xolotl"]
CMD ["serve", "--config", "/etc/xolotl/config.toml"]
