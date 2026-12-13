# Dev shell for NixOS / Nix users: `nix-shell` then `cargo run -p recorder`.
{ pkgs ? import <nixpkgs> { } }:
let
  runtimeLibs = with pkgs; [
    libxkbcommon wayland libGL vulkan-loader
    libx11 libxcursor libxi libxrandr libxcb libxext
    alsa-lib pipewire dbus libv4l
  ];
in
pkgs.mkShell {
  nativeBuildInputs = with pkgs; [ pkg-config rustup clang ];
  buildInputs = runtimeLibs ++ (with pkgs; [ ffmpeg libclang.lib mesa libgbm libdrm ]);
  LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath runtimeLibs;
}
