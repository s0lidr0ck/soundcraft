**Review: duplicate of #1343, with one behaviour I'd not merge**

Thanks for the fix and the tests. This addresses #42, which #1343 (opened 2026-11-03, kept up to date with `main`) already fixes in the same place, so per the claims standard I suggest closing this in favour of #1343 and reviewing that one instead. Differences I found:

1. **Armed tracks go silent for the whole record pass.** The new arm `TrackKind::Audio if live.recording && t.mixer.record_arm => {}` renders nothing for an armed, unmonitored track while recording: its existing clips stop playing, including through pre-roll, post-roll and outside a punch range. #1343 lets the clips play, which is what its test asserts. #1498 goes further and plays armed tracks' clips through pre- and post-roll.
2. **The playback side is unchanged.** `callback.rs` still treats `record_arm` as monitoring while stopped, and `meters_live` in `ui-egui` still lights the meters for an armed track that is now silent. #1343 changes both and also drops stale monitor input so turning monitoring on starts without delay.
3. **No docs update.** `docs/gaps.md` (G-01 evidence) and `docs/target-app-parity.md` still list #42 as missing.
4. Against current `main` it conflicts in `crates/playback/src/tests.rs`.

If you'd like to keep working on it, a review of #1343 from you would help land the fix sooner. On #1343 I've asked for auto-input monitoring to stay the default, with this behaviour behind an Options toggle, so Pro Tools users tracking on headphones keep hearing armed tracks.
