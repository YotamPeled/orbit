#!/bin/bash
# Makes the two programs people download, against an old glibc so that they run on every supported system: dist/.
cd "$(dirname "$0")"; set -e; mkdir -p dist target/vm "$HOME/.cache/orbit2-cargo"; W=${1:-amd64 arm64}
docker image inspect orbit-builder:1 >/dev/null 2>&1 || printf 'FROM rust:1-bookworm\nRUN apt-get update -qq && apt-get install -y -qq gcc-aarch64-linux-gnu g++-aarch64-linux-gnu libc6-dev-arm64-cross clang libclang-dev && rustup target add aarch64-unknown-linux-gnu\n' | docker build -q -t orbit-builder:1 - >/dev/null
for a in $W; do t=$([ $a = arm64 ] && echo aarch64 || echo x86_64)-unknown-linux-gnu
 docker run --rm --cpus "${CPUS:-6}" -u "$(id -u):$(id -g)" -e CARGO_HOME=/c -e CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc -e CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc -e CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++ -e BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu=--sysroot=/usr/aarch64-linux-gnu \
  -v "$HOME/.cache/orbit2-cargo:/c" -v "$PWD:/w" -w /w orbit-builder:1 cargo build -q --release --target $t --target-dir target/vm; cp target/vm/$t/release/orbit dist/orbit-linux-$a; done; mkdir -p target/vm/release; [ ! -f dist/orbit-linux-amd64 ] || cp dist/orbit-linux-amd64 target/vm/release/orbit
cd dist; sha256sum orbit-linux-* > SHA256SUMS; ls -la | awk 'NR>1{print $5,$9}'
