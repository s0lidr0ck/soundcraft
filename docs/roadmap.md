# SoundCraft roadmap: milestones and what's next

> **Last reviewed:** 2026-12-08 · **Last updated:** 2026-12-08 · **Change:** trivial (open pull requests named on each phase item; entitlement fix merged in #1888; field recorder workflows and groove templates noted; previously minor: current focus in phases, fundamentals first; AAF/OMF and compressed export on craft-libs; previously trivial: M15: Spanish catalog complete; previously trivial: M15: French and Spanish catalogs, partial; previously minor: M6: long takes continue in a new file (#888); previously minor: MIDI input landed, the gate row needs checking on macOS and Windows; strict external-WAV AAF import; previously trivial: 28 built-in processors with the Frequency Shifter; G-05 estimate after Linux/X11 plugin editors; M15: partial pt-BR catalog; readiness estimates unchanged) · **Target:** Avid Pro Tools Ultimate 2026.4.1

Forward-looking plan. Status and numbers: [`../ROADMAP.md`](../ROADMAP.md) and
[`target-app-parity.md`](target-app-parity.md); the ranked work list: [`gaps.md`](gaps.md).
Hours are Opus 5.5 agent-hours.

## Current focus

Fundamentals first. Work is taken in phase order; within a phase, items are independent and can
run in parallel. Features that are not on this list (new effects, AI, cloud, more languages) wait
until Phase 1 and Phase 2 are done, except for fixes to what already ships.

Before starting an item, look for an open pull request on it: review it, and if it has gone quiet,
ask its author and take it over after 24 hours (craft-contrib `standards/claims.md`), keeping their
commits and credit.

### Phase 1: pass the alpha gate (≈ 70–120 h)

1. **Recording without feedback** (G-01, #42): an armed track plays its live input while
   recording (`crates/mix/src/strip.rs`, Auto Input as in Pro Tools), so a USB microphone near
   speakers records its own feedback. Keep auto-input monitoring as the default and add an
   Options toggle under which armed tracks are heard only with Input Monitoring. Open pull
   requests: #1343 (the fix, to become the toggle), #1677 (duplicate), #1498 (auto-input limited
   to the punch range). ≈ 2–4 h.
2. **Audio interfaces** (G-01): one duplex stream on one clock, the mix block following the device
   buffer instead of the fixed 512 samples (`crates/playback/src/lib.rs`), input and output channel
   routing in I/O Setup, latency reporting and record-offset compensation. Hardware checks on
   macOS, Windows and Linux. Open pull requests: #1737 (input opened before output, on one
   clock), #1735 (device latency reporting), #1736 (takes placed by device timing, with a record
   offset), #1034 (one mix block per device callback, quiet since 2026-11-13). ≈ 25–40 h.
3. **MIDI devices** (G-02): check input on macOS and Windows (the gate row), then MIDI output to
   external gear, thru, and loop and merge recording. MIDI clock out is part of G-11. ≈ 12–22 h.
4. **Session interchange on craft-libs** (G-03): AAF and OMF come from `craft-aaf`, where the
   turnover reader, file-package identity and embedded PCM preview are in progress, with SoundCraft
   wiring in #1953. Review and land that work rather than start a second import. Then map the
   session onto `craft-aaf`'s composition model for export, so AAF and OMF go both ways from the
   same code. SoundCraft keeps only the mapping and its commands. ≈ 30–50 h.
5. **macOS plugin hosting** (G-05): confirm the entitlement fix (#1888, merged; closes #153 once
   checked) on a signed build with a third-party VST3. ≈ 1 h; AU editors and embedded CLAP
   editors follow in Phase 2.

Phase 1 serves music and post-production alike. For sound mixers working on film and TV, it is
also the start of the post-production track below.

### Phase 2: trust (≈ 75–120 h)

6. **Correctness backlog** (G-04): land or close the open bug-fix pull requests, then fix the
   remaining open bugs in features counted as done. Each fix comes with a test that failed without
   it. Among them: #1939 (Loop Record keeps the last take on the playlist and numbers the takes).
   ≈ 25–40 h.
7. **Long sessions** (G-06): stream sources from disk instead of decoding them whole. Open pull
   requests: #1645 (long WAV and AIFF played from disk), #2082 (a shared budget for decoded
   audio). ≈ 15–25 h.
8. **Fidelity harness** (G-07): null tests and plugin responses against reference renders, and the
   fixes they find. ≈ 20–30 h.
9. **Plugin editors on macOS** (G-05): AU views and embedded CLAP editors. Open pull requests:
   #1050 and #687 (two AU editor views; one should close), #1048 (embedded CLAP). ≈ 9–14 h.
10. **Compressed export** (G-21): bounce to MP3, AAC/M4A and Opus through `craft-audio`'s encoders
   (its `encode` feature), which already exist. ≈ 5–10 h.

### Post-production track

Sound mixers use SoundCraft on films, so their path is planned beside the music one, in the same
phases: AAF and OMF in and out with handles, fades and clip gain (Phase 1); picture and timecode
locked to the session, media found by identity through the optional media database, and field
recorder workflows: a production-sound clip expanded to the recorder's other channels, matched
by timecode (Phase 2; not yet tracked in [`gaps.md`](gaps.md) or the menu catalog);
stems and deliverables with loudness targets and true-peak ceilings (#1478), then external sync
(G-11), video depth (G-17) and immersive delivery (G-12) (Phase 3).

### Phase 3: depth (beta and after)

Sync (G-11), sidechain and plugin sandboxing (G-13), built-in plugin essentials (G-08), the UI
feel pass (G-19), the 8 Pro Tools languages (G-09), then control surfaces, immersive, Elastic
Audio depth, session templates, video depth, speech-to-text and notation (G-10, G-12, G-15–G-18,
G-20). Beat Detective depth (M9) includes groove templates: extracting a groove from audio or
MIDI and quantizing to it, which no gap tracks yet.

### Shared code in craft-libs

Format, codec and media-database code that another Craft app could use goes in
[storytold/craft-libs](https://github.com/storytold/craft-libs); SoundCraft keeps the mapping onto
its session and the commands and UI around it. A change the app needs in a library is a craft-libs
pull request first, then a SoundCraft pull request that moves every craft-libs pin to one `rev`.

| Need | Library | SoundCraft side |
|---|---|---|
| AAF and OMF, read and write | `craft-aaf` (with `craft-cfb`) | session ↔ composition mapping, import and export commands |
| Audio files and codecs (WAV, AIFF, FLAC, MP3, AAC, ALAC, Opus, AC-3) | `craft-audio` | import, bounce formats and options |
| Containers (MP4, MOV, MXF, Matroska) | `craft-media` | audio from video files, MXF media from AAF |
| Media database (find media by AAF file-package UMID across chosen folders) | `craft-media-catalog` | optional: a setting that lists the folders, relink by identity; off by default |
| MIDI files, timecode, exact time | `craft-midi`, `craft-time`, `craft-timeline` | MIDI import/export, rulers, sync |

The media database is an option, never a requirement: sessions keep working with plain file
paths and relink by name.

## Alpha gate

The core workflows a Pro Tools professional does every day, checked end to end on macOS (the
main platform). Any **no** keeps SoundCraft **pre-alpha**, and those rows are the alpha checklist.

| Workflow | Works end to end? | Evidence | Hours to pass |
|---|---|---|---:|
| Record audio from a chosen interface at a chosen buffer size, monitor, punch, keep the takes | **no** | Device, rate and buffer are chosen in the Playback Engine window and, in the desktop app, by `setup.playback_engine` (headless returns `applied: false`). The mix still runs in fixed 512-sample blocks. Separate input and output streams. Takes are written to disk as they record (#84; long takes continue in a new file, #888). | 35–55 |
| Record MIDI from a controller and play it back through an instrument | **unverified** | Built: keyboards play record-enabled instrument tracks live and are recorded into MIDI clips. On Linux, live play was checked with a hardware keyboard (Akai MPK mini 3) and recording with a virtual one; the row passes once it is checked on macOS and Windows too (G-02). | 2–4 |
| Edit: select, trim, fade, comp playlists, Slip/Shuffle/Grid | yes (rough) | Every Edit menu command; property-tested with undo; open bugs #3, #5, #140 don't block the workflow | — |
| Mix with built-in and third-party plugins, sends, busses, automation | partial (passes on CLAP/AU) | 28 built-in processors; CLAP and AU host on the signed macOS build; the entitlement that blocked third-party VST3 there is merged (#1888) but not yet checked on a signed build (#153). No AU plugin windows yet; VST3 windows on macOS, Windows and Linux/X11 | 1–2 (entitlement) |
| Bounce mix and stems; save and reopen the session | yes (rough) | WAV/BWF/AIFF/FLAC bounce, stems, `.scraft` save/reopen with plugin state; bugs #59, #103 in bus bounce and aux latency (PRs open) | — |
| Exchange a session with Pro Tools or a picture editor | **no** | Strict external-WAV AAF import works, but AAF export, OMF and `.ptx` do not (G-03). `craft-aaf` already reads and writes AAF and OMF | 30–50 |

**Result: pre-alpha.** Three workflows fail. Passing them is ~70–110 h, about 70 % of it
parallelizable (interfaces, MIDI and AAF are independent crates).

## Milestones

Status: ✅ done · 🟡 in progress · ⬜ not started.

| # | Milestone | Status | Remaining (h) |
|---|---|---|---:|
| M0–M4 | Workspace, gates, model, I/O, DSP, mix engine, command engine, Edit/Mix UI, playback, metering, plugins, bounce | ✅ | — |
| M5 | Editing depth (tools, modes, playlists, fades, comping, clip groups) | ✅ (bugs open, G-04) | in G-04 |
| M6 | Recording, punch, loop record, monitoring | 🟡 first cut; record to disk done (#84; long takes #888); device choice not yet verified on every platform | 40–60 |
| M7 | MIDI and notation editing | 🟡 | 50–80 |
| M8 | CLI, control channel, MCP, agent acceptance test | ✅ | 3 |
| M9 | AudioSuite breadth ✅, Elastic Audio 🟡, Beat Detective 🟡 | 🟡 | 40–60 |
| M10 | Public releases on all platforms | ✅ v0.3.0 (2026-10-08) and v0.4.0 (2026-10-10) released for every platform | — |
| M11 | Third-party plugin hosting (CLAP, VST3, AU), video, surround | 🟡 mostly done | 40–60 |
| M12 | **Hardware**: audio interfaces, MIDI devices, sync, control surfaces | ⬜ | 110–180 |
| M13 | **Interchange**: AAF/OMF import/export on `craft-aaf`, disk streaming | 🟡 strict external-WAV AAF import; export, OMF and disk streaming missing | 45–75 |
| M14 | **Fidelity harness** against Pro Tools (null tests, plugin responses) | ⬜ | 20–30 |
| M15 | **Localization**: catalog, fonts/RTL, the 8 Pro Tools languages first | 🟡 partial (pt-BR and zh-Hans catalogs, zh-Hans with a CJK fallback; Spanish complete; French partial; pt-BR and zh-Hans need native review; PR #141 open) | 45–80 |
| M16 | Built-in plugin depth, sidechain, ARA | ⬜ | 110–170 |
| M17 | Immersive delivery (ADM BWF, object renderer, binaural) and video depth | ⬜ | 80–130 |

M8 follow-up (2026-10-14): MCP batches above 1000 calls are rejected before execution (#460).
The limit is advertised in the tool schema and description; stage and readiness estimates are unchanged.

## To beta (~325–520 h, about 60–70 % parallelizable)

Beta needs ~75 % ready for real work and no blocking gap in session interchange.

| Step | Gaps | Est. (h) |
|---|---|---:|
| Correctness backlog and platform runtime checks | G-04, G-14 | 35–55 |
| Audio interfaces, MIDI devices, sync | G-01, G-02, G-11 | 60–100 |
| AAF/OMF interchange on craft-aaf, disk streaming | G-03, G-06 | 45–75 |
| Plugin hosting completeness on every OS, sidechain | G-05, G-13 | 35–60 |
| Fidelity harness and the fixes it finds | G-07 | 40–60 |
| Built-in plugin essentials (EQ/dynamics/reverb/delay depth) | G-08 (half) | 40–60 |
| UI feel pass: shortcuts, plugin windows, meters | G-19 (half) | 30–50 |
| Localization of the 8 Pro Tools languages (catalog, CJK fonts) | G-09 (part) | 40–60 |

Needs a human: hardware for G-01/G-02/G-10/G-11, native-speaker review, and owner decisions on
AAX, `.ptx` and Avid cloud features.

## After beta (to full parity, a further ~600–900 h)

Control surfaces (G-10), immersive delivery (G-12), the rest of the built-in plugin catalogue
(G-08), Elastic Audio depth (G-15), session templates and browser (G-16), video depth (G-17),
speech-to-text (G-18), notation and instrument depth (G-20), and the remaining languages.

There is no `cargo xtask scorecard` in this repo; the measured number is `cargo xtask parity`
([`parity-checklist.md`](parity-checklist.md)).

## Revision history

| Date | Change | Summary |
|---|---|---|
| 2026-12-08 | trivial | Phase items name their open pull requests (#1737, #1735, #1736, #1034, #1939, #1645, #2082, #1050, #687, #1048); the macOS entitlement fix is merged (#1888) and awaits a signed-build check (#153); the exchange row no longer cites the closed #40; field recorder workflows (post-production track) and groove templates (M9) noted as untracked. Estimates unchanged |
| 2026-12-08 | minor | Current focus rewritten as three phases, fundamentals first (alpha gate, then trust, then depth); open pull requests are reviewed or taken over before new work; recording without feedback (#42) added to Phase 1; a post-production track for sound mixers; AAF/OMF builds on the craft-libs work in progress (#1953); shared format code goes in craft-libs. G-03 and M13 on `craft-aaf`, which reads and writes AAF and OMF: G-03 50–90 → 30–50 h, alpha remaining ~110–180 → ~70–110 h. G-21 on `craft-audio`'s encoders moves into Phase 2 |
| 2026-11-27 | trivial | M15: Spanish catalog complete (UI strings and engine errors, native-speaker review). Estimates unchanged |
| 2026-11-24 | trivial | M15: French and Spanish catalogs (partial, ≈ 62 %) on the `localization` layer (#143). Estimates unchanged |
| 2026-11-22 | trivial | M15: the zh-Hans catalog covers the fixed UI strings, with a Han font fallback on the desktop and an OFL web subset; native review still pending |
| 2026-11-18 | minor | MIDI input devices landed (G-02 shrunk); the MIDI gate row is unverified until checked on macOS and Windows |
| 2026-11-14 | minor | M13 is in progress with strict external-WAV AAF import; the exchange gate still fails without AAF export, OMF or `.ptx`; estimates unchanged |
| 2026-11-09 | trivial | 28 built-in processors with the Frequency Shifter |
| 2026-11-05 | trivial | M15: a pt-BR catalog covers menus and `text`/`localized_format!` strings; remains native review, CJK/RTL and the other languages. Estimates unchanged |
| 2026-10-30 | trivial | G-05 down to 10–15 h and the mix row's VST3 windows updated: VST3 and embedded CLAP editors are hosted on Linux/X11 (#527) |
| 2026-10-30 | minor | M6: record to disk is done (#84), long takes continue in a new file (#888); dropped from the tracking row and M13. Estimates unchanged: G-06's 15–25 h was always the streaming-sources work |
| 2026-10-25 | trivial | Record-workflow evidence: `setup.playback_engine` applies the device and buffer in the desktop app; headless returns `applied: false` |
| 2026-10-24 | trivial | 27 built-in processors, as the plugin registry holds; the sampler (#108) is no longer listed under plugin essentials |
| 2026-10-14 | trivial | M8: reject oversized MCP batches before execution (#460) |
| 2026-10-10 | minor | Added the alpha gate (3 of 6 core workflows fail → pre-alpha) |
| 2026-10-10 | major | Created from ROADMAP.md's milestones and alpha list; added M12–M17 and the beta plan with estimates |
