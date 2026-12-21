# tandem relay image (SPEC §10.1). Build from the repository root:
#   docker build -f infra/relay/Dockerfile -t <region>-docker.pkg.dev/<project>/tandem/relay:<tag> .
# Only the workspace manifests and the crates the relay links are needed; the Cargo.lock pins
# every dependency (--locked).

FROM rust:1.100-bookworm AS build
# Parallel rustc jobs (default: all cores); `--build-arg CARGO_BUILD_JOBS=3` on a shared box.
ARG CARGO_BUILD_JOBS
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
WORKDIR /src
# The workspace lists every crate under crates/* (and bench/replay), so their manifests and
# sources are needed to resolve it; only tandem-relay and what it links get compiled.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
COPY bench/replay ./bench/replay
RUN rustup show active-toolchain \
 && cargo build --release --locked -p tandem-relay \
 && cp target/release/tandem-relay /tandem-relay \
 && strip /tandem-relay

# distroless/cc: glibc + libgcc + CA certificates (rustls uses the bundled webpki roots
# anyway), no shell, runs as nonroot.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /tandem-relay /usr/local/bin/tandem-relay
ENV TANDEM_RELAY_TRUST_FORWARDED_FOR=1
USER nonroot
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/tandem-relay", "serve"]
