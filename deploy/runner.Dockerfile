# syntax=docker/dockerfile:1
#
# grateful-runner: the image a run's pod runs, `runner pod` as user 10001.
# It works with a read-only root, no capabilities, and writable mounts at the
# work folder and /tmp. From the repository's root:
#
#   docker buildx build -f deploy/runner.Dockerfile \
#     --platform linux/amd64,linux/arm64 -t grateful-runner .
#
# The runner is cross-compiled on the build machine's own platform, so both
# platforms build at native speed. PROFILE=dev builds a runner that also
# takes the stand-ins tests use; a release build has none.

ARG RUST=1.100.1
ARG DEBIAN=trixie
# The long-term version. Debian's own gets no more fixes from Node.
ARG NODE=26
# The key GitHub signs its packages of `gh` with, as it publishes the sum.
ARG GH_KEY=6084d5d7bd8e288441e0e94fc6275570895da18e6751f70f057485dc2d1a811b

FROM --platform=$BUILDPLATFORM rust:${RUST}-slim-${DEBIAN} AS build
ARG RUST
ARG TARGETARCH
ARG PROFILE=release
ENV CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=4 RUSTUP_TOOLCHAIN=${RUST}
WORKDIR /src
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-gnu gnu=x86_64-linux-gnu cross=gcc-x86-64-linux-gnu libc=amd64 ;; \
      arm64) triple=aarch64-unknown-linux-gnu gnu=aarch64-linux-gnu cross=gcc-aarch64-linux-gnu libc=arm64 ;; \
      *) echo "no build for $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    rustup target add "$triple"; \
    if [ "$(dpkg --print-architecture)" != "$TARGETARCH" ]; then \
      apt-get update; \
      apt-get install -y --no-install-recommends "$cross" "libc6-dev-$libc-cross"; \
      rm -rf /var/lib/apt/lists/*; \
    fi; \
    printf 'triple=%s\ngnu=%s\n' "$triple" "$gnu" > /target.env
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=grateful-runner-target-${TARGETARCH}-${PROFILE} \
    set -eu; . /target.env; \
    if [ "$(dpkg --print-architecture)" != "$TARGETARCH" ]; then \
      upper=$(echo "$triple" | tr 'a-z-' 'A-Z_'); \
      export "CARGO_TARGET_${upper}_LINKER=$gnu-gcc" "CC_$(echo "$triple" | tr - _)=$gnu-gcc" \
        "AR_$(echo "$triple" | tr - _)=$gnu-ar"; \
    fi; \
    cargo build --locked --profile "$PROFILE" -p runner --target "$triple"; \
    out=$PROFILE; [ "$PROFILE" = dev ] && out=debug; \
    cp "target/$triple/$out/runner" /runner

FROM node:${NODE}-${DEBIAN}-slim AS node

FROM debian:${DEBIAN}-slim
ARG GH_KEY
ADD --checksum=sha256:${GH_KEY} --chmod=644 \
  https://cli.github.com/packages/githubcli-archive-keyring.gpg /etc/apt/keyrings/github.gpg
# What most projects need to build and test, as Codex's and others' images
# have it, without their many language versions: git, a C toolchain, Python
# and Node, GitHub's own command, and the everyday command-line tools. The
# agent adds the rest.
RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      bash bzip2 ca-certificates curl file g++ gcc git jq less libc6-dev make \
      libatomic1 openssh-client patch pkg-config procps python3 python3-pip \
      python3-venv ripgrep unzip xz-utils zip; \
    # From GitHub: Debian's own is too old for pull requests.
    echo "deb [signed-by=/etc/apt/keyrings/github.gpg] https://cli.github.com/packages stable main" \
      > /etc/apt/sources.list.d/github.list; \
    apt-get update; \
    apt-get install -y --no-install-recommends gh; \
    rm -rf /var/lib/apt/lists/*; \
    # A bare repository inside a project must not bring its own settings,
    # which can name commands git then runs.
    git config --system safe.bareRepository explicit; \
    useradd --uid 10001 --user-group --create-home --shell /bin/bash runner
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/npm
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm; \
    ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx
COPY --from=build /runner /usr/local/bin/runner
USER 10001:10001
ENV SHELL=/bin/bash LANG=C.UTF-8
ENTRYPOINT ["/usr/local/bin/runner", "pod"]
