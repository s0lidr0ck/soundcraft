# Handoff: SoundCraft work, 2026-12-08

Repos: fork `s0lidr0ck/soundcraft` (main synced to upstream baaa1e0), upstream `storytold/soundcraft`,
shared code `storytold/craft-libs`, rules `storytold/craft-contrib` (house rules, claims.md).
SoundCraft house rule 15: PRs and commits must not say an agent wrote them.

## Branches on the fork
- `roadmap-fundamentals`: roadmap rewrite (phases, fundamentals first; post-production track;
  AAF on Seventy7's craft-libs work + #1953; monitoring decision; G-04 bugs from FreeDAWm). Docs only.
  Plan agreed with Seventy7: agree it with yafuce first, then PR upstream.
- `fix/play-selection-insertion-point`: Play Edit from an insertion point plays on instead of one
  sample. Test `play_selection_plays_on_from_an_insertion_point` (ui-egui) passes. Not yet run:
  the full gate `cargo xtask ci`, and the test with the fix reverted (should fail).

## Ready to post (drafts in this branch)
- review-1343.md: request changes: keep auto-input monitoring default, put "monitor only with I"
  behind an Options toggle (`option!` in cmd/setup_more.rs). Discloses overlap with our #1498.
  Tests: 277 mix+playback pass on merge with main; new test fails without the fix (checked).
- review-1677.md: duplicate of #1343, suggest closing.

## Decisions
- Auto-input monitoring by default + Options toggle (#42).
- Upstream FreeDAWm baseline fixes one PR at a time; fancy features later.

## Next
1. Play Selection: check the test fails with the fix reverted, run `cargo xtask ci`, open PR upstream.
2. Next small fixes (freedawm-vs-soundcraft.md list): All MIDI Notes Off is a no-op
   (ui-egui app/playback.rs `TransportRequest::AllNotesOff => {}`); stereo clip on mono track plays
   left only (mix/src/clips.rs `ch % nsrc`).
3. Review #1939 (loop record keeps playlist; take numbers), then the audio-interface stack
   #1735-#1737.
4. #1034 (callback-sized mix blocks) stale since Oct 24: ask author, take over after 24 h.
5. Post the roadmap summary to yafuce in the Discord "SoundCraft Roadmap" thread.
