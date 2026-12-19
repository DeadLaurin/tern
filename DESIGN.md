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
    fontWeight: 600
    lineHeight: 1.2
    letterSpacing: "-0.03em"
  headline:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "0.96rem"
    fontWeight: 600
    lineHeight: 1.4
    letterSpacing: "0em"
  title:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "0.8rem"
    fontWeight: 500
    lineHeight: 1.4
    letterSpacing: "0.14em"
  body:
    fontFamily: "ui-monospace, \"SF Mono\", Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "13.5px"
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
    fontSize: "0.82em"
    fontWeight: 600
    lineHeight: 1.35
    letterSpacing: "0.09em"
rounded:
  xs: "5px"
  sm: "6px"
  tool: "7px"
  md: "8px"
  composer: "9px"
  lg: "10px"
  xl: "12px"
  pill: "999px"
spacing:
  2xs: "4px"
  xs: "6px"
  sm: "8px"
  md: "10px"
  lg: "14px"
  xl: "24px"
components:
  button-cli:
    backgroundColor: "{colors.deep-pelagic}"
    textColor: "{colors.pebble-muted}"
    rounded: "{rounded.sm}"
    padding: "4px 11px"
  button-cli-ok:
    backgroundColor: "{colors.deep-pelagic}"
    textColor: "{colors.seafoam-sage}"
    rounded: "{rounded.sm}"
    padding: "4px 11px"
  button-cli-warn:
    backgroundColor: "{colors.deep-pelagic}"
    textColor: "{colors.lighthouse-amber}"
    rounded: "{rounded.sm}"
    padding: "4px 11px"
  button-cli-no:
    backgroundColor: "{colors.deep-pelagic}"
    textColor: "{colors.coral-reef}"
    rounded: "{rounded.sm}"
    padding: "4px 11px"
  composer-send:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.sea-spray-cyan}"
    rounded: "{rounded.xs}"
    padding: "2px 8px"
  composer-stop:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.lighthouse-amber}"
    rounded: "{rounded.xs}"
    padding: "2px 8px"
  pill-count:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.pebble-muted}"
    rounded: "{rounded.pill}"
    padding: "0 6px"
  pill-experimental:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.lighthouse-amber}"
    rounded: "{rounded.pill}"
    padding: "1px 7px"
  tool-card:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.mist-white}"
    rounded: "{rounded.tool}"
    padding: "6px 10px"
  input-field:
    backgroundColor: "{colors.harbor-slate}"
    textColor: "{colors.mist-white}"
    rounded: "{rounded.sm}"
    padding: "7px 10px"
  tab-active:
    backgroundColor: "{colors.hull-slate}"
    textColor: "{colors.sea-spray-cyan}"
    rounded: "{rounded.xs}"
    padding: "3px 10px"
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

The system rejects heavy SaaS chrome: no neon glows, no gradient hero blobs, no decorative stock photography, and no oversized marketing cards. Color is rationed as signal — cyan marks active focus and prompt affordances, teal marks links and tool invocations, sage confirms completion, amber warns or marks active streaming, coral flags errors or destructive modes, and violet isolates model reasoning.

**Key Characteristics:**
- Dark-first ocean-slate canvas (`#11151c`) with a calibrated light theme (`[data-theme="light"]`) declared inside `@layer tern-tokens` so user `theme.css` overrides always win cleanly.
- Monospace-first operational density (`13.5px` base, `1.55` line height) across workbench surfaces, with system sans-serif reserved for editorial prose on `docs/index.html`.
- Flat, hairline-framed panes (`1px solid var(--border)`) by default, reserving deep ambient elevation exclusively for modals, overlays, and slide-over mobile drawers.
- Zero-dependency static HTML/CSS/JS implementation with native `color-mix()` tints instead of heavy theme frameworks.

## Colors

A cool maritime dark palette anchored in deep pelagic slate, punctuated by high-legibility semantic signals and paired with a crisp coastal daylight mode.

### Primary
- **Sea-Spray Cyan** (`#7dcfff`, `--accent`; light mode **Deep Cyan Light** `#0e6599`): Primary interactive focus ring, composer prompt glyph (`>`), active modal headings, active tab highlights, and primary send affordance.

### Secondary
- **Tidal Teal** (`#5ec2b7`, `--blue` / `--teal`; light mode **Deep Teal Light** `#0f766e`): Inline links, tool-call glyphs and names, privacy/info banners, and secondary interactive accents.

### Tertiary
- **Seafoam Sage** (`#8bd59c`, `--sage`; light `#1e7a4c`): Completed tool calls, affirmative approval buttons (`.cli-btn.ok`), and positive diff additions.
- **Lighthouse Amber** (`#f2c16b`, `--amber`; light `#8a4f08`): Running tool spinners, streaming composer border, experimental badges (`.exp-pill`), stop buttons, and caution states.
- **Coral Reef** (`#f07a86`, `--red` / `--coral`; light `#c82829`): Failed tool calls, error outputs, YOLO/allow-all danger borders, destructive actions (`.cli-btn.no`, `.qa-btn.danger`), and negative diff deletions.
- **Twilight Violet** (`#a69bd4`, `--reasoning`; light `#694ea3`): Collapsible model reasoning and thinking blocks.

### Neutral
- **Deep Pelagic** (`#11151c`, `--bg`; light **Sea-Salt** `#f8f9fb`): Primary application canvas, code/tool output wells, and modal bodies.
- **Harbor Slate** (`#171d27`, `--surface`; light **Driftwood Surface** `#eef2f6`): Secondary pane fills, modal headers, input fields, code editors, and pills.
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
- **Display** (600, `2rem`, `1.2` line-height, `-0.03em` tracking): Landing page hero wordmark (`docs/index.html` `h1`).
- **Headline** (600, `0.96rem`, `1.4` line-height): Modal dialog titles (`.modal-head h2`) in Sea-Spray Cyan.
- **Title** (500, `0.8rem`, `1.4` line-height, `0.14em` uppercase tracking): Section eyebrows (`docs/index.html` `h2`) in Fog Dim.
- **Body** (400, `13.5px`, `1.55` line-height): Default workbench text, transcript messages, composer input, and inspector panels (`16px` on mobile `#input` to prevent iOS zoom).
- **Prose** (400, `1.05rem`, `1.6` line-height, `52ch` max measure): Taglines and explanatory paragraphs on `docs/index.html`.
- **Label** (600–700, `0.62em`–`0.85em`, up to `0.09em` tracking): Pill counts, `.exp-pill` badges, tool status indicators, and bottom status bar metadata.

## Layout

Workbench surfaces (`cloudflare/public/`, `crates/tern-serve/src/ui.html`) use a full-viewport (`100dvh`, `overflow: hidden`) 3-column collapsible shell separated by `1px` `.pane-divider` hairlines:
- **Left rail (`.pane-files`):** `268px` fixed width (`240px` at `<=1120px`), collapsing into a `min(86vw, 310px)` slide-over drawer at `<=900px`.
- **Center pane (`.pane-main`):** Flexible fluid transcript, composer, and bottom status bar (`padding: 8px 12px` on mobile with `env(safe-area-inset-bottom)`).
- **Right sidebar (`.pane-sidebar`):** `274px` at `<=1120px`, collapsing into a `min(86vw, 320px)` slide-over drawer at `<=900px`.
- **Landing / Docs container (`docs/index.html`):** Centered single-column `.wrap` (`max-width: 740px`, `padding: 64px 24px 80px`) with `44px` section cadence and `1px solid var(--border)` top rules.
- **Modal widths:** Three fixed ceilings — `.modal-sm` (`480px`), `.modal-md` (`640px`), and `.modal-wide` (`860px`), capped at `88vh` height.
- **Breakpoints:** `1120px` (compact side rails), `900px` (mobile header bar + slide-over drawers + 2-column stats/shortcut grids), `480px` (single-column stats rings, compact emblem, hide secondary status items).

## Elevation & Depth

Default panes sit completely flat on the Deep Pelagic canvas, separated by `1px` Storm Border hairlines and subtle `color-mix()` tonal tinting (`42%`–`60%` surface blend). Elevation is reserved strictly for floating layers that interrupt the workspace.

**Shadow Vocabulary:**
- **Overlay Ambient (`--shadow`):** `0 18px 48px rgba(0, 0, 0, 0.48)` in dark mode (`0 18px 48px rgba(29, 41, 57, 0.16)` in light mode) — applied only to `.modal-card`, `.auth-card`, and open mobile slide-over drawers.
- **Focus & State Rings (`--ring-accent`, `--glow-amber`, `--glow-red`):** `0 0 0 2px color-mix(...)` — crisp 2px halo on `.composer-box` focus, active streaming, and YOLO danger mode.
- **Backdrop Blur:** `blur(3px)` on `.modal-backdrop` (`rgba(8, 11, 16, 0.72)`) and `blur(10px) saturate(115%)` on `.auth-overlay`.

### Named Rules
**The Flat Pane Rule.** Never add drop shadows to resting cards, tool blocks, sidebars, or buttons; reserve `--shadow` strictly for modal dialogs, auth overlays, and open mobile drawers.

## Shapes

Compact, utilitarian corner radii scale proportionally with container size, always paired with `1px` crisp borders:
- **Micro controls (`5px`):** `.composer-mini`, `.tab-btn`, mobile menu controls.
- **Standard controls (`6px`):** `.cli-btn`, `.qa-btn`, `.icon-btn`, `.field-input`, `.field-textarea`, `docs/index.html` `.tab`.
- **Nested cards (`7px`):** `.entry-tool`, `.modal-tabs`, `.code-editor`, `.code-preview`, `.privacy-banner`.
- **Base token (`8px`, `--radius`):** Default reusable surface radius.
- **Composer (`9px`):** `.composer-box`.
- **Dialogs & command boxes (`10px`):** `.modal-card`, `docs/index.html` `.cmd-box`.
- **Auth overlay card (`12px`):** `.auth-card`.
- **Pills (`999px`):** `.pill-count`, `.exp-pill`.

## Components

### CLI & Action Buttons (`.cli-btn`, `.qa-btn`, `.composer-mini`)
Tactile, border-framed monochrome controls that reveal semantic color on intent or hover rather than shouting with solid fills.
- **Anatomy:** `1px solid var(--border)`, `6px` radius (`.cli-btn` `4px 11px`; `.qa-btn` `6px 8px`; `.composer-mini` `2px 8px`, `5px` radius), Deep Pelagic or transparent fill, Pebble Muted text.
- **Variants & States:** Hover shifts border and text to Mist White or Sea-Spray Cyan with a `7%`–`12%` `color-mix()` wash. Semantic modifiers `.ok` (Seafoam Sage), `.warn` / `.stop` (Lighthouse Amber), `.no` / `.danger` (Coral Reef), and `.send` (Sea-Spray Cyan) tint both border and label. Keyboard focus uses `2px solid var(--accent)` with `2px` offset.

### Status & Count Pills (`.pill-count`, `.exp-pill`)
Compact, full-pill (`999px`) telemetry indicators that stay quiet beside headings and file counts.
- **Anatomy:** `.pill-count` uses `min-height: 20px` (`18px` `.small`), `0 6px` padding, Harbor Slate fill, `1px solid var(--border)`, Pebble Muted text (`11.5px`). `.exp-pill` uses `2px 8px` padding, uppercase `0.09em` tracking, Lighthouse Amber text with `45%` amber border and `10%` amber wash.

### Composer & Form Inputs (`.composer-box`, `.field-input`)
Terminal-inspired input frames that communicate run state directly through border and ring color.
- **Anatomy:** `.composer-box` (`9px` radius, `8px 11px` padding, `38%` Harbor Slate wash) pairs a bold Sea-Spray Cyan prompt glyph with an auto-growing transparent `#input` and right-aligned `.composer-mini` actions. `.field-input` (`6px` radius, `7px 10px` padding, Harbor Slate fill, `1px solid var(--border)`).
- **States:** `:focus-within` shifts border to Sea-Spray Cyan with `2px var(--ring-accent)`; `.streaming` shifts to Lighthouse Amber with `--glow-amber`; `.yolo` shifts to Coral Reef with `--glow-red`.

### Interactive Tool Call Cards (`.entry-tool`)
Collapsible, low-noise execution records that surface live status at a glance and expand into scrollable monospace output.
- **Anatomy:** `7px` radius, `1px` `78%` Storm Border, `55%` Harbor Slate wash. Header button (`.tool-head`, `6px 10px` padding) arranges glyph, bold tool name, truncated summary, and right-aligned status. Expanded `.tool-body` sits on Deep Pelagic (`8px 10px`, `max-height: 300px`, `1px` top divider).
- **States:** Default uses Tidal Teal glyph/name; `.running` turns Lighthouse Amber with a `10px` rotating `.tool-spin` ring (`0.7s linear infinite`); `.done` turns Seafoam Sage; `.error` turns Coral Reef with a `45%` red border and red output text.

### Navigation & Segmented Tabs (`.modal-tabs`, `.tab-btn`, `docs` `.tab`)
Tightly grouped monospace mode switchers with zero underline clutter.
- **Anatomy:** `.modal-tabs` wraps `.tab-btn` items (`3px 10px`, `5px` radius) inside a `7px`-radius Deep Pelagic track (`2px` padding, `1px solid var(--border)`). Active `.tab-btn.active` takes a `16%` Sea-Spray Cyan wash, Sea-Spray Cyan text, and `600` weight.

### Modals & Auth Overlay (`.modal-card`, `.auth-card`)
Focused, elevated instrument panels with crisp header/body/footer bands and subtle backdrop blur.
- **Anatomy:** `.modal-card` (`10px` radius, Deep Pelagic fill, `1px solid var(--border)`, `--shadow`) splits into a Harbor Slate `.modal-head` (`11px 14px`), scrollable `.modal-body` (`14px`), and tinted `.modal-foot` (`10px 14px`). Enters with `pop-in` (`0.16s ease-out`, `8px` vertical rise + `0.985` scale).

## Do's and Don'ts

### Do:
- **Do** declare and reference Coastal-Tern CSS variables inside `@layer tern-tokens` so user `theme.css` overrides work automatically across light and dark modes.
- **Do** use `color-mix(in srgb, var(--token) <pct>%, transparent)` for hover washes, focus rings, and state tints instead of hardcoding new hex values.
- **Do** keep workbench interfaces monospace (`--mono`, `13.5px` base) with `1px` hairline borders and flat resting panes.
- **Do** reserve `--shadow` strictly for modals, auth overlays, and open mobile drawers.
- **Do** keep all web UIs zero-dependency static HTML/CSS/JS with visible `2px solid var(--accent)` `:focus-visible` outlines.

### Don't:
- **Don't** introduce neon glows, gradient hero blobs, decorative stock photos, or oversized SaaS marketing cards.
- **Don't** add React, Tailwind, or a JS bundler build step to `cloudflare/public/`, `crates/tern-serve/src/ui.html`, or `docs/index.html`.
- **Don't** use saturated solid fills for routine secondary actions when a border + semantic text + `8%`–`12%` hover wash communicates the intent cleanly.
- **Don't** drop mobile `#input` font size below `16px` at `<=900px` (prevents iOS viewport auto-zoom).
