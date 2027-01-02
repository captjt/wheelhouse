# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
#
# A workspace hub (wh serve --workspace) in a container, for a Linux box or
# VM on your tailnet (docs/teams.md). From the repo's root:
#
#   docker build -f examples/workspace/Dockerfile -t wheelhouse-workspace .
#   docker run -d --name wheelhouse-workspace --restart unless-stopped \
#     --read-only --tmpfs /tmp:rw,noexec,nosuid,nodev,size=16m \
#     --cap-drop ALL --security-opt no-new-privileges:true \
#     -p 127.0.0.1:7700:7700 -v wheelhouse-workspace:/var/lib/wheelhouse-workspace \
#     wheelhouse-workspace
#   tailscale serve --bg 7700
#   docker logs wheelhouse-workspace     # the setup code, for wh team create
#
# It listens inside the container on 0.0.0.0:7700, published only on the
# host's loopback, where tailscale serve reaches it. Every request still
# needs a member's Tailscale login and key. (If the host's Tailscale runs
# in userspace mode, publish on 127.0.0.2 and serve that instead:
# docs/teams-gcp.md says why.)
#
# What it is, and why:
# - Every base image is pinned by digest, so a build uses exactly these.
#   To move to newer ones: docker buildx imagetools inspect IMAGE:TAG.
# - Only what the binary is built from goes into the build (Cargo files,
#   src, and the briefs, guides and skill it embeds), never the whole
#   checkout.
# - wh is built on Debian Trixie (glibc + libstdc++, required by ort-sys)
#   and runs on gcr.io/distroless/cc-debian13:nonroot: glibc, libstdc++,
#   CA certificates, tzdata and a passwd entry, with no shell and no
#   package manager. The build verifies via readelf that every NEEDED
#   shared library is in distroless/cc-debian13's standard runtime set.
#   It runs as uid 65532 (nonroot), never root. It writes only its state
#   and SQLite's temporary files (a small tmpfs at /tmp), so it runs with
#   --read-only and every capability dropped.
# - wh handles SIGTERM itself, so docker stop is prompt with no --init.
#
# Before this image, the hub ran as uid 999. An existing state volume
# needs its owner changed once:
#
#   docker run --rm -v wheelhouse-workspace:/v alpine chown -R 65532:65532 /v

ARG NODE_IMAGE=node:24-bookworm-slim@sha256:873f586f3794f52281bd039bf02c048a0be08fde619338f9941bad1eb6b34530
ARG RUST_IMAGE=rust:1.100.1-slim-trixie@sha256:996ea1f6b13cbc7c6af06cca5e109a178aadc9717bfcd58ca64240f9bbc15e7c
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd

# The web app. Packages exactly as locked, and none of their install
# scripts run.
FROM ${NODE_IMAGE} AS web
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund --ignore-scripts
COPY web/ ./
RUN npm run build

# The binary, with the web app built into it (Debian Trixie glibc + libstdc++).
FROM ${RUST_IMAGE} AS build
ARG TARGETARCH
ARG VERSION=dev
ARG REVISION=unknown
ARG BRANCH=main
ARG CARGO_BUILD_JOBS=
# C/C++ toolchains and helpers for bundled SQLite, aws-lc, and ort-sys.
RUN apt-get update \
  && apt-get install -y --no-install-recommends build-essential cmake perl pkg-config \
  && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src/ src/
COPY briefs/ briefs/
COPY guides/ guides/
COPY skills/ skills/
COPY --from=web /src/web/dist web/dist
ENV CARGO_PROFILE_RELEASE_STRIP=symbols
# COPY keeps each file's mtime, and cargo trusts mtimes against the cached
# target folder: touch the sources so a checkout older than the cache's
# last build is still built, never served from it.
RUN find src briefs guides skills web/dist build.rs Cargo.toml Cargo.lock -exec touch {} +
RUN --mount=type=cache,id=wh-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
  --mount=type=cache,id=wh-workspace-target-${TARGETARCH},target=/src/target,sharing=locked \
  jobs="${CARGO_BUILD_JOBS}"; \
  if [ -z "$jobs" ]; then \
    avail_mb=$(awk '/MemAvailable:/ {print int($2/1024)}' /proc/meminfo 2>/dev/null || echo 4096); \
    max_jobs=$((avail_mb / 2048)); \
    [ "$max_jobs" -lt 1 ] && max_jobs=1; \
    nproc_val=$(nproc 2>/dev/null || echo 4); \
    if [ "$max_jobs" -lt "$nproc_val" ]; then jobs="$max_jobs"; else jobs="$nproc_val"; fi; \
  fi; \
  WH_COMMIT="${REVISION}" WH_BRANCH="${BRANCH}" CARGO_BUILD_JOBS="$jobs" cargo build --release --locked \
  && install -D -m 0755 target/release/wh /out/wh \
  && install -d -m 0700 /out/state \
  && needed=$(readelf -dW /out/wh | sed -n 's/.*(NEEDED).*Shared library: \[\(.*\)\]/\1/p') \
  && for lib in $needed; do \
    case "$lib" in \
      libc.so.6|libm.so.6|libgcc_s.so.1|libstdc++.so.6|libdl.so.2|libpthread.so.0|libpthread.so.2|librt.so.1|ld-linux-*.so.*) ;; \
      *) echo "wh links unexpected shared library not in distroless/cc-debian13: $lib" >&2; readelf -dW /out/wh >&2; exit 1 ;; \
    esac; \
  done

FROM ${RUNTIME_IMAGE}
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="wheelhouse-workspace" \
  org.opencontainers.image.description="A Wheelhouse workspace hub: wh serve --workspace" \
  org.opencontainers.image.source="https://github.com/captjt/wheelhouse" \
  org.opencontainers.image.licenses="MIT" \
  org.opencontainers.image.version="${VERSION}" \
  org.opencontainers.image.revision="${REVISION}"
COPY --from=build --chown=0:0 --chmod=0755 /out/wh /usr/local/bin/wh
COPY --from=build --chown=65532:65532 --chmod=0700 /out/state /var/lib/wheelhouse-workspace
USER 65532:65532
ENV WH_STATE=/var/lib/wheelhouse-workspace WH_WORKSPACE_HTTP=0.0.0.0:7700
VOLUME /var/lib/wheelhouse-workspace
EXPOSE 7700
# Nothing in the image could run a probe (no shell, no curl), and the only
# open route wants Serve's login header. A crash ends the process, and
# Docker's --restart or systemd's Restart= brings it back.
HEALTHCHECK NONE
ENTRYPOINT ["/usr/local/bin/wh"]
CMD ["serve", "--workspace"]
