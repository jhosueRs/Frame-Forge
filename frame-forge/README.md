# FrameForge

A fast, frame-by-frame editor for animated **GIF**, **APNG** and **WebP** images, written in Rust (egui).

## Features

- Open / drag-and-drop `.gif`, animated `.png`/`.apng`, animated `.webp` (static images open as one frame)
- Filmstrip with thumbnails, live preview, play/pause, zoom (fit, 50%–800%) with transparency checkerboard
- **Frames:** delete (single, multi-select, before/after current), keep only selected, duplicate, move, reverse, ping-pong, remove duplicate frames, keep every Nth frame
- **Timing:** per-frame / global delay, speed multiplier, total duration
- **Transform:** resize (4 filters), crop, rotate 90°/180°, flip
- **Color:** brightness, contrast, grayscale, sepia, invert (all frames or selected only)
- **Export** to GIF, APNG or WebP with loop count and quality/compression controls:
  - GIF: *Optimized* (changed regions + shared palette, small files) or *Classic* (full frames, per-frame palettes); presets Best / Balanced / Small / Smallest, plus colour count, lossy level and palette speed
  - APNG: lossless, with Fast / Balanced / Best compression
  - WebP: lossless or lossy quality, plus encoder effort
  - the saved file size is shown in the status bar
- **Save a single frame** as PNG, lossless WebP, JPEG or GIF: right-click any frame (or use *Save frame…*). With several frames selected, right-click offers *Export N selected frames as PNG files…*
- Unlimited-ish undo/redo (50 steps, memory-cheap)

## Shortcuts

| Key | Action |
|---|---|
| Click / Ctrl-click / Shift-click | select frames |
| `Del` / `Backspace` | delete selected (or current) frames |
| `←` `→` | previous / next frame |
| `Space` | play / pause |
| `Ctrl+Z` / `Ctrl+Shift+Z` | undo / redo |
| `Ctrl+A`, `Esc` | select all / none |
| `Ctrl+D` | duplicate |
| `Ctrl+O`, `Ctrl+S` | open, save as |

## Build

```sh
cargo build --release      # needs Rust 1.85+ and a C compiler (libwebp is built from source)
./target/release/frameforge [file]
cargo test
```

On Linux the file dialogs use the XDG desktop portal, so no GTK dev packages are required.

## Notes

- GIF output is limited to 256 colours/1-bit transparency; use APNG or WebP for full quality.
- Frame delays are stored with 10 ms precision in GIF. Delays of 10 ms or less in source files are read as 100 ms, matching browser behaviour.
