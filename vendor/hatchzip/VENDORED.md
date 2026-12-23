# HatchZip, vendored

Source: https://github.com/xevrion/hatchzip, commit
`a2f136397ab22ed6194ad1cfb7e05e4443b17df5` (0.2.0), MIT OR Apache-2.0.

Only `crates/core` (the extraction engine) and `vendor/` (HatchZip's patched
copies of `lzma-rust2`, `ruzstd`, `tar` and `unrar-ng-sys`) are here.

Changes made for Better Downloader:

- `Cargo.toml`: trimmed to the one crate kept.
- `crates/core/src/lib.rs`: `platform::punch_hole` is exported.
- `vendor/unrar-ng-sys`: `RARSetWaitProc`, in `src/lib.rs`,
  `vendor/unrar/dll.hpp` and `vendor/unrar/file.cpp`. UnRAR calls it before
  it opens or reads a file, which is how a RAR archive is extracted while its
  volumes are still being downloaded. Nothing changes unless it is set.

The UnRAR source is under its own licence (`LICENSE-UNRAR`). It may be used to
extract RAR archives and may not be used to build a RAR compatible archiver.
