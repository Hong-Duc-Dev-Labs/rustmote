# Rustmote logo

A phone lying in landscape, propped on a desktop monitor stand: the phone becomes the PC's screen.

![Logo on dark and light grounds, small sizes and Android masks](preview.png)

- **Phone:** a solid slab with large corners, turned 8° so it reads as an object resting on the stand rather than an ordinary monitor.
- **Eyes:** two pill-shaped cut-outs that give the app a face and keep the shape recognisable when it is small.
- **Stand:** the PC half of the idea, and the only green part. A gap parallel to the phone keeps the two objects separate.
- **Finish:** each surface has a light top-to-bottom tone in its own colour. There is no glow or drop shadow, and 48px and below are flat.

The mark is an original drawing. Its rounded tile, chunky shape and soft tone take cues from the app icons at <https://dribbble.com/Kubai087>.

## Palette

| Role | Colour |
|---|---|
| Phone | `#FFFFFF` to `#DADADF`; flat `#F5F5F6` |
| Stand | `#32C879` to `#28A864`; flat `#32C879` |
| Tile | `#2B2B2E` to `#101114`; flat `#1C1C1E` |
| Tile hairline, 128px and up | `#FFFFFF` at 24% to 12% |
| Ring around the phone | `#1B1B1E` |
| Wordmark | `#F5F5F6` on dark, `#101114` on light |
| Android background | `#101114` |

## Files

| File | Use |
|---|---|
| `rustmote-logo.svg` | Main mark. The dark tile has transparent corners and works on dark and light grounds. |
| `rustmote-logo-mono.svg` | One colour, no tile. Uses `currentColor`: black by default, or the CSS `color` when inlined. |
| `rustmote-logo-mono-white.svg` | The same mark in white, for places that cannot set a CSS colour. |
| `rustmote-lockup.svg`, `.png` | Mark and wordmark for dark grounds. |
| `rustmote-lockup-on-light.svg`, `.png` | Mark and wordmark for light grounds. |
| `png/mark-{16…1024}.png` | PNG exports, transparent outside the tile. |
| `rustmote.ico` | 16, 24, 32, 48, 64, 128 and 256px. Embedded in the Windows exe by `crates/rustmote-ui-nsh/build.rs`. |

The wordmark is Geist Sans SemiBold converted to outlines, so no font is needed to display it.

At 16 and 24px use the PNG or ICO files, not a scaled-down SVG: those sizes are redrawn with the phone level, because a tilted edge blurs the eyes.

## Export again

Edit the geometry or colours at the top of [`export.py`](export.py), then run:

```sh
pip install pillow fonttools resvg-py
python assets/branding/export.py
```

This rewrites everything listed above, `preview.png`, and the Android launcher icons in `android/app/src/main/res` (`drawable/ic_launcher_*.xml` and `mipmap-*`). The Android background colour is `ic_launcher_background` in `values/colors.xml`; keep it equal to `STAGE` in the script.
