# RSMIL

**A native SMIL playlist player for digital signage, built in Rust with GStreamer.** Schedule ads, menu boards, and video loops against the wall clock. A screen that powers on halfway through a scheduled clip can seek straight to the part its audience should be seeing.

Open a playlist from disk or over HTTPS. RSMIL looks ahead to the next item, reuses downloaded media across restarts, and checks for playlist updates in the background. A failed update keeps the current schedule on screen.

## Run the player

From the checkout on macOS, install the pinned dependencies and launch RSMIL.

```sh
mise install
mise exec -- cargo run --release --locked
```

Drop a playlist into the launcher, browse for a file, or enter a network URL. Choose **Windowed** or **Full-screen takeover**. Press **Esc** in the presentation or **Stop** in the launcher to finish.

RSMIL keeps one presentation window open through media changes, scheduled gaps, and playlist updates. Windowed playback keeps the size you choose. Full-screen takeover fills the display and hides the cursor except over interactive targets. During gaps the launcher shows that the schedule is waiting for visuals. To leave only the playlist background or black on screen, select **Hide waiting message during gaps** or pass `--blank-idle`. Play, Stop and the status line stay visible while you scroll through settings.

For unattended playback, pass a file or URL directly to the player.

```sh
mise exec -- cargo run --release --locked -- --fullscreen path/to/playlist.smil
```

The player honors the document's timing and repeats. When a finite presentation finishes, the graphical player starts it again as a signage policy. Use `--once` for a single windowed run. Headless playback ends after a finite document unless playlist polling is active.
### Recovery during unattended playback

- The presentation stays open while the player retries startup and schedule errors every five seconds. If an update fails validation, the last valid playlist keeps running.
- A decoder waiting for its first ready signal has 30 seconds. Buffering after startup times out after 30 seconds without an increase in the reported percentage. These limits apply to the decoder. Separate network timeouts apply while downloading to the cache.
- A failed clip with a finite duration keeps its scheduled slot. A failed source with `dur="indefinite"` retries every five seconds in continuous mode. An item with only a natural duration gives way to the next item.
- The launcher reports media and refresh failures without displaying diagnostics on the presentation. For automated checks, `--once` and headless runs report failures through a nonzero exit status.

## SMIL 3.0 compatibility

RSMIL implements a signage-focused subset of SMIL 3.0. Full W3C Language Profile conformance remains incomplete. The table describes the current parser and player. [Official W3C SMIL 3.0 Recommendation](https://www.w3.org/TR/SMIL3/)

| Area | Current support |
| --- | --- |
| Structure and scheduling | Sequential `body` and `seq`, parallel `par`, and nested containers. Concurrent media share a single presentation surface. |
| [Layout](https://www.w3.org/TR/SMIL3/smil-layout.html) | Fixed-size root canvas (omitted layout dimensions default to 960 × 540), nested regions up to 64 levels, and media subregions inside named regions. Pixel and percentage offsets resolve against the parent. Children clip to their ancestors and stack by local `z-index` and activation order. Supports background colors, `showBackground`, and `meet`, `slice`, `fill`, `hidden` and `meetBest` fits. |
| [Visual alignment](https://www.w3.org/TR/SMIL3/smil-layout.html) | Images and video support all nine `mediaAlign` presets, named `regPoint` coordinates in pixels or percentages, and `regAlign` overrides. Layouts now default to top-left placement. Use `mediaAlign="center"` for centered letterboxing or cropping. Without a layout, playback retains its centered fit. |
| Timing and synchronization | `begin`, `end`, `dur`, clock offsets, and `wallclock(...)` with local time, UTC, or a numeric offset. Put absolute starts inside a `par`. Supports `repeatDur`, fractional and indefinite `repeatCount`, and natural-duration loops. A fractional first iteration requires a known duration. |
| [Syncbase timing](https://www.w3.org/TR/SMIL3/smil-timing.html) | Within a `par`, use a sibling’s `id` or `xml:id` in `begin` or `end`. Supports `name.begin`, `name.end`, signed clock offsets, forward references and chains. The end follows the active interval, including repeats and duration limits. |
| [Timing events](https://www.w3.org/TR/SMIL3/smil-timing.html) | Sibling `beginEvent`, `endEvent`, `repeatEvent`, `repeat` and `repeat(n)` in a `par`. Supports signed offsets, `restart` and inherited `restartDefault` with `always`, `whenNotActive` and `never`. |
| [Interactive playback](https://www.w3.org/TR/SMIL3/smil-profile.html) | Character keys with `accesskey(k)`, pointer activation with `activateEvent`, entry and exit with `inBoundsEvent` and `outOfBoundsEvent`, and `focusInEvent` and `focusOutEvent`. Use a parallel or exclusive group for input-based starts. Input can also end a sequence item. |
| [Timing lists](https://www.w3.org/TR/SMIL3/smil-timing.html) | Children of `par` and `excl` accept semicolon-separated `begin` and `end` values combining clock offsets, wall clocks, sibling timing references and events. Duplicate times coalesce. Each interval uses the first eligible end. Children of `seq` take one nonnegative start offset and can list clock-based ends. |
| Active duration | Clock-based `min` and `max`. A parallel group can end on the first child, the last child, all children, or a named child using `endsync`. |
| Fill behavior | `fill` and inherited `fillDefault` support `auto`, `remove`, `freeze`, and `hold`. In a sequence, freeze covers the gap before the next item. Hold keeps the layer until the sequence ends. |
| [Visual transitions](https://www.w3.org/TR/SMIL3/smil-transitions.html) | Head-defined `transition` classes, `transIn` and `transOut` lists, progress ranges and reverse wipes. Supports fades, bar wipes, corner and edge-center box wipes, four-box wipes, barn doors and rectangular iris wipes. Use `fill="transition"` on the preceding item in a sequence to keep its last frame behind the next entrance. Exit effects need a known end time. |
| [Brushes and opacity](https://www.w3.org/TR/SMIL3/smil-extended-media-object.html) | Timed `brush` layers draw solid colors directly. Supports named colors, hex, CSS2 `rgb()` and transparent. Omitted color defaults to transparent. Set `mediaOpacity` on regions or individual visuals and `backgroundOpacity` on layout backgrounds or media subregions using percentages or values from 0 to 1. Inherited brush colors remain unsupported. |
| [Media opacity](https://www.w3.org/TR/SMIL3/smil-extended-media-object.html) | Set `chromaKey` on images, videos or brushes to make a color transparent. `chromaKeyTolerance` sets the inclusive range for each RGB channel and `chromaKeyOpacity` sets the remaining opacity. Region defaults can be overridden per item. For `smilText`, `mediaBackgroundOpacity` controls explicit text backgrounds separately from glyph opacity. Background metadata embedded in image files is unsupported. |
| [Pan and zoom](https://www.w3.org/TR/SMIL3/smil-extended-media-object.html) | Set `panZoom` on a region, image or video. Supply left, top, width and height as comma-separated source pixels or percentages. Areas outside the source stay transparent. Fit and alignment apply to the cropped view. |
| [Animation](https://www.w3.org/TR/SMIL3/smil-animation.html) | Nested `animate` and `set` can change `panZoom`, `soundLevel`, visual `mediaOpacity`, or brush `color`. Brushes also support `animateColor`. Effects can overlap. Supports `values`, `from`, `to`, linear, discrete and spline interpolation, `keyTimes`, `keySplines`, nonnegative clock offsets for begin and end, positive durations, `repeatCount`, `repeatDur` and remove or freeze fill. |
| [Combining animations](https://www.w3.org/TR/SMIL3/smil-animation.html) | `additive="sum"` adds to the current underlying value. `accumulate="sum"` adds the previous iterations’ endpoints. Both work with motion, brush color, media opacity, pan/zoom and sound levels. A lone `by` adds a relative change. A lone `to` follows the underlying animation until frozen and applies immediately in discrete mode. |
| [Animated layout](https://www.w3.org/TR/SMIL3/smil-profile.html) | Inside a named region, nested `animate` and `set` can change media `left`, `top`, `right`, `bottom`, `width`, `height`, `z-index` and `backgroundColor`. Use lengths in pixels or percentages, integer stacking levels and CSS colors. Background color also accepts `animateColor`. Automatic edges follow the parent constraints as the panel moves or resizes. The presentation window keeps its size. |
| [Motion](https://www.w3.org/TR/SMIL3/smil-animation.html) | Nested `animateMotion` moves image and video sub-regions. RSMIL also supports brushes and captions. Coordinate pairs use pixels or percentages from the containing region’s top left. Supports `from`, `to`, `by`, `values` and SVG paths with absolute or relative `M L H V C Z` commands. Paced motion is the default, with approximate arc lengths for cubic curves. Linear, discrete and spline timing are available. Limits are 8,192 points per route and 65,536 per playlist. |
| [Audio levels](https://www.w3.org/TR/SMIL3/smil-layout.html) | `soundLevel` accepts percentages and decibels on regions, audio and video. Nested levels combine with the media level. Use `0%` for silence and `100%` for recorded volume. Software gain is capped at 10× and may clip. Nested `animate` and `set` follow audio buffer timestamps. Each animation interpolates in dB when its keyframes are all in dB, otherwise in linear amplitude. Relative changes use the unit of `by`. |
| [Audio channels](https://www.w3.org/TR/SMIL3/smil-layout.html) | Set `soundAlign` on a region, audio or video. The default is `both`. With stereo input, `left` or `right` keeps only that source channel on its matching speaker. Mono plays on the selected side. Use `set` or discrete `animate` for timed changes. Channel separation requires stereo output. |
| [Media sources](https://www.w3.org/TR/SMIL3/smil-extended-media-object.html) | Generic `ref` supports images, audio and video. Use a MIME `type` or a recognizable file extension. For cached HTTP media, recognized response types guide decoder setup. Omitted `src` gives a zero-duration timing item unless timing is specified. External text and animation documents remain unsupported. |
| [XML Base](https://www.w3.org/TR/xmlbase/) | Media and prefetch URLs resolve against nested `xml:base` declarations starting from the final playlist URL after redirects. Network playlists cannot open local files. Expanded addresses share a 32 MiB budget per playlist. |
| [Media and clipping](https://www.w3.org/TR/SMIL3/smil-extended-media-object.html) | `video`, `audio`, and `img` with relative or absolute sources. Audio and video accept `clipBegin` and `clipEnd` (also `clip-begin` and `clip-end`). Supports normal play time, PAL `smpte-25`, and NTSC drop-frame `smpte` or `smpte-30-drop`. Late joins and clipping depend on seekable media. Named clip markers are unsupported. |
| [Exclusive playback](https://www.w3.org/TR/SMIL3/smil-timing.html) | `excl` plays one child at a time. Supports direct children or ordered `priorityClass` groups with `peers`, `higher`, `lower` and `pauseDisplay`. Paused media keep their decoder position. Deferred items start when selected. |
| [Inline transitions](https://www.w3.org/TR/SMIL3/smil-transitions.html#TransitionEffects-Inline) | Nest `transitionFilter` inside an image, video, brush or `smilText`. The filter uses the parent’s timeline and defaults to a one-second entrance. Set `mode="out"` and an explicit `begin` for a timed exit. Supports offset timing, repeats, freeze, `from`, `to`, `by`, `values`, discrete steps and interpolated keyframes. Active filters override shorthand effects. Later starts win, then later document order. Only the supported visual patterns above are accepted. |
| Repeated wipes | `horzRepeat` and `vertRepeat` tile the wipe pattern across one image, video, brush or caption. The player supports up to 64 effective tiles per transition. Larger patterns fall back to the next supported transition in the list or a cut. Inline filters with larger patterns fail validation. |
| Daily signage schedules | For recurring daily windows, use one looping sequence per priority class. Local `wallclock(R/…/P1D)` windows take priority over a final unscheduled loop. For overnight windows, date the end on the following day (up to 24 local hours). On clock changes, the first occurrence of an ambiguous boundary wins and a missing boundary skips that window. The selected sequence starts on entry. Proof-of-play metadata is ignored. |
| Conditional playback | `switch` selects the first matching child. Inline tests and `customTest` defaults are evaluated before scheduling and prefetch. |
| Content delivery | Whole-resource `prefetch` hints. Partial and bandwidth-limited hints are declined. |
| Inline text | `smilText` supports timed `tev` and `clear` markers with `begin` or `next`, append and replace modes, `br`, `p`, `div`, `span`, and reusable `textStyle` declarations. Supports colors, pixel and percentage font sizes, italics, proportional and monospace fonts, wrapping, alignment, and vertical placement. |
| [Text motion](https://www.w3.org/TR/SMIL3/smil-text.html) | Left-to-right crawl, upward scroll, and line-based jump. Set `textMode`, `textRate`, and `textConceal` on the region, style, or caption. Automatic crawl and scroll fit the full text to the simple duration and ignore cue timing. Use an integer rate in canvas pixels per second for timed fragments. |
| Outside current coverage | Multiple top-level viewports, animation targets outside the parent element, vertical and right-to-left writing, linking, state, and syncbase timing across containers. |

Within an `excl`, give each child an explicit start such as `begin="0s"` or an input trigger. The first priority class is highest. By default a peer stops the current item, a higher priority item pauses it, and a lower priority item waits. Paused peers resume most recent first. Deferred peers start in arrival order. The default `pauseDisplay="show"` leaves the paused picture visible. Use `hide` to remove it or `disable` to dim it and block interaction. An explicit end can expire while the item waits. Exclusive syncbase cues are resolved at observed boundaries, so negative offsets can join late. Live sources may resume at the live edge.

Click an interactive item or use **Tab** and **Shift+Tab** to move focus in document order and **Enter** to activate. **Esc** always closes the presentation. Clicks use the topmost clipped rectangle, including transparent pixels. Pointer entry and exit apply to overlapping media individually. For an idle kiosk waiting on an access key, give the parent `par` a duration such as `indefinite`. Headless playback receives no user input.

Use `begin="clip.repeat(1)"` to trigger on the first repeat, when the second play starts. Event offsets run from the observed event. Joining late skips earlier repeat events. A parent loop resets event listeners and restart limits. With `endsync="last"`, a parallel group ignores unresolved starts. With `endsync="all"`, it waits for every child, so an event that never fires can keep the group open.

For a clip with a natural duration, `begin="clip.end+250ms"` waits for playback to finish. A cue such as `begin="clip.end-1s"` uses the duration reported by the decoder for a single play. Buffering may shift the actual end. If the duration is unknown until completion, the player joins the cue late or skips it if it has expired. Set an explicit duration for predictable overlaps. The validator rejects missing sibling IDs and cyclic dependencies. A cue already scheduled from a predicted end may be inaccurate if a later event changes that end.

For predictable ticker timing, set a finite `dur` and use `textConceal="both"` to enter and leave the screen completely. Without a finite duration, automatic motion defaults to 40 canvas pixels per second. Intrinsic timing uses the final text layout and assumes a 960 × 540 canvas when no layout is declared. Jump mode uses whole rendered rows, with best-effort concealment.

To check whether a playlist uses the supported syntax before putting it on a screen, run `mise exec -- cargo run --locked -- --check path/to/playlist.smil`.

### Choosing content for a device

Use `systemLanguage` for language variants, `systemScreenSize` for minimum display dimensions (height × width), or `systemComponent="urn:gstreamer:element:vp8dec"` to test for a registered GStreamer element. All tests on a branch must pass. Place an unconditional fallback last. Selection happens when a document starts. A later playback error does not select a different branch.

The player reads the device locale and graphical display size. Set `RSMIL_LANGUAGES` (comma-separated language tags), `RSMIL_SCREEN_SIZE` (such as `1080X1920`), or `RSMIL_BITRATE` (bits per second) to set deployment preferences. Unknown screen sizes and bitrates fail the corresponding test. `RSMIL_OS` and `RSMIL_CPU` override operating system and architecture identifiers, including the privacy value `unknown`. Caption, audio description, and voice preferences use `RSMIL_CAPTIONS`, `RSMIL_AUDIO_DESC` and `RSMIL_AUDIO_MODE` (defaults `off`, `off`, `overdub`). [W3C content control](https://www.w3.org/TR/SMIL3/smil-content.html)

## Network playback

- **Cache and offline playback.** Eligible images, audio, and video download on first use. Fresh files are reused. Cached playlists and assets can play offline when their HTTP cache policies permit. Set **Disk cache target** (default 1024 MiB) and **Cache folder** before playback, or pass `--cache-size-mib 4096 --cache-dir /path/to/cache`. For a persistent folder choice, set `RSMIL_CACHE_DIR`. These are device settings. RSMIL trims older cached files first and keeps files in use, so disk usage can temporarily exceed the target. New media larger than the target or 256 MiB, and media of unknown length, stream directly. Select **Stream media without caching** to bypass media caching.
- **Download scheduling.** Two workers fetch active media. A separate worker handles up to four queued lookahead and prefetch hints. Simultaneous requests for the same URL share a transfer. Expired playback requests are skipped before download. Transfers already started can finish and populate the cache. Up to 64 distinct active requests can wait in the queue. Additional requests follow the media failure policy without blocking the schedule.
- **Playlist refresh.** Add `<meta http-equiv="Refresh" content="60"/>` to the playlist head to check every 60 seconds. Unchanged content keeps playing. A valid changed playlist takes effect at the current wall-clock position. Override the interval in the GUI or with `--refresh-seconds N` (`0` disables polling). SMIL defines the metadata element. Periodic polling follows a digital signage convention. [W3C metainformation](https://www.w3.org/TR/SMIL3/smil-metadata.html) · [signageOS playlist updates](https://docs.signageos.io/smil/guides/content-management/updating-content/)

## Deployment

**macOS** is the packaged and tested platform. Run `mise run bundle-macos` to build a relocatable app for your Mac’s architecture. The package includes GStreamer and selected plugins for H.264, WebM/VP8, PNG, and PCM WAV. Linux and Windows playback and packaging remain unverified.

The macOS bundle records native dependencies and plugin licenses. Commercial distributors should review the licenses and codec rights applicable to their build. [GStreamer licensing](https://gstreamer.freedesktop.org/documentation/frequently-asked-questions/licensing.html)
