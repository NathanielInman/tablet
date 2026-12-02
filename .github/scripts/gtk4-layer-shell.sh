#!/usr/bin/env bash
# Ubuntu 24.04 does not package gtk4-layer-shell; build it from source.
# Installs both the shared and the static library under /usr/local.
set -euxo pipefail
version="${1:-v1.3.0}"
# What the tag pointed at when it was looked at; a tag can be moved.
commit="${2:-1c963c51514581c41b9bdae08cdf69171265cdda}"
sudo apt-get update
sudo apt-get install -y libgtk-4-dev libwayland-dev wayland-protocols meson ninja-build
git clone --depth 1 --branch "$version" https://github.com/wmww/gtk4-layer-shell /tmp/gtk4-layer-shell
cd /tmp/gtk4-layer-shell
[[ $(git rev-parse HEAD) == "$commit" ]] || { echo "$version is not $commit any more" >&2; exit 1; }
meson setup build --prefix=/usr/local -Ddefault_library=both -Dintrospection=false -Dvapi=false -Dexamples=false -Ddocs=false -Dtests=false
ninja -C build
sudo ninja -C build install
sudo ldconfig
