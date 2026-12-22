# Builder image for Debian/Ubuntu/Mint targets.
FROM debian:stable
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential git pkg-config python3-pip cmake meson ninja-build \
      debhelper devscripts fakeroot dpkg-dev apt-file \
      curl ca-certificates xz-utils zlib1g-dev libssl-dev \
      cargo rustc golang \
 && rm -rf /var/lib/apt/lists/*
# Keep a current stable toolchain around as well: projects above the distro
# MSRV build with it without a download during the build (git2pkg only uses it
# in that case).
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --default-toolchain stable --profile minimal
