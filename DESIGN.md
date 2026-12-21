---
name: tern
description: Coastal-Tern design system — crisp, ocean-slate precision instrument for terminal and browser coding agents.
colors:
  sea-spray-cyan: "#7dcfff"
  tidal-teal: "#5ec2b7"
  seafoam-sage: "#8bd59c"
  lighthouse-amber: "#f2c16b"
  coral-reef: "#f07a86"
  twilight-violet: "#a69bd4"
  deep-pelagic: "#11151c"
  harbor-slate: "#171d27"
  hull-slate: "#1d2431"
  storm-border: "#2c3647"
  mist-white: "#e6ecf5"
  pebble-muted: "#9eaabd"
  fog-dim: "#8b97aa"
  sea-salt-bg: "#f8f9fb"
  driftwood-surface: "#eef2f6"
  shoal-surface: "#e4eaf1"
  chalk-border: "#cfd7e3"
  ink-slate: "#16181d"
  deep-cyan-light: "#0e6599"
  deep-teal-light: "#0f766e"
typography:
  display:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "2rem"
    fontWeight: 500
    lineHeight: 1.2
    letterSpacing: "-0.03em"
  headline:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "1rem"
    fontWeight: 500
    lineHeight: 1.4
    letterSpacing: "0em"
  title:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "12px"
    fontWeight: 500
    lineHeight: 1.4
    letterSpacing: "0em"
  body:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "13px"
    fontWeight: 400
    lineHeight: 1.55
    letterSpacing: "0em"
  prose:
    fontFamily: "system-ui, -apple-system, BlinkMacSystemFont, \"Segoe UI\", Roboto, sans-serif"
    fontSize: "1.05rem"
    fontWeight: 400
    lineHeight: 1.6
    letterSpacing: "0em"
  label:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "12px"
    fontWeight: 500
    lineHeight: 1.4
    letterSpacing: "0em"
rounded:
  xs: "4px"
  sm: "6px"
  tool: "8px"
  md: "8px"
  composer: "10px"
  lg: "10px"
  xl: "12px"
spacing:
  2xs: "4px"
  xs: "8px"
  sm: "12px"
  md: "16px"
  lg: "20px"
  xl: "24px"
components:
  button-cli:
    backgroundColor: "transparent"
    textColor: "{colors.pebble-muted}"
    rounded: "{rounded.md}"
    padding: "6px 12px"
  button-cli-ok:
    backgroundColor: "{colors.sea-spray-cyan}"
    textColor: "{colors.deep-pelagic}"
    rounded: "{rounded.md}"
    padding: "6px 12px"
  button-cli-warn:
    backgroundColor: "transparent"
    textColor: "{colors.lighthouse-amber}"
    rounded: "{rounded.md}"
    padding: "6px 12px"
  button-cli-no:
    backgroundColor: "transparent"
    textColor: "{colors.coral-reef}"
    rounded: "{rounded.md}"
    padding: "6px 12px"
  composer-send:
    backgroundColor: "{colors.sea-spray-cyan}"
    textColor: "{colors.deep-pelagic}"
    rounded: "{rounded.sm}"
    padding: "2px 10px"
  composer-stop:
    backgroundColor: "transparent"
    textColor: "{colors.lighthouse-amber}"
    rounded: "{rounded.sm}"
    padding: "2px 10px"
  pill-count:
    backgroundColor: "transparent"
    textColor: "{colors.fog-dim}"
    rounded: "0"
    padding: "0"
  pill-experimental:
    backgroundColor: "transparent"
    textColor: "{colors.fog-dim}"
    rounded: "0"
    padding: "0"
  tool-card:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.mist-white}"
    rounded: "{rounded.tool}"
    padding: "6px 12px"
  input-field:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.mist-white}"
    rounded: "{rounded.md}"
    padding: "8px 10px"
  tab-active:
    backgroundColor: "{colors.hull-slate}"
    textColor: "{colors.mist-white}"
    rounded: "{rounded.sm}"
    padding: "4px 10px"
  modal-card:
    backgroundColor: "{colors.deep-pelagic}"
    textColor: "{colors.mist-white}"
    rounded: "{rounded.lg}"
    padding: "14px"
---

# Design System: tern

## Overview

**Creative North Star: "The Coastal Instrument"**

`tern` is built like a calibrated maritime instrument rather than a marketing dashboard. Every web surface — the local `tern serve` workbench, the experimental Cloudflare/WASM browser edition, and the public installer page — shares an ocean-slate palette, hairline structural framing, and monospace discipline that keep diffs, tool calls, and telemetry immediately legible at rest and during streaming turns.

The system rejects heavy SaaS chrome: no neon glows, no gradient hero blobs, no decorative stock photography, and no oversized marketing cards. Chrome stays quiet: Sea-Spray Cyan is the single accent (primary actions, focus, selection, and the ASCII tern emblem), while sage, amber, coral, and violet carry semantic status or data meaning only. Tool names, section labels, and icons use neutral text roles instead of extra hues.

**Key Characteristics:**
- Dark-first ocean-slate canvas (`#11151c`) with a calibrated light theme (`[data-theme="light"]`) declared inside `@layer tern-tokens` so user `theme.css` overrides always win cleanly.
- Monospace-first operational density (`13px` base, `1.55` line height) across workbench surfaces, with system sans-serif reserved for editorial prose on `docs/index.html`. Weights stay between 400 and 500, labels use sentence case with no tracking, and spacing follows a 4px grid.
- Flat, hairline-framed panes (`1px solid var(--border)`) by default, reserving deep ambient elevation exclusively for modals, overlays, and slide-over mobile drawers.
- Zero-dependency static HTML/CSS/JS implementation with native `color-mix()` tints instead of heavy theme frameworks.

## Colors

A cool maritime dark palette anchored in deep pelagic slate, punctuated by high-legibility semantic signals and paired with a crisp coastal daylight mode.

### Primary
- **Sea-Spray Cyan** (`#7dcfff`, `--accent`; light mode **Deep Cyan Light** `#0e6599`): The single accent — filled primary actions (`.cli-btn.ok`, `.composer-mini.send`), focus rings, selection, composer prompt, and the ASCII tern emblem (the screen's one saturated moment).

### Secondary
- **Tidal Teal** (`#5ec2b7`, `--blue` / `--teal`; light mode **Deep Teal Light** `#0f766e`): Data series and inline content links only; not section headings or tool chrome.

### Tertiary
- **Seafoam Sage** (`#8bd59c`, `--sage`; light `#1e7a4c`): Success status only — completed tool status, saved key state, `auto-edit` mode, and diff additions.
- **Lighthouse Amber** (`#f2c16b`, `--amber`; light `#8a4f08`): Running tool spinners, streaming composer border, missing-key state, experimental status text (`.exp-pill`), stop buttons, and caution states.
- **Coral Reef** (`#f07a86`, `--red` / `--coral`; light `#c82829`): Errors, failed tool status, YOLO/destructive mode, destructive actions (`.cli-btn.no`, `.qa-btn.danger`), and negative diff deletions.
- **Twilight Violet** (`#a69bd4`, `--reasoning`; light `#694ea3`): Token-chart data series only; reasoning blocks use neutral muted text and borders.

### Neutral
- **Deep Pelagic** (`#11151c`, `--bg`; light **Sea-Salt** `#f8f9fb`): Primary application canvas, code/tool output wells, and modal bodies.
- **Harbor Slate** (`#171d27`, `--surface`; light **Driftwood Surface** `#eef2f6`): Secondary pane fills, modal headers, input fields, and code editors.
- **Hull Slate** (`#1d2431`, `--surface-2`; light **Shoal Surface** `#e4eaf1`): Elevated nested surfaces and active subtle fills inside the WASM workbench.
- **Storm Border** (`#2c3647`, `--border`; light **Chalk Border** `#cfd7e3`): Crisp 1px structural dividers, pane separators, and component outlines.
- **Mist White** (`#e6ecf5`, `--text`; light **Ink Slate** `#16181d`): Primary foreground copy and code.
- **Pebble Muted** (`#9eaabd`, `--muted`; light `#4a5260`): Secondary labels, tool summaries, inactive buttons, and supporting prose.
- **Fog Dim** (`#8b97aa`, `--dim`; light `#5f6876`): Metadata, timestamps, line numbers, placeholders, and bottom status bar chrome (calibrated for >=4.5:1 WCAG AA contrast across all surfaces).

### Named Rules
**The Cascade Layer Rule.** All built-in Coastal-Tern tokens live inside `@layer tern-tokens` (above `@layer tern-wasm-base`), so unlayered user `~/.config/tern/theme.css` or `.tern/theme.css` overrides always win without `!important`.

**The Signal-Only Accent Rule.** Never flood large surfaces with saturated fills; keep semantic accents to borders, glyphs, text, and subtle `color-mix()` washes (`6%`–`22%` opacity) so status shifts remain unmistakable.

## Typography

**Workbench & UI Font:** `ui-monospace, "SF Mono", Menlo, Monaco, Consolas, "Liberation Mono", monospace` (`--font-mono` / `--mono`), giving code, tool output, diffs, and controls a single crisp rhythm with zero webfont loading latency.
**Marketing & Docs Prose Font (`docs/index.html`):** `system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif` (`--sans`), paired with monospace headings and install commands.

### Hierarchy
- **Display** (500, `2rem`, `1.2` line-height, `-0.03em` tracking): Landing page hero wordmark (`docs/index.html` `h1`).
- **Headline** (500, `1rem`, `1.4` line-height): Modal dialog titles (`.modal-head h2`) in primary text.
- **Title** (500, `12px`, `1.4` line-height, no tracking, sentence case): Section labels (`.sb-head`, `.sb-head-inline`) in muted text.
- **Body** (400, `13px`, `1.55` line-height): Default workbench text, transcript messages, composer input, and inspector panels (`16px` on mobile `#input` to prevent iOS zoom).
- **Prose** (400, `1.05rem`, `1.6` line-height, `52ch` max measure): Taglines and explanatory paragraphs on `docs/index.html`.
- **Label** (500, `12px`, no uppercase or tracking): Counts, status labels, tool meta, and bottom status bar metadata use quiet neutral text.

## Layout

Workbench surfaces (`cloudflare/public/`, `crates/tern-serve/src/ui.html`) use a full-viewport (`100dvh`, `overflow: hidden`) 3-column collapsible shell separated by `1px` `.pane-divider` hairlines:
- **Left rail (`.pane-files`):** `272px` fixed width (`256px` at `<=1120px`), collapsing into a `min(86vw, 320px)` slide-over drawer at `<=900px`.
- **Center pane (`.pane-main`):** Flexible fluid transcript, composer, and bottom status bar (`padding: 8px 12px` on mobile with `env(safe-area-inset-bottom)`).
- **Right sidebar (`.pane-sidebar`):** `280px` fixed width (`256px` at `<=1120px`), collapsing into a `min(86vw, 320px)` slide-over drawer at `<=900px`.
- **Landing / Docs container (`docs/index.html`):** Centered single-column `.wrap` (`max-width: 740px`, `padding: 64px 24px 80px`) with `44px` section cadence and `1px solid var(--border)` top rules.
- **Modal widths:** Three fixed ceilings — `.modal-sm` (`480px`), `.modal-md` (`640px`), and `.modal-wide` (`860px`), capped at `88vh` height.
- **Breakpoints:** `1120px` (compact side rails), `900px` (mobile header bar + slide-over drawers + 2-column stats/shortcut grids), `480px` (single-column stats rings, compact emblem, hide secondary status items).

## Elevation & Depth

Default panes sit completely flat on the Deep Pelagic canvas, separated by `1px` Storm Border hairlines and subtle `color-mix()` tonal tinting (`42%`–`60%` surface blend). Elevation is reserved strictly for floating layers that interrupt the workspace.

**Shadow Vocabulary:**
- **Overlay Ambient (`--shadow`):** `0 18px 48px rgba(0, 0, 0, 0.48)` in dark mode (`0 18px 48px rgba(29, 41, 57, 0.16)` in light mode) — applied only to `.modal-card`, `.auth-card`, and open mobile slide-over drawers.
- **Focus Ring:** `2px solid var(--accent)` with `2px` offset on `:focus-visible` and `.composer-box:focus-within`; no colored glow shadows.
- **Backdrop Blur:** `blur(4px)` on `.auth-overlay`; modal backdrops are plain `--scrim`.

### Named Rules
**The Flat Pane Rule.** Never add drop shadows to resting cards, tool blocks, sidebars, or buttons; reserve `--shadow` strictly for modal dialogs, auth overlays, and open mobile drawers.

## Shapes

Compact, utilitarian corner radii scale proportionally with container size, always paired with `1px` crisp borders:
- **Keycaps & small tags (`4px`–`6px`):** `kbd`, `.tpl-pill`, `.ws-btn`, `.icon-btn`, `.exp-pill` (plain text).
- **Standard controls (`8px`):** `.cli-btn`, `.qa-btn`, `.composer-mini`, `.field-input`, `.field-textarea`, `.entry-tool`, `.code-editor`, `.code-preview`.
- **Cards & panels (`10px`):** `.sb-provider-card`, `.provider-card`, `.provider-config-panel`, `.welcome-more-body`, `.composer-box`, `.modal-tabs`, `.stats-breakdown`.
- **Dialogs (`12px`):** `.modal-card`, `.auth-card`.
- **Counts & status:** quiet mono text with no pill fill or 999px radius (`.pill-count`, `.key-badge`, `.mini-tag`).

## Components

### CLI & Action Buttons (`.cli-btn`, `.qa-btn`, `.composer-mini`)
Tactile, 8px controls with one clear primary action per view.
- **Anatomy:** `1px solid var(--border)`, `8px` radius, transparent fill, Pebble Muted text. `.ok` is the filled Sea-Spray Cyan primary action (`color: var(--bg)`); `.warn` and `.no` stay border + semantic text.
- **Variants & States:** Hover shifts border/text to primary or muted with a `6%`–`10%` `color-mix()` wash. Keyboard focus uses `2px solid var(--accent)` with `2px` offset.

### Status & Counts (`.pill-count`, `.key-badge`, `.mini-tag`, `.exp-pill`)
Quiet mono text beside headings, file counts, and provider controls — no pill fills or tracked uppercase.
- **Anatomy:** `.pill-count` uses `min-width: 0`, no border or background, Fog Dim `12px` text. `.exp-pill` is plain `12px` Fog Dim text. Status tags (`.key-badge`, `.mini-tag`) use semantic text color only (`sage` saved, `amber` needed, `muted` demo).

### Composer & Form Inputs (`.composer-box`, `.field-input`)
Terminal-inspired input frames that communicate run state directly through border and ring color.
- **Anatomy:** `.composer-box` (`10px` radius, `8px 12px` padding, `55%` Harbor Slate wash) pairs a Sea-Spray Cyan prompt glyph with an auto-growing transparent `#input` and right-aligned `.composer-mini` actions. `.field-input` (`8px` radius, `8px 10px` padding, Harbor Slate fill, `1px solid var(--border)`).
- **States:** `:focus-within` shifts border to Sea-Spray Cyan with a `2px` outline; `.streaming` shifts the border to Lighthouse Amber; `.yolo` shifts to Coral Reef. No glow shadows.

### Interactive Tool Call Cards (`.entry-tool`)
Collapsible, low-noise execution records that surface live status at a glance and expand into scrollable monospace output.
- **Anatomy:** `8px` radius, `1px` Storm Border, `45%` Harbor Slate wash. Header button (`.tool-head`, `6px 12px` padding) arranges a 16px line icon, tool name, truncated summary, and right-aligned status. Expanded `.tool-body` sits on Deep Pelagic (`8px 12px`, `max-height: 300px`, `1px` top divider).
- **States:** Default glyph uses muted text and the name uses primary text; `.running` turns the status Lighthouse Amber with a `10px` rotating `.tool-spin` ring (`0.7s linear infinite`); `.done` shows sage `done`; `.error` turns status Coral Reef with a `45%` red border and red output text.

### Navigation & Segmented Tabs (`.modal-tabs`, `.tab-btn`, `docs` `.tab`)
Tightly grouped monospace mode switchers with zero underline clutter.
- **Anatomy:** `.modal-tabs` wraps `.tab-btn` items (`4px 10px`, `6px` radius) inside an `8px`-radius Deep Pelagic track (`4px` padding, `1px solid var(--border)`). Active `.tab-btn.active` takes a `12%` Sea-Spray Cyan wash, primary text, and `500` weight.

### Modals & Auth Overlay (`.modal-card`, `.auth-card`)
Focused, elevated instrument panels with crisp header/body/footer bands and subtle backdrop blur.
- **Anatomy:** `.modal-card` (`12px` radius, Deep Pelagic fill, `1px solid var(--border)`, `--shadow`) splits into a Harbor Slate `.modal-head` (`12px 16px`), scrollable `.modal-body` (`16px`), and tinted `.modal-foot` (`12px 16px`). Enters with `pop-in` (`160ms var(--ease)`, `8px` vertical rise + `0.985` scale).

## Do's and Don'ts

### Do:
- **Do** declare and reference Coastal-Tern CSS variables inside `@layer tern-tokens` so user `theme.css` overrides work automatically across light and dark modes.
- **Do** use `color-mix(in srgb, var(--token) <pct>%, transparent)` for hover washes, focus rings, and state tints instead of hardcoding new hex values.
- **Do** keep workbench interfaces monospace (`--mono`, `13px` base) with `1px` hairline borders, flat resting panes, sentence-case labels, and a 4px spacing grid.
- **Do** reserve `--shadow` strictly for modals, auth overlays, and open mobile drawers.
- **Do** use one inline SVG line-icon set (16px, 1.5 stroke, `currentColor`) and visible `2px solid var(--accent)` `:focus-visible` outlines.
- **Do** keep all web UIs zero-dependency static HTML/CSS/JS.

### Don't:
- **Don't** introduce neon glows, gradient hero blobs, decorative stock photos, or oversized SaaS marketing cards.
- **Don't** add React, Tailwind, or a JS bundler build step to `cloudflare/public/`, `crates/tern-serve/src/ui.html`, or `docs/index.html`.
- **Don't** use saturated solid fills for routine secondary actions; reserve the Sea-Spray Cyan fill for the primary action (`.cli-btn.ok`, `.composer-mini.send`).
- **Don't** drop mobile `#input` font size below `16px` at `<=900px` (prevents iOS viewport auto-zoom).
