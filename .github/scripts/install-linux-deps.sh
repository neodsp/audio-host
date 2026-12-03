#!/usr/bin/env bash
# Installs the system libraries that the given features (comma-separated, like `--features`)
# need on Ubuntu, as listed in LINUX.md. Only these, without recommended packages: the mirror
# is sometimes slow enough that each extra megabyte costs seconds.
set -euo pipefail

packages=()
IFS=, read -ra features <<< "${1:-rtaudio}"
for feature in "${features[@]}"; do
  case "$feature" in
    rtaudio) packages+=(cmake pkg-config libasound2-dev libpulse-dev libjack-jackd2-dev) ;;
    cpal | cpal-pulseaudio) packages+=(pkg-config libasound2-dev) ;;
    cpal-jack) packages+=(pkg-config libasound2-dev libjack-jackd2-dev) ;;
    cpal-pipewire) packages+=(pkg-config libasound2-dev libpipewire-0.3-dev libclang-dev) ;;
    juce)
      packages+=(cmake pkg-config libasound2-dev libx11-dev libxext-dev libxrandr-dev
        libxinerama-dev libxcursor-dev libxrender-dev libxcomposite-dev libfreetype-dev
        libfontconfig1-dev libjack-jackd2-dev)
      ;;
    # nothing to install
    serde | cpal-asio) ;;
    *)
      echo "::error::unknown feature $feature, add its packages to $0"
      exit 1
      ;;
  esac
done
[ ${#packages[@]} -eq 0 ] && exit 0
mapfile -t packages < <(printf '%s\n' "${packages[@]}" | sort -u)

# updating the man page index after installing takes long and isn't needed
sudo rm -f /var/lib/man-db/auto-update

apt_options=(-q -o Acquire::Retries=3 -o Acquire::http::Timeout=30)
# a download that crawls is given up and tried again on a new connection
for attempt in 1 2 3; do
  if timeout 300 sudo apt-get "${apt_options[@]}" update \
    && timeout 300 sudo apt-get "${apt_options[@]}" install -y --no-install-recommends \
      "${packages[@]}"; then
    exit 0
  fi
  echo "::warning::installing the system libraries failed or took too long (attempt $attempt)"
done
exit 1
