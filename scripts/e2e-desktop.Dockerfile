# syntax=docker/dockerfile:1
#
# Linux container for running desktop Tauri + WebdriverIO e2e tests (including
# Firebase Auth + Firestore emulator specs) from an arm64 macOS host.
# Mirrors the system dependencies from .github/workflows/test.yml.
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# System dependencies mirroring .github/workflows/test.yml + build tools + Java 21
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    gnupg \
    git \
    build-essential \
    pkg-config \
    libssl-dev \
    python3 \
    procps \
    xauth \
    dbus-x11 \
    libwebkit2gtk-4.1-dev \
    libgtk-3-dev \
    libayatana-appindicator3-dev \
    librsvg2-dev \
    xvfb \
    openbox \
    wmctrl \
    webkit2gtk-driver \
    fonts-noto-cjk \
    openjdk-21-jre-headless \
    && rm -rf /var/lib/apt/lists/*

# Node.js 22 (matches CI setup-node node-version: 22)
RUN mkdir -p /etc/apt/keyrings \
    && curl -fsSL https://deb.nodesource.com/gpgkey/nodesource-repo.gpg.key \
      | gpg --dearmor -o /etc/apt/keyrings/nodesource.gpg \
    && echo "deb [signed-by=/etc/apt/keyrings/nodesource.gpg] https://deb.nodesource.com/node_22.x nodistro main" \
      > /etc/apt/sources.list.d/nodesource.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends nodejs \
    && rm -rf /var/lib/apt/lists/*

# Firebase CLI v15 (supports Java 21; v16+ requires Java 25) + pre-cached Firestore emulator jar
RUN npm install -g firebase-tools@^15 \
    && firebase setup:emulators:firestore

# Rust stable toolchain + tauri-driver (matches CI)
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain stable \
    && cargo install tauri-driver --locked \
    && rm -rf /usr/local/cargo/registry/cache /usr/local/cargo/registry/src

WORKDIR /workspace
