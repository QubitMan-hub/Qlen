# Qlen Brand & UI Design System (`DESIGN.md`)

Qlen is a zero-copy, bloat-free screen and game recorder. Its visual language follows **Swiss industrial precision** (inspired by Leica optics, Braun/Teenage Engineering hardware, Linear, and Raycast): calm matte obsidian surfaces, razor-sharp snow-white typography, subtle hairline borders, and **one purposeful vermilion-red signal accent**.

---

## 1. Brand Mark: Split Aperture Q (Concept D)

- **Symbol:** A bold snow-white circular lens ring (`#F4F4F5`) intersected cleanly at the bottom-right by a 45-degree capsule tail forming an unmistakable **Q**.
- **Functional state encoding:** The capsule tail doubles as Qlen's live status indicator across the desktop icon, system tray, and floating HUD:
  - **Idle:** `#A1A1AA` (neutral silver)
  - **Replay Armed:** `#F59E0B` (warm amber)
  - **Recording:** `#FF3B30` (vermilion signal red)
- **Canonical assets:**
  - `assets/icons/qlen-app.svg` (512x512 rounded-square desktop icon)
  - `assets/icons/qlen-mark.svg` (transparent mark for docs, empty states, About dialog)
  - `assets/icons/qlen-tray-idle.svg` / `qlen-tray-armed.svg` / `qlen-tray-rec.svg` (optical-weight 16px/32px system tray icons)
  - `assets/icons/qlen.ico` & `assets/icons/png/` (raster exports for Windows/macOS/Linux installers)

---

## 2. Color Palette (Obsidian / Snow / Vermilion)

All UI surfaces and native components MUST import or mirror `ui/tokens.css`. Never use harsh pure black (`#000000`) for panels, neon RGB gamer gradients, or rainbow badges.

| Token | Hex / Value | Usage |
| :--- | :--- | :--- |
| `--qlen-bg-canvas` | `#0B0C10` | Window backdrop, video player letterbox |
| `--qlen-bg-surface` | `#111318` | Library grid, sidebar, main panels |
| `--qlen-bg-elevated` | `#171A21` | Cards, menus, modals, floating HUD pill |
| `--qlen-bg-hover` | `#1E222B` | Subtle hover highlight on buttons/rows |
| `--qlen-bg-active` | `#252A36` | Active tab, selected clip card |
| `--qlen-border-subtle` | `rgba(255,255,255,0.06)` | Hairline dividers |
| `--qlen-border-default` | `rgba(255,255,255,0.10)` | Card edges, input borders, pill borders |
| `--qlen-rim-top` | `rgba(255,255,255,0.16)` | 1px top-edge light catch on elevated pills/icons |
| `--qlen-text-primary` | `#F4F4F5` | Headings, active labels, timestamps |
| `--qlen-text-secondary` | `#A1A1AA` | Metadata (resolution, FPS, duration, size) |
| `--qlen-text-muted` | `#71717A` | Hotkey hints, secondary captions |
| `--qlen-accent` | `#FF3B30` | Record dot/CTA, active trim handle, primary action |
| `--qlen-status-armed` | `#F59E0B` | Replay buffer armed indicator |
| `--qlen-status-saved` | `#22C55E` | Clip saved / copied to clipboard toast |

**Discipline rule:** Vermilion `#FF3B30` is reserved strictly for **recording state, the active playhead/trim handle, and the single primary action** on screen. If everything is red, nothing is.

---

## 3. Typography & Layout Rules

- **System native UI font stack** (zero bundled webfont payload, instant paint, native OS legibility):
  - UI copy: `-apple-system, BlinkMacSystemFont, "Segoe UI Variable", "Segoe UI", Inter, sans-serif`
  - Timestamps, bitrates, FPS, hotkeys: `ui-monospace, "SF Mono", "Cascadia Code", Consolas, monospace` with `font-variant-numeric: tabular-nums` so ticking timers never jitter horizontally.
- **Hierarchy:**
  - Window / clip title: `15px` (`600`), `#F4F4F5`
  - Control labels / body: `13px` (`500`), `#F4F4F5`
  - Metadata / hotkey pills: `12px` (`400`), `#A1A1AA`
- **Spacing:** Clean `4px` base grid (`8px` compact gaps, `12px` card padding, `16px` panel gutters). Plenty of breathing room; never crowd two similar buttons next to each other.

---

## 4. Core Surfaces (Minimal Chrome Everywhere)

### A. System Tray Menu (95% of daily interaction)
- Compact native OS menu, no custom webview needed:
  - Status header: `Qlen  ·  Replay Armed (2m)` or `Recording  ·  01:14`
  - `Save Replay Clip` (`Alt+F10`)
  - `Start / Stop Recording` (`Alt+F9`)
  - `Drop Bookmark` (`Alt+M`, visible while recording)
  - Divider
  - `Target: Display 1 / Active Window / Region`
  - `Open Library`
  - `Settings` / `Quit`

### B. Floating Recording HUD (Capture-Excluded)
- Tiny pill (`height: 28px`, `--qlen-bg-elevated` at 90% opacity, `backdrop-filter: blur(12px)`, `1px` rim highlight, excluded from capture via `WDA_EXCLUDEFROMCAPTURE` / macOS `SCContentFilter`).
- Shows ONLY: pulsing `#FF3B30` dot + tabular `00:42` timer (or quiet `#F59E0B` dot when armed). Brief 2-second emerald toast (`Saved 38s clip`) on `Alt+F10`.

### C. On-Demand Library & 10-Second Clip Viewer (`qlen-ui-shell`)
- Spawns only when opened; terminates cleanly on close (`0 MB` idle UI RAM).
- **Library view:** Clean 16:9 thumbnail grid with subtle duration pill (`0:42`) bottom-right, source app name, and date. Minimal top bar: search + `All / Clips / Recordings` filter + Settings gear.
- **Clip viewer (pro minimal player):**
  - Clean full-bleed `#0B0C10` stage. Single fullscreen toggle (never duplicate controls). Single click toggles play/pause (debounced cleanly against double-click fullscreen).
  - Compact timeline scrubber with vermilion trim handles (`In` / `Out`) and small amber ticks for `Alt+M` markers.
  - **One clean action row** below the timeline:
    - Primary button (`#FF3B30` or crisp snow pill): **Share** (opens compact popover: `Discord 10 MB`, `Nitro 50 MB`, `Original`, `YouTube`, `9:16 Vertical`, `GIF`, with instant clipboard copy)
    - Secondary subtle controls: **Audio Mix** (per-track sliders for Game / Voice / Mic / Music), **Trim Save**, **Show in Folder**, **More (`...`)**.
  - Advanced options (codec, bitrate, HDR, cursor auto-zoom, disk ring fallback) live cleanly inside **Settings** or a collapsible export drawer so the default workspace stays calm and uncluttered.

---

## 5. Accessibility, Polish & Zero AI-Slop Rules

- **Zero nested cards:** Never place bordered cards inside bordered cards. Use flat surface elevation (`#0B0C10` vs `#111318`) and crisp `1px` hairline dividers (`rgba(255,255,255,0.07)`).
- **Zero decorative badge/pill spam:** Never stamp marketing pills (e.g. `NVENC Zero-Copy`, `CLIP`, `HDR10`) onto titlebars or thumbnail corners. Use quiet monochrome metadata (`1440p · 60fps · 48 MB`) and a single bottom-right duration tag.
- **Authored SVG icons only:** Never use Unicode arrows, stars, or emojis (`←`, `★`, `▾`, `▸`) as UI icons. Use a single consistent `1.65px`-stroke SVG icon set.
- **Native list menus over mini-card grids:** Popovers (Share, Audio Mix, Tray) use flat vertical rows with subtle hover tint, keyboard `Esc` dismissal, and zero clipping inside `overflow: hidden` containers.
- **Browser surface polish:** Style `::selection`, `:focus-visible`, hairline range sliders, and `tabular-nums` timers from `ui/tokens.css`.
- **Contrast & shortcuts:** All text meets WCAG AA+ contrast (`#F4F4F5` on `#111318` is `16.8:1`; `#A1A1AA` on `#111318` is `7.2:1`). Every primary action has a keyboard shortcut (`Space` play/pause, `I`/`O` trim in/out, `M` bookmark, `Y` YouTube, `F` fullscreen, `Esc` close popover).
- **Motion discipline:** Respect `prefers-reduced-motion`. Use crisp `120ms` state transitions; zero decorative bounce or pulsing gradients.
