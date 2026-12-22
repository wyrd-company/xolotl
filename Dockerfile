# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
# The web UI is plain static files, so build it once on the build platform.
FROM --platform=$BUILDPLATFORM node:26-slim@sha256:a74d637856659a6f5bb7e8e815a0c9c0be1901711ae0d0279c1e8a53e8d0c27e AS ui
WORKDIR /ui
COPY ui/package.json ui/pnpm-lock.yaml ./
# Node.js 25+ ships without corepack. Install the pnpm that package.json pins.
RUN npm install -g "$(node -p 'require("./package.json").packageManager.split("+")[0]')"
RUN --mount=type=cache,target=/root/.local/share/pnpm/store pnpm install --frozen-lockfile
COPY ui ./
RUN pnpm build

FROM rust:1.100-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS build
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
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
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
