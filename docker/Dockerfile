FROM rust:1.77.2-bookworm
RUN dpkg --add-architecture i386 \
    && apt-get update \
    && apt-get install -y --no-install-recommends gcc-mingw-w64-i686 wine wine32:i386 unzip \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add i686-pc-windows-gnu
