# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.2] - 2026-12-31

### Added

- **生成对称视频** — a GUI checkbox (next to 背景抹白) and a `cadcompress-cli --mirror`
  flag that additionally encode a left-right mirrored copy of the video, named
  `<output>_mirror.mp4`. Frames are decoded and keyed once, then mirrored in the Rust
  frame buffer and fed to two FFmpeg encoders in parallel — no extra FFmpeg filters, so
  the bundled minimal build is unchanged.

## [0.1.1] - 2026-11-01

### Added

- Automatic FFmpeg download when no local `ffmpeg.exe` is found: zero-dependency
  implementation using Windows' built-in `curl.exe` + `tar.exe`, with pinned SHA-256
  verification and download progress shown in both CLI and GUI.
- Install-location fallback to `%LOCALAPPDATA%\cadcompress` when the program directory
  is not writable.
- `cadcompress-cli --no-download` to disable the automatic download.

## [0.1.0] - 2026-10-31

### Added

- Initial public release.
- `cadcompress-gui`: drag-and-drop batch interface with quality presets, optional white
  background keying, per-file progress, and cancellation.
- `cadcompress-cli`: scriptable command-line interface with `--crf`, `--preset`,
  `--out`, and `--keep-bg` options.
- Minimal, strict RIFF/AVI reader for single-stream, uncompressed 24 bpp DIB captures.
- Background keying ported from PointToFix Craft, with soft edges and enclosed-region
  handling.
- Bundled minimal FFmpeg 9.0.2 static build (GPLv3) for H.264/libx264 encoding.
- Windows x64 release packaging as a 7z archive with SHA-256 checksum.
