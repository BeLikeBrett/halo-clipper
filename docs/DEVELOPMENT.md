# Development

Linux build dependencies include Rust, FFmpeg, libmpv development files, OpenGL,
Wayland, and xkbcommon. On Ubuntu:

```sh
sudo apt install build-essential pkg-config libmpv-dev libwayland-dev \
  libxkbcommon-dev libegl1-mesa-dev libgl-dev ffmpeg fonts-dejavu-core
cargo build --release --locked
cargo test --release --locked
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

Tests exercise model editing, captions, encoders, signed metadata, redaction,
real exports, layer ordering / opacity, and independently placed audio. VAAPI
end-to-end coverage runs when compatible hardware is present.

See [release and Windows build instructions](RELEASING.md) for publishing
updates, native Windows builds, signing, and dependency refreshes.
