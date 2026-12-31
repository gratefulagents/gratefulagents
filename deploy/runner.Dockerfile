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
# Rust (the runner's own version), Go and mise for each run, with the sums
# their makers publish.
ARG RUSTUP=1.29.3
ARG RUSTUP_AMD64=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55
ARG RUSTUP_ARM64=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282
ARG GO=1.27.5
ARG GO_AMD64=174b28eaedab04ef98bf14ee72d24122d14f66fcde618c76028b61d9f88fff91
ARG GO_ARM64=6646f0fca41f88090aef3ebbfc2b93a80b33c329f16f8a140302809eea0ebbdb
ARG MISE=2026.12.10
ARG MISE_AMD64=9de5b9bcd0b7e06762581ec0294a6b3bca49da30833a63256287a6ef87572470
ARG MISE_ARM64=c24055395affb92b0382529f5761fe3bb825094b03a5aaca37b91f47d2ba2de5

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
# Rust and Go, slow to install and common enough to be in every run's image,
# and mise, which installs the rest and other versions of these from a
# repository's setup script. What they install goes to the run's own disk.
ARG TARGETARCH RUST RUSTUP RUSTUP_AMD64 RUSTUP_ARM64 GO GO_AMD64 GO_ARM64 MISE MISE_AMD64 MISE_ARM64
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-gnu rustup=$RUSTUP_AMD64 go=$GO_AMD64 mise=x64 mise_sum=$MISE_AMD64 ;; \
      arm64) triple=aarch64-unknown-linux-gnu rustup=$RUSTUP_ARM64 go=$GO_ARM64 mise=arm64 mise_sum=$MISE_ARM64 ;; \
      *) echo "no image for $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    cd /tmp; \
    curl -fsSLo rustup-init "https://static.rust-lang.org/rustup/archive/$RUSTUP/$triple/rustup-init"; \
    echo "$rustup  rustup-init" | sha256sum -c -; \
    chmod 755 rustup-init; \
    RUSTUP_HOME=/opt/rust/rustup CARGO_HOME=/opt/rust/cargo ./rustup-init -y --no-modify-path \
      --profile minimal --default-toolchain "$RUST" --component clippy,rustfmt; \
    rm -rf rustup-init /opt/rust/rustup/downloads /opt/rust/rustup/tmp /opt/rust/rustup/toolchains/*/share/doc; \
    curl -fsSLo go.tar.gz "https://go.dev/dl/go$GO.linux-$TARGETARCH.tar.gz"; \
    echo "$go  go.tar.gz" | sha256sum -c -; \
    tar -C /usr/local -xzf go.tar.gz; \
    # Go's tests of itself, which nothing a project does needs.
    rm -rf go.tar.gz /usr/local/go/test; \
    curl -fsSLo /usr/local/bin/mise "https://github.com/jdx/mise/releases/download/v$MISE/mise-v$MISE-linux-$mise"; \
    echo "$mise_sum  /usr/local/bin/mise" | sha256sum -c -; \
    chmod 755 /usr/local/bin/mise
# Every command the agent runs starts a login shell, which reads this. The
# root is read-only, so homes are on the run's disk: the image's Rust is
# linked into one there, where rustup can still add the version a repository
# pins.
COPY --chmod=644 <<'EOF' /etc/profile.d/grateful.sh
export RUSTUP_HOME="$HOME/.rustup" CARGO_HOME="$HOME/.cargo" GOPATH="$HOME/go"
export PATH="$HOME/.local/share/mise/shims:$CARGO_HOME/bin:$GOPATH/bin:/opt/rust/cargo/bin:/usr/local/go/bin:$PATH"
if [ ! -e "$RUSTUP_HOME/settings.toml" ] && [ -d /opt/rust/rustup/toolchains ]; then
  mkdir -p "$RUSTUP_HOME/toolchains" "$RUSTUP_HOME/update-hashes"
  for toolchain in /opt/rust/rustup/toolchains/*; do
    ln -sfn "$toolchain" "$RUSTUP_HOME/toolchains/${toolchain##*/}"
  done
  cp /opt/rust/rustup/update-hashes/* "$RUSTUP_HOME/update-hashes/" 2>/dev/null || true
  cp /opt/rust/rustup/settings.toml "$RUSTUP_HOME/settings.toml"
fi
EOF
# CI supplies the build stage as an artifact, which loses its executable bit.
COPY --link --chmod=755 --from=build /runner /usr/local/bin/runner
COPY --link LICENSE crates/runner-core/NOTICE crates/runner-core/Apache-2.0.txt /usr/share/doc/gratefulagents/
USER 10001:10001
ENV SHELL=/bin/bash LANG=C.UTF-8
ENTRYPOINT ["/usr/local/bin/runner", "pod"]
