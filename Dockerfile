# Debian DSA-6684-1 fixes CVE-2026-144456 in libavformat.
ARG FFMPEG_MIN_VERSION=7:7.1.6-0+deb13u1

FROM lukemathwalker/cargo-chef:0.1.78-rust-1.99.1-slim-trixie@sha256:c7b109b68df2196f7a8e5f370c4dfd5e4b5b98151f56c2a728887610dc8d1632 AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# --- ЭТАП 2: Builder (Сборка) ---
FROM chef AS builder
ARG FFMPEG_MIN_VERSION
COPY --from=planner /app/recipe.json recipe.json
COPY --from=planner /app/vendor vendor

# Устанавливаем зависимости для компиляции (включая шрифты и ssl)
RUN apt-get update && apt-get install -y \
    pkg-config \
    clang \
    libclang-dev \
    libssl-dev \
    libsqlite3-dev \
    libfreetype6-dev \
    libfontconfig1-dev \
    libavformat-dev \
    libavcodec-dev \
    libavutil-dev \
    libavfilter-dev \
    libavdevice-dev \
    libpostproc-dev \
    libswscale-dev \
    libswresample-dev \
    && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libavformat-dev)" ge "$FFMPEG_MIN_VERSION" \
    && rm -rf /var/lib/apt/lists/*

# Сборка кэша зависимостей
RUN cargo chef cook --locked --release --recipe-path recipe.json

# Сборка самого бота
COPY . .
RUN cargo build --locked --release --bin telegram_ha_bot

# --- ЭТАП 3: Runtime (Финальный образ) ---
FROM debian:trixie-slim AS runtime
ARG FFMPEG_MIN_VERSION

# 1. Устанавливаем tini и системные библиотеки
# 2. Очищаем кэш apt сразу после установки
RUN apt-get update && apt-get install -y \
    tini \
    ca-certificates \
    libssl3t64 \
    libsqlite3-0 \
    libfreetype6 \
    libfontconfig1 \
    libavformat61 \
    libavcodec61 \
    libavutil59 \
    libavfilter10 \
    libavdevice61 \
    libpostproc58 \
    libswscale8 \
    libswresample5 \
    libc6-dev \
    fonts-dejavu \
    && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libavformat61)" ge "$FFMPEG_MIN_VERSION" \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Копируем бинарник из билдера
COPY --from=builder /app/target/release/telegram_ha_bot /app/bot

COPY migrations /app/migrations

# Создаем пользователя, чтобы не запускать от root (Security Best Practice)
# При работе в HA контейнере надо выключать botuser
# RUN useradd -m botuser
# USER botuser

# Переменные окружения для Rust логов и SQLite (путь /data критичен для HA)
ENV RUST_LOG=info

ENV MIGRATIONS_PATH="/app/migrations"

ENV OPTIONS_PATH="/data/options.json"
ENV DATABASE_PATH="/data/bot_data.db"
ENV CAMERA_RECORDING_STORAGE_ROOT="/data/recordings"

# HA_TOKEN генерирует HA при запуске контейнера
# ENV HA_TOKEN=""
ENV HA_URL="http://supervisor/core"

# Используем tini как точку входа.
ENTRYPOINT ["/usr/bin/tini", "--", "/app/bot"]
