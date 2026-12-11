# RSMIL

**A native SMIL playlist player for digital signage, built in Rust with GStreamer.** Schedule ads, menu boards, and video loops against the wall clock. A screen that powers on halfway through a scheduled clip can seek straight to the part its audience should be seeing.

Open a playlist from disk or over HTTPS. RSMIL looks ahead to the next item, reuses downloaded media across restarts, and checks for playlist updates in the background. A failed update keeps the current schedule on screen.

## Try the cafeteria screen

The demo rotates through a minute of coffee and pizza ads, a minute of the lunch board, and a minute of the animated snow menu. The three-minute cycle follows the clock, so you can join at any point. [Playlist and media credits](examples/cafeteria/README.md)

From the checkout on macOS, use mise to install the pinned dependencies and start the demo server.

```sh
mise install
mise run serve-cafeteria
```

In a second terminal, launch the player.

```sh
mise exec -- cargo run --release --locked
```

Choose **Network URL**, enter `http://127.0.0.1:8787/cafeteria.smil`, and click **Play**. For a local playlist, choose **Local file → Browse**. For unattended playback, pass the file or URL directly on the command line.

## SMIL 3.0 compatibility

RSMIL implements a signage-focused subset of SMIL 3.0. Full W3C Language Profile conformance remains incomplete. The table describes the current parser and player. [Official W3C SMIL 3.0 Recommendation](https://www.w3.org/TR/SMIL3/)

| Area | Current support |
| --- | --- |
| Structure and scheduling | Sequential `body` and `seq`, parallel `par`, and nested containers. Concurrent visuals use separate windows. |
| Timing and synchronization | `begin`, `end`, `dur`, clock offsets, and `wallclock(...)` with local time, UTC, or a numeric offset. Put absolute starts inside a `par`. Integer and indefinite `repeatCount` require an explicit positive duration. |
| Media and clipping | `video`, `audio`, and `img` with relative or absolute sources. Supports `clipBegin` and `clipEnd` in normal play time. Late joins and clipping depend on seekable media. |
| Content control | Whole-resource `prefetch` hints. Partial and bandwidth-limited hints are declined. |
| Outside current coverage | Layout regions, transitions, animation, smilText, linking, state, conditional selection, exclusive containers, event and syncbase timing, and fractional repeats. |

To check whether a playlist uses the supported syntax before putting it on a screen, run `mise exec -- cargo run --locked -- --check path/to/playlist.smil`.

## Network playback

- **Cache and offline playback.** Eligible images, audio, and video download on first use. Fresh files are reused. Cached playlists and assets can play offline when their HTTP cache policies permit. The disk cache targets 1 GiB. Media over 256 MiB or of unknown length streams directly. Select **Stream media without caching** to bypass media caching.
- **Playlist refresh.** The demo uses `<meta http-equiv="Refresh" content="60"/>` in its head to check every 60 seconds. Unchanged content keeps playing. A valid changed playlist takes effect at the current wall-clock position. Override the interval in the GUI or with `--refresh-seconds N` (`0` disables polling). SMIL defines the metadata element. Periodic polling follows a digital signage convention. [W3C metainformation](https://www.w3.org/TR/SMIL3/smil-metadata.html) · [signageOS playlist updates](https://docs.signageos.io/smil/guides/content-management/updating-content/)

## Deployment

**macOS** is the packaged and tested platform. Run `mise run bundle-macos` to build a relocatable app for your Mac’s architecture. The package includes GStreamer and selected plugins for H.264, WebM/VP8, PNG, and PCM WAV. Linux and Windows playback and packaging remain unverified.

The macOS bundle records native dependencies and plugin licenses. Commercial distributors should review the licenses for their build, applicable codec rights, and the separate terms for the example footage. [GStreamer licensing](https://gstreamer.freedesktop.org/documentation/frequently-asked-questions/licensing.html) · [Demo asset credits](examples/cafeteria/README.md)
