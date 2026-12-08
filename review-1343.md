**Review: requesting changes. Keep auto-input monitoring as the default and make this behaviour an option**

Thanks for this; #42 is a real problem for anyone recording a USB microphone near speakers, and the fix is in the right place.

What it does: `process_strip` monitors an armed audio track's input only when its input-monitor switch is on (`crates/mix/src/strip.rs`). On the playback side, a stopped engine with nothing input-monitored clears the monitor `InputRing` (with `try_lock`, so the audio callback never waits), so monitoring that starts later doesn't begin with up to half a second of stale input. `meters_live` in `ui-egui` follows the same rule.

Checked:
- Merged onto current `main` (baaa1e0): the code merges cleanly; only `docs/target-app-parity.md` conflicts. `cargo test -p soundcraft-mix -p soundcraft-playback` on the merge: 277 tests, all pass.
- `record_arm_alone_does_not_monitor_input` fails without the `strip.rs` change: reverting that line fails it at the stopped-and-armed assertion. The playback test checks that stale frames are dropped, not queued.
- While playing, the ring is read every block (`callback.rs` render path), so clearing it only when stopped is enough.

Requested change:
Pro Tools monitors a record-enabled track's input automatically (Auto Input Monitoring). Removing that for everyone means a tracking engineer on headphones has to press **I** on every armed track to hear the take. Please keep auto-input monitoring as the default and put this PR's behaviour behind an option, so #42 gets its fix without changing tracking for everyone else:
- An Options toggle through the existing `option!` macro in `crates/engine/src/cmd/setup_more.rs` (everything is a command, so it's reachable from the menu, the CLI and agents), read where `strip.rs` decides to monitor.
- Option flags read as off when unset, so name the flag so that off means today's behaviour (auto-input) and on means "armed tracks are heard only with Input Monitoring". Sessions saved before the option then keep auto-input.
- Keep the stale-input clearing in `callback.rs`, keyed on whether any track would actually be monitored under the option.
- Tests: the current test with the option on, plus one that the default still monitors an armed track.

Also related:
- #1498 edits the same condition: it keeps auto-input and limits it to the punch range (`live.auto_input`). The option composes with that (`record_arm && auto_input && !option`); whichever lands second rebases onto the first.
- #1677 fixes the same issue later and less completely; I suggest it closes in favour of this one.
- The `docs/target-app-parity.md` conflict can be resolved when a maintainer asks for `main` to be merged in.
