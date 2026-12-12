# Patched crates

Cargo's `[patch.crates-io]` mechanism replaces a complete crate; it does not
overlay individual files on the crates.io release. These directories therefore
contain the complete source needed to compile each patched crate, but they are
not Git clones and contain no upstream history.

Tests, examples, benchmarks, screenshots, CI files, and other material that is
not needed to build Aviary are intentionally omitted. Upstream manifests and
license files are retained where the published package provides them.

## Patch inventory

| Crate | Base | Upstream commit | Modified files | Purpose |
| --- | --- | --- | --- | --- |
| `blitz-dom` | `0.3.0-beta.7` | `ac3527439a639a3663edc5d456d4c335951811fe` | `src/layout/table.rs` | Collapse the redundant `colspan` of tables holding one cell per row into a single column. |
| `cosmic-text` | `0.19.0` | `c24886c2471e5606587c46090cd25dbbf209186b` | `src/font/fallback/unix.rs` | Prefer the embedded color emoji font before monochrome text fallbacks on Unix. |

All other source files should remain identical to the corresponding published
crate.

## Blitz beta.7 audit (2026-12-12)

With all local overrides removed, `cargo test blitz_body` passed 77 tests and
failed only `wrapped_text_rows_expand_before_the_next_row`. The first cell
used 405 of the available 640 pixels.

- **Keep the table fix.** Reapply it to the published `blitz-dom` sources.
  Only collapse extra tracks when each row has a single cell, there are no
  row spans and the table has no explicit `<col>` elements. Ordinary
  single-column tables keep their original sizing.
- **Remove the local `blitz-paint`.** The published `src/text/parley.rs`
  negates the skew before Glifo flips the Y axis. Aviary now checks actual
  rasterized pixels in `synthetic_italic_leans_to_the_right`.
- **Remove the direct `vello_cpu` dependency.** AnyRender Vello CPU 0.20
  enables `glifo/png` directly. The color bitmap test passes without the
  previous feature override.
- **Keep the Unix emoji fallback.** GPUI's WGPU backend still uses
  cosmic-text 0.19.0, whose default Unix list tries monochrome symbols
  before Noto Color Emoji. Blitz uses a separate Fontique collection, so
  its bitmap test does not exercise this ordering.

## Updating a patched crate

1. Extract the new crates.io package into a temporary directory.
2. Run the affected tests with the registry sources first. For Blitz, run
   `cargo test blitz_body`. Remove the override and vendored crate when the
   upstream release already fixes the issue.
3. Otherwise, reapply only the relevant changes to a fresh copy and remove the
   non-build material described above.
4. Update this inventory and the local manifest version, then run `just check`
   and `just clippy`.

If an upstream dependency no longer accepts the version declared by the local
manifest, Cargo will stop selecting that patch (and normally reports that it was
unused). Never solve that by changing only the version number: always rebase the
modified files onto the matching upstream sources.
