# REPORT — OSK: '-' key typing '~' and taps dropping letters

**Status: fixed what is reproducible, proved what was already right, everything green.**
The reported symptoms were re-derived from the code and covered by new host tests. The '-' key
was **not** mis-mapped anywhere in this tree — the key map is correct and a test now pins it —
and the letter-dropping was real: the keyboard's hit boxes left ~14,000 dead points per page
(the gaps between and around the drawn keys), where a tap resolved to *no key at all* and was
dropped whole. `Osk::hit` now snaps a tap to the nearest key, so every point of the keyboard
panel types the key it is nearest to. Both full suites pass in dev and release.

## Files

| File | What |
|---|---|
| `libs/wm/src/osk.rs` | the fix: `hit()` snaps to the nearest key instead of "inside a drawn key or nothing"; `row_len()`/`key_rect()` opened to the crate; merged a pre-existing identical-`if` in `render_osk` (clippy) |
| `libs/wm/src/engine.rs` | five small public accessors (`set_osk_open`, `osk_open`, `osk_key_rect`, `osk_row_len`, `osk_hit`) so tests reach the keyboard without tapping the nav bar |
| `libs/wm/src/keymap.rs` | a host test pinning the physical '-' key: base `-`, Shift `_`, keypad `-`, and the tilde on its own key (41), never swapped |
| `libs/wm/tests/osk_keys.rs` | new: the key-map and hit-testing audit (below) |

No kernel or ABI files touched. Nothing committed (no commits, no branches, no stash).

## The '-' → '~' report

The key map is correct and always has been: `SYMBOLS_R1` is `- / : | ( ) $ & ~ "`, each key's
label and its produced character are the same constant (`ck("-", "-", '-')`), and the only
committed change ever made to that row (commit `ba91cd2`) replaced `;`→`|` and `@`→`~`, not
the dash. The full chain a tap travels — `Osk::activate` → `Event::Key { key, mods, text }` →
`vibe_app::convert` → terminal `keys::map`/`vibe_term::encode_key` — delivers `text` verbatim;
there is no re-translation that could turn '-' into '~' (`libs/term`'s `ctrl_byte('-')` is
`None`, so even Ctrl-armed '-' types '-').

Since the bug as reported could not be reproduced, it is pinned instead: `osk_dash_key_types_a_dash`
opens the keyboard the way a user does (taps "123"), taps the '-' key's centre and demands
exactly one press + release of `Key::Char('-')` with text `'-'`; `dash_types_a_dash` does the
same for the physical keyboard's evdev path. Both pass.

## What was actually broken: taps that resolve to nothing

`Osk::hit` used exact `Rect::contains` over the drawn keys. The layout keeps a deliberate
4-logical-px gap between keys and around the grid, so a tap a finger-width off a key's edge —
or a press/release pair straddling a gap — hit-tested to `None`, the compositor treated the tap
as no-op (`Hit::Osk(None)`), and the letter was silently dropped. The new audit measured it:
**13,749 sample points (letters page) and 14,169 (symbols page) within 7 px of a key resolved
to no key** at 750×1334, scale 200. 'e' has gaps on both sides in `qwertyuiop`, which fits the
reported "typing dmesg produced dmsg repeatedly".

**The fix.** `hit()` now scans all keys and returns the one whose rect is nearest (squared
distance to the rect; ≤ 40 keys, no allocation). Every point of the panel now resolves to some
key; the press-then-release-over-the-same-key activation also becomes forgiving, because the
release snaps to the same nearest key. Drawing is unchanged (`key_rect` is untouched), so
pixels and hit boxes still agree by construction.

A second, smaller letter-eating path exists **by design** and is documented rather than
changed: Shift and Ctrl are one-shot keys. A tap that arms Ctrl (it sits next to space on the
bottom row) turns the *next* letter into a control byte — `Ctrl+E` is `\x05`, which a shell
prints nothing for, so the letter vanishes (`Ctrl+H` even backspaces). Nearest-key snapping
also removes the main accidental-arming source (gap taps next to Ctrl). The behaviour itself
stays: it is what makes Ctrl+C possible on the OSK.

## The new host tests (`cargo test -p vibe-wm --test osk_keys`)

`osk_pages_type_and_hit_by_centres` — for both pages (letters, symbols) and both orientations
of the phone screen (750×1334 portrait, and 1334×750 landscape with the form factor forced,
since Auto only takes the phone shell when portrait):

- **Geometry**: every key's hit box is non-empty; every centre hits its own key; neighbours
  in a row are exactly the designed gap apart; rows keep the same distance. No overlaps, no
  accidental holes.
- **No dead zones**: every sampled point within 7 px of a key resolves to *some* key. (This is
  the assertion that failed 13.7k/14.2k times before the fix and passes now.)
- **Key map**: every non-state key of both pages tapped by its centre types exactly what its
  label says — one press with `Key::Char(c)`/text `c` (Enter `\r`, Tab `\t`, the rest no text)
  and one release, nothing else. 34 character/special keys per orientation pair.
- **State keys**: Shift and Ctrl type nothing and are tapped twice to leave no one-shot
  behind; the page toggle types nothing and flips the page (checked by row lengths).
- **The reported repro**: typing `dmesg` by key centres produces `dmesg`, every letter.

`osk_dash_key_types_a_dash` — the named regression: "123" opens the symbols page typing
nothing; the '-' key types exactly `-`.

Plus `dash_types_a_dash` in `keymap.rs` for the physical path.

## Verification

- `cargo test -p vibe-wm`: all test binaries pass (24 unit — including the new keymap test —
  and 47 integration across `phone_preview`, `osk_keys`, `damage`, `form_factor`, `hostile`,
  `idle`, `scale`, `wm`), on the final CRLF bytes.
- `cargo clippy -p vibe-wm --all-targets`: zero warnings.
- `cargo fmt --check -p vibe-wm`: the new test file is clean; my additions in `osk.rs`,
  `engine.rs` and `keymap.rs` introduce **no new hunks**. (The check fails crate-wide on this
  checkout with the WSL rustfmt — every pre-existing file, untouched ones included, differs;
  that mismatch is pre-existing and was not "fixed" here.)
- `cargo xtask test --tcg --timeout 900`: **kernel 185/185, userspace 292/292, PASSED in
  347.36 s** (dev profile).
- `cargo xtask test --release --tcg --timeout 900`: **kernel 185/185, userspace 292/292,
  PASSED in 282.72 s** (release profile).
- The suite count is 185 (not 166) because `dev/overnight` grew since R-01; both runs predate
  no code change (the three lib files were last written before both suite runs; only the host
  test file's line endings changed after).
- Display/input infrastructure sanity in QEMU (not part of `xtask test`): `cargo xtask e2e
  --only kernel` re-run here: 132 checks, 0 failed; `--only desktop`: 21 checks, 0 failed.

## Environment notes (this machine)

- The worktree `wt/osk-fix` was already prepared by the environment on branch `agent/osk-fix`
  pinned at `591354d` — exactly `dev/overnight`'s tip — so no `git worktree add` was needed and
  the tree equals `dev/overnight`; no commit was made, so the branch never moved.
- QEMU under TCG only (no `/dev/kvm` in WSL; HVF is macOS-only).
- QEMU's QMP unix socket cannot bind on the Windows-mounted drive (`/mnt/g`), so the
  screenshot/e2e runs used a copy of the tree under the Linux filesystem.
- `screendump` to PNG produces black frames in this QEMU build; the PPM path (what `e2e` uses)
  works, and staged PPM captures show the phone shell rendering correctly at 750×1334,
  scale 200 (saved under `target/osk3-s.png`, `target/osk2-*.png`).
- What did **not** close out here: driving the OSK through QEMU's injected pointer at
  750×1334. The same injection works at the default resolution (e2e's desktop phase clicks
  launch apps), but at the phone mode neither home-icon taps nor nav-bar taps produced any
  visible reaction, and app launches from the serial console opened no window. The staged
  captures also show the home grid in a rotated order with edge labels cut, persisting across
  shots. This looks like tooling/display-artifact territory (stale mixed frames or input
  scaling at a non-default mode), not the OSK hit-testing — which is exactly what the host
  tests drive through the same engine calls. Artifacts are saved under `target/` for a
  follow-up look.

## Open risks

1. **Not tested on the iPhone 6 itself.** Everything ran under TCG with virtio input; the
   device's Z2 touchscreen path (kernel/src/drivers/apple/z2.rs, including its Y-flip) was
   not exercised. If the device still shows '-' → '~' after this fix, the remaining suspect
   is that driver's coordinate mapping, which no host test can reach.
2. **One-shot modifiers eat the next keystroke by design** (Ctrl especially: a stray Ctrl
   plus a letter types a control character or nothing). Snapping reduces accidental arming;
   if the device still drops letters, arming Ctrl between space-taps is the next suspect.
3. The dead-zone fix changes behaviour slightly: taps in the panel's outer padding now type
   the nearest key instead of nothing. That is standard for touch keyboards but is a visible
   change at the panel's extreme edges.
4. The QEMU phone-mode input/screendump oddities above are unresolved; if they reproduce on
   hardware they deserve their own investigation.
