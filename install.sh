#!/bin/sh
# Builds Luely and installs it for the current user.
#   ./install.sh [--deps] [--no-speech]
# --deps       install the needed system packages first (uses sudo or doas)
# --no-speech  leave out local speech recognition: faster build, no C++ compiler needed
set -eu
here=$(cd "$(dirname "$0")" && pwd)
deps=0 speech=1
for a in "$@"; do case $a in
    --deps) deps=1 ;;
    --no-speech) speech=0 ;;
    *) sed -n '2,5p' "$0"; exit 2 ;;
esac; done
have() { command -v "$1" >/dev/null 2>&1; }

# Per distribution: compiler and cmake to build; windowing libraries, a font, a recorder (parec), pw-dump and a
# screenshot tool to run. dlopen'ed libraries are listed because no package dependency would pull them in.
if have apk; then
    pm="apk add" pkgs="build-base cmake curl cargo libxkbcommon libxkbcommon-x11 libx11 libxcb libxcursor libxi libxrandr wayland-libs-client wayland-libs-cursor font-dejavu pulseaudio-utils pipewire-tools grim"
elif have apt-get; then
    pm="apt-get install -y" pkgs="build-essential cmake curl ca-certificates libxkbcommon0 libxkbcommon-x11-0 libx11-6 libx11-xcb1 libxcb1 libxcursor1 libxi6 libxrandr2 libwayland-client0 libwayland-cursor0 fonts-dejavu-core pulseaudio-utils pipewire-bin grim"
elif have dnf; then
    pm="dnf install -y" pkgs="gcc gcc-c++ make cmake curl libxkbcommon libxkbcommon-x11 libX11 libX11-xcb libxcb libXcursor libXi libXrandr libwayland-client libwayland-cursor dejavu-sans-fonts pulseaudio-utils pipewire-utils grim"
elif have zypper; then
    pm="zypper --non-interactive install" pkgs="gcc gcc-c++ make cmake curl tar gzip gawk libxkbcommon0 libxkbcommon-x11-0 libX11-6 libX11-xcb1 libxcb1 libXcursor1 libXi6 libXrandr2 libwayland-client0 libwayland-cursor0 dejavu-fonts pulseaudio-utils pipewire-tools grim"
elif have pacman; then
    pm="pacman -S --needed --noconfirm" pkgs="base-devel cmake curl libxkbcommon libxkbcommon-x11 libx11 libxcb libxcursor libxi libxrandr wayland ttf-dejavu libpulse pipewire grim"
elif have xbps-install; then
    pm="xbps-install -Sy" pkgs="base-devel cmake curl cargo libxkbcommon libxkbcommon-x11 libX11 libxcb libXcursor libXi libXrandr wayland dejavu-fonts-ttf pulseaudio-utils pipewire grim"
else
    pm= pkgs=
fi
if [ -z "$pm" ]; then
    echo "Unknown package manager. You need: a C and C++ compiler, cmake, libxkbcommon, libX11, libXcursor, libXi, libwayland-client, parec or pw-record, and a font."
elif [ $deps = 1 ]; then
    sudo=; [ "$(id -u)" = 0 ] || sudo=$(command -v sudo || command -v doas)
    [ "$pm" != "apt-get install -y" ] || $sudo apt-get update
    # shellcheck disable=SC2086
    $sudo $pm $pkgs
else
    printf 'If the build or startup fails, rerun with --deps or install:\n  %s %s\n\n' "$pm" "$pkgs"
fi

# Distribution toolchains are often too old. rustup installs a current one for this user only.
need=$(sed -n 's/^rust-version = "1\.\([0-9]*\).*/\1/p' "$here/Cargo.toml")
PATH=${CARGO_HOME:-$HOME/.cargo}/bin:$PATH
minor=$(cargo --version 2>/dev/null | sed -n 's/^cargo 1\.\([0-9]*\).*/\1/p')
if [ "${minor:-0}" -lt "$need" ]; then
    echo "Rust 1.$need or newer is needed. Installing it with rustup from https://rustup.rs."
    have rustup || curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --no-modify-path
    rustup toolchain install stable --profile minimal
    export RUSTUP_TOOLCHAIN=stable
fi

features=
[ $speech = 1 ] || features=--no-default-features
cd "$here" # picks up .cargo/config.toml
# shellcheck disable=SC2086
cargo install --locked --force --path . --root "$HOME/.local" $features

bin=$HOME/.local/bin/luely
apps=${XDG_DATA_HOME:-$HOME/.local/share}/applications
mkdir -p "$apps"
printf '[Desktop Entry]\nType=Application\nName=Luely\nComment=AI overlay\nExec=%s\nIcon=dialog-question\nCategories=Utility;\n' "$bin" > "$apps/luely.desktop"
echo "Installed $bin. Next: luely doctor"
case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) echo "Add $HOME/.local/bin to your PATH to run it by name." ;; esac
