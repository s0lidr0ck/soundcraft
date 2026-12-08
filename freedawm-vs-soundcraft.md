# FreeDAWm fixes vs SoundCraft main (baaa1e0), 2026-12-08

Code reading only, nothing run in the app. "Verified" = code paths compared. Three items spot-checked
again by hand: loop-record empty playlist, Play Selection one sample, All Notes Off no-op.

FreeDAWm's history is shallow: most editing fixes landed 2026-11-16 before the oldest commit we
have, so they're cited from FreeDAWm's docs/daw-parity/0N-*.md "Bugs found on the way" tables.

## Trimming — claim mostly does NOT hold
SoundCraft's trim tool and Trim menu commands work; it fixed stretched-clip trims its own way.
Missing edge fixes: Shuffle-trim moves automation from the wrong point; Trim to Selection / A,S
trims ignore Shuffle; crossfade handle on a stretched clip in the wrong units.
SoundCraft has an overflow guard on trims that FreeDAWm lacks (send that one downstream).

## Playlists and comping — claim largely holds
- Loop recording: each pass after the first lands on a NEW EMPTY playlist that becomes active, so
  the rest of the track goes silent (io/record.rs:220-225). Open upstream PR #1939 likely fixes it.
- Take numbers from the session's source count, not per track (io.rs:1122).
- Insert/Cut Time move only the active playlist, and not the tempo map.
- Coalesce to clip gain only on the active playlist.
- No take lanes, swipe comping, comp crossfades, Flatten Comp, record modes (features; FreeDAWm has
  them in cmd/comp.rs and comp_layers.rs).
Basic playlist commands and click-to-promote exist and look functional.

## Other verified gaps
Playback: Play Selection from an insertion point plays one sample; stereo clip on mono track plays
left only; Clip Gain Bypass erases gain (needs craft-libs field).
Mix: trim lane plays with automation Off; mute is a hard step; main meter includes the click.
MIDI: All MIDI Notes Off does nothing.
Editing: Commit drops pan/automation; Export Clips renders the track range; clip effects lost on
split/copy (needs craft-libs field).
Recording: armed-track clips silent in punch pre/post-roll (= your PR #1498).
Devices (Windows): Playback Engine builds every host incl. ASIO while a device is open (likely
crash; FreeDAWm d9e51dd).
Performance: disk streaming and on-disk overviews (FreeDAWm d7fee1c, 9dbffbd…) = SoundCraft G-06, large.

## Best small upstream PRs (check open PRs first)
1. Loop-record passes keep the track's playlist (check #1939 first)
2. Insert/Cut Time on every playlist
3. Coalesce on every playlist
4. Shuffle-trim automation origin
5. Crossfade handle at the clip's stretch
6. Trim to Selection / A,S trims honour Shuffle
7. Per-track take numbers (check #1939)
8. Play Selection from an insertion point plays on
9. Stereo clip on a mono track folds to mono
10. Trim lane respects automation Off
11. Meter measured before the click
12. All Notes Off reaches the audio thread
13. Commit carries pan and automation
14. Armed-track clips in punch pre/post-roll (your #1498)
15. Windows ASIO listing without a second host
