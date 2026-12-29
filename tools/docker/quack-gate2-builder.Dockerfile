# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Reproducible Debian 13 (trixie) linux/arm64 builder & 0 dB simulator image for Project Quack.
# Built via: ./tools/build-builder-image.sh

ARG BASE_IMAGE=rust:1-trixie
FROM ${BASE_IMAGE}

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    clang \
    cmake \
    dpkg-dev \
    ffmpeg \
    file \
    fonts-dejavu-core \
    gstreamer1.0-plugins-bad \
    gstreamer1.0-plugins-base \
    gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-ugly \
    gstreamer1.0-tools \
    libasound2-dev \
    libclang-dev \
    libdbus-1-dev \
    libdrm-dev \
    libegl-dev \
    libfontconfig1-dev \
    libfreetype-dev \
    libgbm-dev \
    libgl1-mesa-dri \
    libgles-dev \
    libglib2.0-dev \
    libgstreamer-plugins-base1.0-dev \
    libgstreamer1.0-dev \
    libinput-dev \
    libmpv-dev \
    libopus-dev \
    libseat-dev \
    libsqlite3-dev \
    libssl-dev \
    libudev-dev \
    libxkbcommon-dev \
    lld \
    meson \
    mold \
    ninja-build \
    openssh-client \
    pkg-config \
    procps \
    python3 \
    python3-numpy \
    python3-pil \
    sccache \
    unzip \
    zstd \
 && rm -rf /var/lib/apt/lists/*
