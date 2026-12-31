# syntax=docker/dockerfile:1
# The cloud server, as the image grateful-server. Built from the workspace,
# compiling only the server and what it uses, never the desktop:
#
#   docker build -f deploy/server.Dockerfile -t grateful-server .
#
# It needs the variables crates/server/src/main.rs lists, and serves on 8080.

FROM rust:1.100.1-slim-bookworm AS build
ENV CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=4
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
# One step, so that no layer keeps the build's gigabytes.
RUN cargo build --release --locked -p server --bin server \
    && cp target/release/server /server \
    && rm -rf target /usr/local/cargo/registry

# glibc, CA certificates and a user that is not root, and little else.
FROM gcr.io/distroless/cc-debian12:nonroot
# CI supplies the build stage as an artifact, which loses its executable bit.
COPY --link --chmod=755 --from=build /server /usr/local/bin/server
COPY --link LICENSE crates/runner-core/NOTICE crates/runner-core/Apache-2.0.txt /usr/share/doc/gratefulagents/
USER nonroot:nonroot
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/server"]
