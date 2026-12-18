# knobfx-cli

[![Test](https://github.com/lukpe/knobfx-cli/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/lukpe/knobfx-cli/actions/workflows/test.yml)
[![Build](https://github.com/lukpe/knobfx-cli/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/lukpe/knobfx-cli/actions/workflows/build.yml)

A terminal dashboard that downloads and updates Knob FX for the Akai MPC Sample, on your SD card or in a local folder. The list comes from [samplemods.com](https://samplemods.com).

![The dashboard, with the Knob FX catalog, details of the highlighted one, and what's installed on the SD card](docs/screenshot.png)

## Install

Download the archive for macOS (Apple silicon and Intel) or Linux (x86-64) from the [latest release](https://github.com/lukpe/knobfx-cli/releases/latest), or use the GitHub CLI:

```bash
gh release download --repo lukpe/knobfx-cli --pattern 'knobfx-cli-macos-universal.tar.gz'
```

```bash
tar -xzf knobfx-cli-macos-universal.tar.gz && ./knobfx-cli-macos-universal/knobfx-cli
```

The macOS build isn't notarized by Apple. If you downloaded it with a browser and macOS blocks it, run this first:

```bash
xattr -d com.apple.quarantine knobfx-cli-macos-universal/knobfx-cli
```

## Build it yourself

You need [Rust](https://rustup.rs).

```bash
cargo run --release
```

To have `knobfx-cli` as a command everywhere:

```bash
cargo install --path .
```

With Homebrew's `rustup`, `cargo` is only found after adding this to `~/.zshrc`:

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:$PATH"
```

## Releases

Every commit is tested. A commit on `main` is also built and released as `v0.2.N`, where `N` counts the builds. Change the first two numbers in `Cargo.toml`. Commits that only touch Markdown files or `docs/` are skipped.

## Keys

| Key | Action |
|---|---|
| `↑` `↓` | Move |
| `←` `→` | Page up, page down |
| `Enter` | Details (`↑` `↓` there goes through the list) |
| `d` or `Space` | Download or update |
| `a` | Update all |
| `x` | Remove |
| `o` | Open the page on samplemods.com |
| `/` | Search, `Esc` clears it |
| `s` / `r` | Next sort order / reverse it |
| `i` | Only show what's installed |
| `c` | Check the destination for updates |
| `t` | Choose the SD card or local folder |
| `1` `2` `3` | Catalog, Installed, Activity |
| `T` | Next color theme |
| `m` | Menu |
| `q` | Quit |

## Without the dashboard

```bash
knobfx-cli list --sort stars
knobfx-cli install bathhouse
knobfx-cli check
knobfx-cli update
knobfx-cli remove bathhouse
```

These use the SD card, or `~/Downloads/MPC Knob FX` when there is no card. Choose with `--to card`, `--to folder`, `--card PATH` or `--folder PATH`. They never ask questions: a plugin folder that this tool didn't install is skipped unless you add `--yes`. See `knobfx-cli --help`.

## How it works

- The SD card is found by its `VST2 Plugins` or `MPC-Sample` folder.
- Each ZIP is unpacked and checked in a temporary folder first. A plugin without a 64-bit ARM build can't run on the MPC Sample, so it isn't copied.
- What was installed is recorded in `.samplemods-knobfx.json` next to `VST2 Plugins`. Only folders in that record are removed.
- Plugins you copied by hand are matched by name and compared by version.
- Paid Knob FX, and those not released as a ZIP on GitHub, have a link to their website instead.
- GitHub allows 60 requests an hour without signing in. The tool uses `GITHUB_TOKEN`, `GH_TOKEN` or the `gh` login when there is one, and sends it only to GitHub.

## Credits

- Catalog data: [Sample Mods](https://samplemods.com), CC BY 4.0.
- Interface: [Cursive](https://github.com/gyscos/cursive), MIT. The color themes and layout are adapted from its `showcase` example, Copyright (c) 2015 Alexandre Bury. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- Each Knob FX belongs to its maker.

Not affiliated with Akai Professional or inMusic Brands.

## License

[MIT](LICENSE)
