# photoframe-rs

Server that picks photos from sources, renders them for multi-colour e-ink panels and pushes them to the frames over HTTP.

- `photoframe-server/` (Rust): `config.rs` (TOML config, edited at runtime through the API), `scheduler.rs` (one cron job per frame), `sources.rs` (filesystem and Immich sources behind the `ImageSource` trait), `pipeline.rs` (scale/pad, adjustments, timestamp, dithering), `timestamp.rs`, `dither.rs`, `frame.rs` (EXIF, encoding, upload with retries), `http.rs` (API), `metrics.rs`, `ui.rs` (serves the embedded UI).
- `photoframe-nextjs/`: configuration UI, built as a static export and embedded into the server binary (`embed_ui` feature, on by default).
- `photoframe_arduino/`: firmware for the receiving frame (see its README for the upload API).

Checks (same as CI): `cargo fmt --all -- --check`, `cargo clippy -- -D warnings`, `cargo test --all --locked`, `npm run lint --prefix photoframe-nextjs`, `npm run build --prefix photoframe-nextjs`. The dev shell is `nix-shell` (`default.nix`).

The HTTP API has no authentication and allows any origin; keep that in mind when adding endpoints.
