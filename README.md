> [!WARNING]
> **CERTIFIED AI SLOP — 100% Organic Neural Prompts Inside**
>
> This entire codebase was forged on pure enthusiasm, questionable amounts of coffee, and relentless AI prompting. Against all odds, it compiles in clean Rust with zero `clippy` warnings, ships as a tiny self-contained binary, and actually works. Use at your own risk — no warranties, no refunds.

# AniStream

Minimalist cross-platform BitTorrent anime video streamer and tracker client (`MyAnimeList` / `Shikimori`) built with Rust (`egui` + `librqbit`).

## Screenshots

<p align="center">
  <img src="docs/screenshots/search_view.png" alt="AniStream Search View" width="850">
  <br>
  <sub>Search, episode &amp; track selection, and customizable Braille background art</sub>
</p>

<p align="center">
  <img src="docs/screenshots/tracker_list.png" alt="AniStream MyAnimeList / Shikimori Tracker List" width="850">
  <br>
  <sub>MyAnimeList / Shikimori tracker list with interactive scoring and episode controls</sub>
</p>

## Features

- **Direct BitTorrent Streaming:** Start watching immediately without waiting for full downloads, using `IINA` or `mpv` with live JSON IPC playback synchronization.
- **MyAnimeList & Shikimori Sync:** Automatic `Watching` status promotion, episode progress tracking with rollback & season-mismatch guards, interactive `0–10` scoring, smart sequel/season candidate matching, and one-click links to open anime pages in your browser.
- **Offline Library & History:** Queue packs/episodes for offline viewing, manage per-episode watch progress, and switch external audio/subtitle tracks cleanly.
- **Modular Desktop UI:** Four built-in color themes (`Modular Dark`, `Phosphor CRT`, `Industrial Steel`, `Paper Light`), customizable bottom-left ASCII / Unicode Braille background art, `EN` / `RU` localization, and a built-in `DEBUG` log dock.
- **CLI Companion (`anistream`):** Headless search, interactive streaming, tracker list browsing, OAuth setup, and rating (`anistream rate <anime_id> <0-10>`).

## Requirements

- **macOS:** [IINA](https://iina.io/) (with `iina-cli`) or [mpv](https://mpv.io/)
- **Windows / Linux:** [mpv](https://mpv.io/)

> [!NOTE]
> On **macOS**, unsigned release bundles downloaded from GitHub may be flagged by Gatekeeper. Clear the quarantine attribute before launching:
> ```bash
> xattr -cr AniStream.app
> ```

## Building from Source

Requires Rust `1.88+` (edition `2024`).

```bash
# Release binaries (target/release/anistream-gui & target/release/anistream)
cargo build --release --workspace

# macOS .app bundle (dist/AniStream.app with pixel .icns icon)
./scripts/build_macos_app.sh
```

## OAuth2 Tracker Setup

Configure credentials in `SETTINGS -> TRACKER` (or via `anistream auth`):

- **MyAnimeList (PKCE):** Create an app at [myanimelist.net/apiconfig](https://myanimelist.net/apiconfig) (`App Type: Other`, `Redirect URL: http://localhost`), paste your `Client ID`, authorize in browser, and paste the code/redirect URL.
- **Shikimori:** Create an app at [shikimori.one/oauth/applications/new](https://shikimori.one/oauth/applications/new) with `Redirect URI: urn:ietf:wg:oauth:2.0:oob` and scope `user_rates`, then enter your `Client ID` and `Client Secret`.

## Troubleshooting

### Linux (Wayland / Hyprland): `mpv` opens and closes immediately

When using `vo=gpu-next` (Vulkan / `libplacebo`), Hyprland and some Wayland compositors can trigger a color-management protocol conflict (`VK_ERROR_SURFACE_LOST_KHR` / Wayland display fd error), causing `mpv` to close right after the first frame.

Add `target-colorspace-hint=no` to `~/.config/mpv/mpv.conf`:

```bash
echo "target-colorspace-hint=no" >> ~/.config/mpv/mpv.conf
```

If the issue persists, switch video output to `vo=gpu` (or `vo=gpu` with `gpu-api=opengl`) in `~/.config/mpv/mpv.conf`.

## Disclaimer

AniStream is strictly a client tool for the BitTorrent protocol and public tracker metadata/list APIs (`MyAnimeList` and `Shikimori`). It does not host, index, cache, or distribute any media files or copyrighted content. Users are solely responsible for complying with applicable laws in their jurisdiction.

## License & Credits

Licensed under the **GNU General Public License v3.0** — see [LICENSE](LICENSE) for full terms.

Crafted by **7angel**.
