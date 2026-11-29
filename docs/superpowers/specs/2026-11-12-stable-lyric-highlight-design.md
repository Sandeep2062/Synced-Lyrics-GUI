# Stable Lyric Highlight Transition

## Problem

When playback advances to the next synchronized lyric, the active line changes font size. Wrapped text therefore reflows while the lyrics container is scrolling, producing an awkward jump. Weight changes can also alter text width and create a smaller version of the same problem.

## Approved Direction

Keep lyric typography geometrically stable. Highlight changes must not alter line measurement, wrapping, row height, or surrounding line positions.

## Sidebar Lyrics

- All synchronized lyric lines use a fixed 17 px font size and weight 600.
- The active line uses the primary lyric color and full opacity.
- Inactive lines use the existing muted hierarchy and reduced opacity.
- The active side marker fades smoothly; it must not affect text layout.
- The translated lyric group retains the existing smooth auto-scroll animation.

## Now Playing Lyrics

- All synchronized lyric lines use a fixed 22 px font size and weight 600.
- Active and inactive states differ only through color, opacity, and the side marker.
- The same transition timing and easing philosophy as the sidebar applies.
- Existing Now Playing offset controls remain unchanged.

## Word-Synchronized Lyrics

- Sung/current/unsung words retain one fixed font size and weight.
- Word progression changes color and opacity only.
- Switching the active line must not change wrapping or measured geometry.

## Motion

- Text color and opacity transition over approximately 220–280 ms with gentle ease-out timing.
- The side marker fades over the same interval.
- List translation remains the only positional animation.
- Manual scrolling remains immediate.

## Verification

- Add a source-level snapshot assertion that active and inactive typography use identical sizes and weights in both lyric views.
- Run the existing headless feature suite and visual snapshot gate on `pixvault-vm`.
- Inspect sidebar and Now Playing synchronized-lyrics renders.
- Cross-build the Windows release, verify its hash after transfer, replace the Desktop executable, and relaunch it.

## Non-Goals

- No changes to lyric timing, seeking, parsing, or offset behavior.
- No new animation framework or dependency.
- No redesign of the surrounding player layout.
