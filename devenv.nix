{ pkgs, ... }:

{
  languages.rust = {
    enable = true;
    toolchainFile = ./rust-toolchain.toml;
  };

  packages = with pkgs; [
    pkg-config
    cmake
    sccache
    cargo-nextest

    # Bevy link-time system dependencies (headers + libs).
    alsa-lib.dev
    alsa-lib
    systemd.dev
    systemd
    wayland.dev
    wayland
    libxkbcommon.dev
    libxkbcommon
    libX11.dev
    libX11
    xorg.libxcb

    # Headless world-viewer runs: virtual display plus software rendering.
    xorg.libXcursor
    xorg.libXi
    xorg.libXrandr
    xorg.libXfixes
    xorg.libXrender
    xorg.libXext
    xvfb-run
    xorg.xorgserver
    mesa
    vulkan-loader
    vulkan-tools
    vulkan-validation-layers
  ] ++ pkgs.lib.optionals pkgs.stdenv.isLinux [
    # Match Linux CI's fast linker to cut local Rust test/build link latency and RAM spikes.
    pkgs.mold
  ];

  env = pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
  };
}
