# Korestra container image (env-only configuration).
#
# The runtime stage carries the compiled binary, web UI bundle, and migrations
# with no toolchain, source code, or credentials: every secret is supplied at
# run time through the environment or a mounted secret file.

FROM rust:1.98.1-bookworm AS build
WORKDIR /build
COPY . .
ENV CARGO_TARGET_DIR=/build/target
# The image already ships Rust 1.98.1; drop rust-toolchain.toml so rustup does
# not try to download clippy/rustfmt during the build.
RUN rm -f rust-toolchain.toml \
 && cargo build --release --locked -p korestra

FROM node:22-bookworm-slim AS web
WORKDIR /web
COPY apps/web ./apps/web
RUN cd apps/web && npm ci && npm run build

FROM debian:bookworm-slim AS runtime
# `korestra backup` runs pg_dump, which must match or exceed the server's major
# version (18); bookworm ships 15, so install postgresql-client-18 from PGDG.
ADD https://www.postgresql.org/media/keys/ACCC4CF8.asc /usr/share/keyrings/pgdg.asc
RUN chmod 0644 /usr/share/keyrings/pgdg.asc \
 && echo "deb [signed-by=/usr/share/keyrings/pgdg.asc] http://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" \
      > /etc/apt/sources.list.d/pgdg.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates postgresql-client-18 \
 && rm -rf /var/lib/apt/lists/*
# An unprivileged user: the service needs no root, and the data directory is
# 0700 under this uid.
RUN useradd --system --create-home --uid 10001 korestra
COPY --from=build /build/target/release/korestra /usr/local/bin/korestra
COPY --from=build /build/crates/korestra-storage/migrations /opt/korestra/migrations
COPY --from=web /web/apps/web/dist /opt/korestra/web
RUN chmod -R a+rX /opt/korestra \
 && install -d -m 0700 -o korestra -g korestra /var/lib/korestra
USER korestra
ENV KORESTRA_DATA=/var/lib/korestra \
    KORESTRA_WEB_DIST=/opt/korestra/web \
    KORESTRA_MIGRATIONS=/opt/korestra/migrations \
    KORESTRA_MODE=shared
VOLUME ["/var/lib/korestra"]
EXPOSE 8787
# Readiness, not liveness: a container that cannot serve correct answers
# should leave the pool, and a source outage must not restart it.
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8787 && printf 'GET /readyz HTTP/1.0\\r\\n\\r\\n' >&3 && head -n 1 <&3 | grep -Eq '^HTTP/1\\.[01] 200 '"]
ENTRYPOINT ["/usr/local/bin/korestra"]
CMD ["serve", "--mode", "shared", "--bind", "0.0.0.0", "--port", "8787"]
