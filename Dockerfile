FROM rust:1.100.1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p claveso-server

FROM scratch AS binary
COPY --from=build /src/target/release/claveso-server /claveso-server

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 10001 --create-home claveso \
    && mkdir /data \
    && chown claveso /data

COPY --from=build /src/target/release/claveso-server /usr/local/bin/claveso-server
COPY --from=build /src/LICENSE /usr/local/share/claveso/LICENSE
COPY --from=build /src/THIRD_PARTY_LICENSES.html /usr/local/share/claveso/
COPY --from=build /src/crates/claveso-server/static/vendor/*.txt /usr/local/share/claveso/licenses/
COPY --from=build /src/crates/claveso-protocol/LICENSE /usr/local/share/claveso/licenses/MIT-claveso-protocol.txt
COPY --from=build /src/crates/claveso-connector/LICENSE /usr/local/share/claveso/licenses/MIT-claveso-connector.txt

ENV CLAVESO_SERVER_HOST=0.0.0.0 \
    CLAVESO_STORAGE_DATA_DIR=/data \
    MALLOC_MMAP_THRESHOLD_=1048576

USER claveso
WORKDIR /data
EXPOSE 3000
VOLUME ["/data", "/music"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:3000/readyz || exit 1
ENTRYPOINT ["claveso-server"]
