# Build: static musl binary (rustls with bundled root certificates, so the
# runtime image needs no CA store)
FROM rust:1.85-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# crt-static is musl's default; set it explicitly so a toolchain change can
# never produce a dynamic binary (it would not start in scratch)
ENV RUSTFLAGS="-C target-feature=+crt-static"
RUN cargo build --release --locked \
    && mkdir -p /out/app/logs /out/app/state /out/tmp \
    && chmod 1777 /out/tmp \
    && cp target/release/laliga-toggle /out/app/

# Runtime: only the binary, the logs/ and state/ directories and /tmp (heartbeat)
FROM scratch
COPY --from=build /out/ /
WORKDIR /app
# Smoke test at build time: scratch has no dynamic loader, so this only
# succeeds with a static binary
RUN ["/app/laliga-toggle", "--version"]

# Intervalo en segundos entre ejecuciones (por defecto 5 min)
ENV CHECK_INTERVAL=300

# Unhealthy si el bucle lleva más de 3 intervalos sin dar una vuelta
HEALTHCHECK --interval=60s --timeout=5s --start-period=30s --retries=2 \
  CMD ["/app/laliga-toggle", "healthcheck"]

# TERM/INT: la comprobacion en curso termina su peticion (30 s como mucho),
# se detiene en el siguiente paso, libera el lock y el proceso sale con 0.
# docker stop -t 45 / stop_grace_period: 45s
STOPSIGNAL SIGTERM

ENTRYPOINT ["/app/laliga-toggle"]
CMD ["run"]
