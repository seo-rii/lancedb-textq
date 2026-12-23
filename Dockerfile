FROM debian:bookworm-slim AS dictionary
RUN apt-get update && apt-get install -y --no-install-recommends python3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY scripts/install-ko-dic.sh /install-ko-dic.sh
RUN /install-ko-dic.sh /opt/textq/models

FROM rust:1.99.0-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates build-essential cmake pkg-config libssl-dev protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src src
ARG CARGO_BUILD_JOBS=4
# Both mounts stay out of the image. The second one keeps compiled dependencies. Cargo
# compares file times, so touch the sources in case another checkout was built later.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target,sharing=locked \
    touch src/lib.rs src/main.rs \
    && cargo build --locked --release --jobs "$CARGO_BUILD_JOBS" \
    && install -m 755 target/release/lancedb-textq /usr/local/bin/lancedb-textq

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -m 750 -o 10001 -g 10001 /data
COPY --from=build /usr/local/bin/lancedb-textq /usr/local/bin/lancedb-textq
COPY --from=dictionary /opt/textq/models /opt/textq/models
COPY LICENSE /usr/local/share/doc/lancedb-textq/LICENSE
LABEL org.opencontainers.image.licenses="MIT" \
      org.opencontainers.image.source="https://github.com/seo-rii/lancedb-textq"
ENV TEXTQ_URI=/data LANCE_LANGUAGE_MODEL_HOME=/opt/textq/models PORT=8080
USER 10001:10001
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --start-interval=1s \
    CMD ["/usr/local/bin/lancedb-textq", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/lancedb-textq"]
