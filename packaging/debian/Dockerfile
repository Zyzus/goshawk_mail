# Rust 1.92 lub nowszy jest wymagany przez Cargo.lock.
FROM rust:1.93-slim-trixie AS build

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential \
        ca-certificates \
        dpkg-dev \
        file \
        libayatana-appindicator3-dev \
        libcairo2-dev \
        libdbus-1-dev \
        libgtk-3-dev \
        libpoppler-glib-dev \
        libsecret-1-dev \
        libssl-dev \
        libwebkit2gtk-4.1-dev \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /workspace
COPY . .
RUN ./scripts/build.sh \
    && GOSHAWK_REQUIRE_DEB_SHLIBDEPS=1 ./packaging/debian/build-deb.sh

FROM debian:trixie-slim AS export
COPY --from=build /workspace/dist/debian/*.deb /out/
CMD ["/bin/true"]
