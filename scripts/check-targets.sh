#!/bin/bash
# Type-check BigLace for Windows and macOS from Linux, in a container.
#
#   scripts/check-targets.sh [windows|macos]… [-- CARGO_CHECK_ARG…]
#
# Nothing is linked: pkg-config is a stand-in that says yes to every library, so
# a call to a function GTK leaves out of one platform still passes here.
# BIGLACE_CROSS_DIR keeps the compiled crates and the download cache.
set -euo pipefail
die() { printf '%s\n' "$*" >&2; exit 1; }

repo=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
cache=${BIGLACE_CROSS_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/biglace-cross}
targets=()
while (($#)); do
	case $1 in
	windows) targets+=(x86_64-pc-windows-gnu) ;;
	macos) targets+=(aarch64-apple-darwin) ;;
	--) shift && break ;;
	*) die "unknown target: $1 (windows or macos)" ;;
	esac
	shift
done
((${#targets[@]})) || targets=(x86_64-pc-windows-gnu aarch64-apple-darwin)

if command -v podman >/dev/null; then
	run=(podman run --userns=keep-id)
	engine=podman
elif command -v docker >/dev/null; then
	run=(docker run --user "$(id -u):$(id -g)")
	engine=docker
else
	die "podman or docker is needed"
fi

$engine build -q -t biglace-cross - <<'DOCKERFILE' >/dev/null
FROM docker.io/library/rust:1.100-trixie
RUN apt-get update -q && apt-get install -qy --no-install-recommends gcc-mingw-w64-x86-64 clang libssl-dev && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-pc-windows-gnu aarch64-apple-darwin && rustup component add clippy
RUN printf '%s\n' '#!/bin/sh' 'case "$*" in *--modversion*) echo 99.0.0 ;; esac' >/usr/local/bin/any-library && chmod +x /usr/local/bin/any-library
RUN mkdir -p /openssl/include /openssl/lib && cp -r /usr/include/openssl /openssl/include/ && cp -r /usr/include/*-linux-gnu/openssl /openssl/include/
ENV OPENSSL_DIR=/openssl OPENSSL_STATIC=0 CC_aarch64_apple_darwin=clang
ENV PKG_CONFIG=/usr/local/bin/any-library PKG_CONFIG_ALLOW_CROSS=1 GETTEXT_DIR=/usr MINGW_PREFIX=/usr
DOCKERFILE

mkdir -p "$cache/cargo" "$cache/target"
status=0
for target in "${targets[@]}"; do
	echo "== $target"
	"${run[@]}" --rm --security-opt label=disable \
		-v "$repo:/src:ro" -v "$cache/cargo:/cargo" -v "$cache/target:/target" \
		-e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e HOME=/tmp -w /src \
		biglace-cross cargo clippy --locked --no-default-features --target "$target" \
		--config 'build.warnings="deny"' "$@" || status=1
done
exit "$status"
