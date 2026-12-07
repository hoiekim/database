# The database server and its command-line tool, in one binary.
#
#   docker build -t database .
#
# Configuration comes from the environment only (docs/OPERATIONS.md).

# The Rust version rust-toolchain.toml pins.
FROM rust:1.97.0-slim-bookworm AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY protocol protocol
COPY engine engine
COPY clients/rust clients/rust
COPY server server
COPY bench bench

# The server's cargo features, separated by commas. None by default;
# `docker build --build-arg FEATURES=tls .` builds a server that can
# serve TLS (docs/OPERATIONS.md, "TLS"), and `FEATURES=tls,cluster` one
# that can be one of a cluster, and its router ("On Kubernetes"); with
# `objects` as well, one that keeps what a cluster shares in an object
# store ("In an object store").
ARG FEATURES=""

# --locked: the dependencies are exactly those of Cargo.lock.
RUN cargo build --release --locked -p hoie-database --features "$FEATURES"

FROM debian:bookworm-slim

ARG VERSION=""
ARG REVISION=""

LABEL org.opencontainers.image.title="database" \
      org.opencontainers.image.description="A small database server in Rust" \
      org.opencontainers.image.source="https://github.com/hoiekim/database" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"

# A server that keeps anything in an object store reaches it over https
# and checks its certificate against the system's authorities, which
# this image does not come with. They are added for such a build alone:
# no other server reads them.
ARG FEATURES=""
RUN case ",$FEATURES," in *,objects,*) apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* ;; esac

# Owned by root: the server can read its binary but not change it.
COPY --from=builder /app/target/release/database /usr/local/bin/database
COPY LICENSE /usr/share/doc/database/LICENSE

RUN useradd --system --uid 1000 database && mkdir -p /data && chown database:database /data
USER database

ENV DATABASE_DATA=/data
EXPOSE 5454
VOLUME ["/data"]

# `ping` connects to the server in this container with the admin password
# it was started with, and exits 0 once every database has been recovered.
HEALTHCHECK --interval=5s --timeout=3s --start-period=30s --retries=20 \
  CMD ["database", "ping"]

# Exec form, so the server is PID 1 and receives the SIGTERM that asks it
# to checkpoint and stop.
CMD ["database", "serve"]
