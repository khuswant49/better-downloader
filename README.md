# Better Downloader

A Windows download manager that extracts an archive **while it is downloading**.

Normally you download `game.zip`, wait, extract it, wait again, and need room for
both copies. Here each part of the archive is unpacked as soon as it arrives and
its space on the disk is freed straight after. The files are ready about when the
download ends, and only a small piece of the archive is on the disk at a time:
1 GB by default, or for a split archive as many parts as download at once.

It is built from two open source projects:

- [BetterMoonDownloader](https://github.com/koubayashi/BetterMoonDownloader): the
  window, the queue, and downloading over several connections.
- [HatchZip](https://github.com/xevrion/hatchzip): extracting from a stream, and
  freeing disk space behind the reader.

## Use

Download the ZIP from [Releases](https://github.com/khuswant49/better-downloader/releases),
extract it, and run `Better Downloader.exe` (Windows 10 or 11, 64-bit). It isn't
signed, so Windows may warn the first time. Or [build it](#build) yourself.

Press **Add links**, paste one or more links,
and press **Add**. Extracted files go to `Downloads\Better Downloader\<name>\`.

- **Links:** any direct `http(s)` link to a file, plus Google Drive share
  links, and fuckingfast.co and datanodes.to pages. Paste all the parts of a split archive together.
  `https://` may be left out (`example.com/file.zip`), but a file name alone isn't enough.
  To copy many links from a page at once, the
  [Copy Selected Links](https://chromewebstore.google.com/detail/copy-selected-links/gmekffdiklgebbhmllfkoakiknhfcpng)
  extension helps.
- **Archives:** ZIP, 7z, RAR (4 and 5), tar, tar.gz, tar.bz2, tar.xz, tar.zst and
  single `.gz`/`.bz2`/`.xz`/`.zst` files. Split sets work too: `.part1.rar`,
  `.r00`, `.7z.001`, `.zip.001`.
- **Other files** are downloaded and kept as they are.
- **Password-protected archives** stop and ask. The password is never saved.
- **Archive parts** are deleted one by one as soon as they are extracted. Switch off
  **Delete each part as soon as it's extracted** in Settings to keep them; you are
  then asked at the end whether to delete them.
- To download an archive without extracting it, clear **Extract archives while they download** when
  you add the link, or in Settings.

## What to expect

| Situation | What happens |
|---|---|
| Pause and resume while the app is open | Continues where it was. |
| Close the app and start it again | ZIP, RAR and 7z continue with the first unfinished file. The same after a crash: what is already on the disk is checked first, and anything missing is downloaded again. A tar, a solid RAR and a solid 7z block have to be downloaded again from their start, because they can only be unpacked from there. |
| The server can't send parts of a file | Works, over one connection. ZIP and 7z keep their list of files at the end, so these are downloaded whole before extraction starts, and an interrupted download starts over. |
| The drive is FAT32 or exFAT | Works, but these can't free part of a file, so the archive takes its full size until each volume is done. |
| A file with the same name is already there | It is kept, under a new name. For tar archives the old file stays and the archive's copy is left out. |
| The archive is damaged | You get an error, and no half-written file is left under its real name. |
| Google Drive | Files must be shared with "Anyone with the link". For files over about 100 MB Drive shows a warning page first; the app stops there, so use smaller parts or your browser. Folder links don't work: select the files in the folder and copy their links. |
| Several RAR archives at once | They are extracted one after another. Other types run side by side. |
| `.zip` with `.z01`, `.z02` parts | Downloaded, not extracted. Use an archive program. |
| Symbolic links in an archive | Left out, and listed under Activity. Tar archives keep them where Windows allows it. |

Unlike BetterMoonDownloader, this app doesn't click "Verify you are human" boxes
for you. When a site shows one, the window comes up and you tick it yourself.

## Build

Needs [Rust](https://rustup.rs) and the Visual Studio C++ build tools.

```powershell
.\build.ps1
```

Tests:

```powershell
cd src-tauri; cargo test --lib
```

## How it works

| Part | Job |
|---|---|
| `src-tauri/src/feed.rs` | Keeps each volume as a sparse file. Connections fill it just ahead of the extractor, and what has been used is punched out behind it. |
| `src-tauri/src/unpack/` | One driver per archive type. Files appear under their real name only once they are complete. |
| `src-tauri/src/engine/sets.rs` | Runs the volumes of one archive together in the queue. |
| `src-tauri/src/engine.rs`, `download.rs`, `ui/` | BetterMoonDownloader's queue, downloader and window, extended. |
| `vendor/hatchzip/` | HatchZip's core and its patched libraries. `VENDORED.md` lists the changes. |

RAR archives are read by RARLAB's UnRAR, which opens the volumes itself. A small
hook added to it makes every read wait until those bytes have been downloaded.

## Licences

This project is MIT, like BetterMoonDownloader (© 2026 Koushik). HatchZip is MIT
or Apache-2.0. The full texts are in `licenses/`.

UnRAR has its own licence, which includes this condition:

> UnRAR source code may be used in any software to handle RAR archives without
> limitations free of charge, but cannot be used to develop RAR (WinRAR)
> compatible archiver and to re-create RAR compression algorithm, which is
> proprietary. Distribution of modified UnRAR source code in separate form or as
> a part of other software is permitted, provided that full text of this
> paragraph, starting from "UnRAR source code" words, is included in license, or
> in documentation if license is not available, and in source code comments of
> resulting package.

Download only what you have the right to.
