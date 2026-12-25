# MIDI input: playing and recording a keyboard

SoundCraft plays MIDI keyboards and pads through its instruments and records what is played into
MIDI clips.

**Where it works.** Linux (ALSA sequencer), macOS (CoreMIDI) and Windows (WinMM).
See [MIDI input verification](#midi-input-verification) for which paths were tested.
There is no MIDI input on FreeBSD or in the web version. To play external synths from MIDI
and instrument tracks, see [midi-output.md](midi-output.md). MIDI Thru to external gear and
loop or merge recording are not there yet (see [gaps.md](gaps.md), G-02). For clock output, see
[Send MIDI Beat Clock to external hardware](#send-midi-beat-clock-to-external-hardware),
and for timecode, [Generate or follow MIDI Time Code](#generate-or-follow-midi-time-code).

## 1. Switch a device on

Plug the device in. SoundCraft opens every MIDI input it finds, and looks for new ones every two
seconds, so there is usually nothing to do.

To see the devices, or to switch one off, open **Setup › Playback Engine…** and go to the
**MIDI inputs** section at the bottom. **Setup › MIDI › MIDI Input Devices…** opens the same
window.

- Each device has a checkbox with its name. Untick it and SoundCraft stops listening to that device.
  On Linux the ports SoundCraft itself makes to send MIDI out are not listed: listening to them
  would bring back everything SoundCraft sends.
- Next to it is the state: *connected*, *off*, or *could not be opened*.
- **Test** shows the last message that arrived from the device, to check that a keyboard gets
  through. Press a key and it reads, for example, *note C3 on, velocity 100, channel 1*.

On Windows many MIDI drivers let only one program use a device at a time. While SoundCraft has
a device open, another program may not be able to use it: untick the device here to give it up.

The switches are app preferences: they are kept on this computer, for every session, and a
device that was switched off stays off the next time it is plugged in. They are not part of the
session file.

## 2. Choose what a track listens to

A MIDI or instrument track listens to **all devices on all channels** until told otherwise; its
input selector reads *All MIDI*.

Click the track's input selector (in the Mix window, or the I/O column of the Edit window) to
choose one device, one channel (1–16), or both. A device the track listens to stays in the list
while it is unplugged, marked *unavailable*, the word the MIDI output selector and the audio
device messages use too.

Scripts and agents set the same thing with the `track.input` command. The input is written
`MIDI:<channel>:<device>`, with `*` for all:

| Input | The track listens to |
|---|---|
| `none` or `MIDI:*:*` | every device, every channel |
| `MIDI:10:*` | channel 10 of every device |
| `MIDI:*:Launchkey MK3 MIDI 1` | every channel of that device |
| `MIDI:1:Launchkey MK3 MIDI 1` | channel 1 of that device |

```json
{"command": "track.input", "params": {"tracks": [3], "input": "MIDI:10:Drum Pad"}}
```

The device name is the one shown in Setup › Playback Engine. A channel outside 1–16 means every
channel. An audio input or a bus is refused on these tracks, and they keep the input they had. To
hear a hardware synth, put the audio input it is plugged into on an audio track and switch that
track's input monitor on.

## 3. Play

Record-enable the track (its **R** button) or switch its input monitor on. The keyboard now plays
the track's instrument, with the transport stopped or running.

- Notes, the sustain pedal, the other controllers, pitch bend, aftertouch and program changes
  reach the instrument.
- Several devices or channels can play one track. A note held on two of them sounds until both
  let go, and each has its own sustain pedal.
- Taking the track out of record, or switching its monitor off, ends the notes that are held.

## 4. Record

Record-enable one or more MIDI or instrument tracks and record as usual (**Record**, then
**Play**). No audio input is needed for a pass that records MIDI only.

When the pass stops, each track that was record-enabled and active when it started gets a MIDI
clip with what its input received: notes with their velocities, controllers, pitch bend, aftertouch and
program changes. What a pass records is settled when it starts: a track put in record while it
runs is recorded from the next pass, and one taken out of record keeps what it recorded. A track
that received nothing gets no clip. The clip covers the pass, the punch range, or the loop. A punch
stopped before its end (Stop, or Record pressed again) replaces only up to the stop: the notes after
it stay, and a key held at the stop ends there. A key
pressed before a punch range (during the pre-roll) and still held when it starts is recorded
from the start of the range. An earlier note that still sounds where the take begins ends there,
unless its clip is locked. No note is deleted for this, and none is stored shorter than one tick.
So when the track's Real-Time Properties lengthen its notes, one that starts right before the take
can still sound a moment into it: at most 9 ticks (960 make a quarter note), at 1000 % duration.
One **Undo** removes the take.

Each event goes where the player heard the music when it arrived. The audio engine renders ahead of
what comes out of the speakers by the output latency the audio driver reports with each buffer (the
buffer plus the device's own output delay), and that is taken off, so a take played in time with
the click lands on the beat at any buffer size. A key played before the first sound of a pass from
stop goes to the start of the pass, also when it is pressed after **Record** while the audio engine is
still starting or the audio input is still being opened; in loop recording, a key heard just before the loop went round
belongs to that round. Without a reported output latency, the position the engine was rendering is
used. That includes WASAPI on Windows: the figure it gives (through cpal) counts the stream latency
twice and was not the same from one launch to the next, so it is not taken, and MIDI recorded over
WASAPI stays where it was rendered, as before. What the instrument plays live is not delayed by
this. An audio callback that runs late takes what arrived meanwhile as that much older, so it can
place it up to its lateness early, but never before what was played ahead of it: the take keeps the
order things were played in.

While the pass records, each of those tracks shows a record clip that grows with the playhead,
with the notes played so far drawn in it as the take will hold them; a key still held reaches the
playhead. In Loop Record, or when recording starts while a loop plays, the clip runs from where
recording started (or from the start of the loop after a pre-roll) to the playhead in the first
round and covers the whole loop once it has gone round, with the notes of every round. With Input
Quantize on, the notes show where they were played and go to the grid when the pass ends. In Blocks view the clip is drawn without its notes, as other
clips are there; another track view shows them. Nothing is in the session until the pass stops.

**Setup › MIDI › MIDI Input Filter…** keeps kinds of messages (for example aftertouch) out of
recordings. Choose **All** to record every recordable kind, **Only** to record only the checked
kinds, or **All Except** to record every recordable kind except those checked. The choice is saved
with the session. System Exclusive and real-time messages are not currently recorded, so their
filter settings do not change a take. A filter change during recording applies to the next pass,
so it cannot remove notes already played in this one.
Opening the dialog and cancelling it leaves the current filter unchanged. MIDI Thru continues to
play incoming messages independently of this recording filter.

With **Input Quantize** on, the notes of a take go to the nearest line of its grid when the pass ends,
or part of the way when its strength is under 100. The grid counts from the start of the session,
wherever the recording starts. Controllers stay where they were played, and so do a key held into the
recording and a note that would leave the clip. Repeats of one pitch played one after another stay
apart: when several would go to the same line only the nearest does, and a note ends by the time the
next one starts. Notes of one pitch that sounded together may still share a line. **Event › MIDI
Operations › Restore Performance…** puts the notes of the take back as they were played; do that
before you trim or split the clip or record over part of it. As with any clip that keeps its
performance, Duplicate and Repeat refuse a selection that covers only part of it, and Heal Separation
doesn't join its pieces again.

Switch it with the **Input Quantize** key in the Edit toolbar. The grid under the key opens the
settings: Grid, Strength and Swing. Where the window is too narrow for the key it only shows while
Input Quantize is on, after the transport buttons; **Event › MIDI Operations › Input Quantize…** opens the same settings
anywhere. Scripts and agents use
`event.input_quantize {"enabled": true, "grid": "1/16", "strength": 100, "swing": 0}`. The settings
are saved with the session, and a change during recording applies to the next pass.

## Send MIDI Beat Clock to external hardware

In **Setup › MIDI › MIDI Beat Clock**, enable the clock and check each destination that should follow session tempo. Each port has a signed offset in samples. To calibrate a device, record its beat into an audio track, measure the first transient’s delay relative to the grid, and enter that sample count with a minus sign to advance the port. A positive offset delays delivery. Port calibration is limited to ±250 ms at the session rate. When a different session rate puts a saved sample offset outside that range, playback caps its effective value and preserves the saved calibration. The audio callback limits how far a message can be advanced. For more advance, increase the audio buffer or delay the other devices. Measure several transients at different beat positions and average their sample offsets to reduce MIDI timing jitter. Settings persist on this computer across projects. Opening an old project imports its offset if the port has no saved calibration.

At the session origin SoundCraft sends Start. A locate during playback sends Stop, Song Position Pointer and Continue in sequence. The first subsequent clock aligns to the encoded sixteenth. Moving the stopped playhead sends its Song Position Pointer immediately. Clock and Continue wait until playback resumes. Position Pointer covers 0 through 16,383 sixteenths; a continuous pass can run beyond that range. The worker notices an unplugged port within about a second (it checks the ports it has open against the port list once a second) and opens it again when it is listed again. When several outputs fail, the status line and the `output.error` field of `setup.midi_sync_status` name each one, separated by semicolons. Identically named outputs appear as separate destinations (for example, DIN and DIN (2)), each with its own calibration. Existing name-only settings select the first occurrence. Once a device ID is saved, unplugging that device leaves its destination unavailable until the same ID returns, or until a port of that name returns under a new ID while no other port or saved destination has that name (see [midi-output.md](midi-output.md)).

**Preferences › MIDI › Delay Compensation for External Devices** controls the use of the audio device’s reported output lead and, while Delay Compensation is enabled, the mixer’s compensated plug-in delay for Beat Clock and generated MIDI Time Code. A plug-in delay change during playback takes effect with the audio callback that renders the new session revision. MIDI already delivered to a device keeps its original timing. Per-port calibration applies in addition. **MIDI Notes and Controllers** does the same for the tracks' external note output (see [midi-output.md](midi-output.md)). Beat Clock, MIDI Time Code and the track output share one connection per port.

Use `setup.midi_beat_clock` to read settings or apply a patch, for example `{"enabled":true,"ports":{"USB MIDI":{"enabled":true,"offset_samples":-200}}}`. Supplying `ports` replaces the active Beat Clock destinations. Omitted ports stop sending Beat Clock and retain their saved sample offsets for other sync outputs. Passing `{"ports":{}}` disables every Beat Clock destination and preserves calibrated offsets. Passing `{}` alone reads the settings. Use `{"ports":{"Old name":null}}` to remove a saved port. The desktop control channel’s `setup.midi_sync_status` and the dialog’s **Copy diagnostics** report host-side send timing, callback gaps and port offsets. USB buffering and wire latency require an external measurement.

## If something is lost

The path from a device to the engine has a fixed size. From all MIDI inputs together it plays about
24 messages a millisecond without a gap at 48 kHz with a buffer of 512 to 2048 samples, about 15
with 3072, fewer with a larger one, and more with 256 or less. A short burst above that is played
late, by up to about a tenth of a second, as long as no more than about 1,000 messages arrive
during one buffer and no more than about 2,000 are waiting at once. Input that stays above that
rate fills the waiting list in the end. When either limit is passed, SoundCraft drops the excess
and then ends every note that device is holding, so nothing is left sounding. Press the keys again
to go on. The same happens when a device is unplugged with keys down. Whenever a device in use is
unplugged, the status line names it and says the notes held on it were released; when it is plugged
in again, the status line says it is connected again. Switching a device off in Setup › Playback
Engine says nothing. When an audio interface with MIDI ports is unplugged, the status line keeps
what it says about the audio.

If that happens during a record pass, the status line says the take is incomplete, and the notes
that were held end at that point in the clip. The status line also says so when the audio engine
did not answer at the end of the pass (an audio device that stopped): the last notes played may
then be missing, and a new pass that records MIDI does not start until the audio engine answers. The MIDI inputs section of Setup › Playback Engine
shows input queue drops and live playback queue drops separately. Live playback overflow
does not remove events from the recorded take, and it is only counted while a track plays the
keyboard (record-enabled or input-monitored).

## For agents

`ui.inspect` reports `midi_inputs` (name, enabled, open), `midi_events` (messages received so far)
and `midi_events_dropped` for input queue drops. `midi_events_unplayed` counts live playback
overflow losses, including pending events discarded on an affected port. See [control-protocol.md](control-protocol.md).

## Generate or follow MIDI Time Code

Select the **MTC Reader Port** and **MTC Generator Port** in **Setup › Peripherals › Synchronization**. Enable the reader’s input under Playback Engine. **Options › Transport Online** and the transport’s **Online** switch engage chase. The **Gen MTC** switch enables transmission on the selected output. Generator and chase are mutually exclusive.

Set the session start label, timecode rate, signed External Timecode Offset and Freewheel mode under **Setup › Session**. Enter the offset as a signed timecode label at the session frame rate. A new project starts at 01:00:00:00; opening an existing document preserves its stored start. The external offset shifts incoming positions in the session. In **Setup › Peripherals › Synchronization**, the offset beside the MTC Generator Port sets that port’s machine calibration in samples, with its millisecond equivalent. MIDI Beat Clock uses the same calibration for this port.

A stopped full-frame message locates the cursor. Forward quarter frames establish lock. A corroborated stopped locate preserves the first attack, and playback then runs on the device’s sample clock at normal pitch. Persistent drift greater than one frame for one second causes a relocate. A drifting master can therefore cause an audible jump. No continuous speed correction is applied. Session Setup offers three **Freewheel** modes. **None** stops on a discontinuity or after two frames plus a 10% delivery margin without valid quarter frames. **Frames** continues on the sample clock through 4–40 missing frames (default 8). **Jam Sync** continues on the sample clock after lock, including extended timecode loss. A returning source within the tracking tolerance resumes without relocating. If the position jumps during Jam Sync, two consecutive groups must agree before the transport adopts the new position. Press Stop or send MIDI Stop to end playback. Take MTC chase offline to record. External MIDI Beat Clock following is unavailable in this revision. An external sample-clock reference may be appropriate when a production requires continuous, tight synchronization.

The generator sends quarter frames while rolling and full-frame messages on locates with Gen MTC enabled. A quarter frame that is late by up to one group (two frames) is still sent, spaced on the grid; when output falls further behind while rolling, the generator sends a full-frame message for the live frame and rejoins at the next group. Both directions support 23.976, 24, 25, 29.97 non-drop, 29.97 drop-frame and 30 fps. Pull-down sessions interpret the 24/30 wire codes using the corresponding fractional rates. Timecode calculations use the project rate and preserve drop-frame labels.

Session Setup displays the last absolute **Received timecode** before applying Session Start or External Timecode Offset. Click **Use received position**, or press **=** in the Session Start field, to copy it. OK applies the new start. When tracks exist, choose whether clips keep their timecode or their distance from session start. The signed **External Timecode Offset** in Session Setup and in the Setup menu edits one value, stored in samples. MTC chase uses incoming time minus Session Start plus this offset. A positive offset moves the cursor later. A negative result leaves the cursor and selection in place. This also applies to absolute timecode typed in Spot.

The reader accepts wire code 24 for 24/23.976, 25 for 25, 30 drop for 29.97 drop, and 30 for 30/29.97 non-drop. A changed code or a sustained speed discrepancy above 0.05% between the two rates sharing a code displays a warning. The session keeps its chosen rate and can still lock. **Ctrl+J** (Windows/Linux) or **Cmd+J** (macOS) toggles Online. The Online lamp blinks while waiting and stays lit when locked. Gen MTC and Online are mutually exclusive to avoid feeding timecode back into the reader.

**For control clients.** `setup.mtc` reads or sets `input`, `online`, `freewheel` (`none`, `frames` or `jam_sync`) and `freewheel_frames`. Legacy `jam_sync` remains accepted. `setup.mtc_output` reads or sets `port`, `enabled` and `offset_samples` (the selected port's machine calibration, shared with Beat Clock). `list_ports:true` enumerates destinations. Disabling the generator retains its selected port. `setup.session` accepts `start_timecode`, `keep` (`relative` by default, or `timecode`), `external_offset_timecode`, legacy `external_offset_frames` and the same freewheel settings. Changing only the rate preserves a valid start label and the stored offset in samples. `setup.external_timecode_offset` accepts signed `timecode`, `samples` or `frames`. The status returned by `setup.midi_sync_status` includes the incoming position and wire rate, any rate warning, and freewheel state. The engine without a desktop host reports Transport Online as unsupported.

`setup.midi_input_devices {"enable": [names], "disable": [names]}` switches devices as the
checkboxes do; the reply lists each device's `name`, `enabled` and `open`.

## MIDI input verification

- Linux: live play was checked with an Akai MPK mini 3; recording used a virtual input.
- The original macOS timing reproducer in
  [#1893](https://github.com/storytold/soundcraft/issues/1893#current-behaviour) lists a CoreMIDI
  virtual source for MIDI input and a Fireface UFX hardware loopback for audio.
  [#1994](https://github.com/storytold/soundcraft/pull/1994#platforms) reports the macOS
  loopback follow-up without naming its MIDI source, and explicitly names teVirtualMIDI
  for the Windows runs. Physical controller results in
  [#1475](https://github.com/storytold/soundcraft/issues/1475) were reported on candidate builds.
- **2026-12-14, macOS 27.2.1 (Apple silicon):** native desktop build of
  [`54ea9b82`](https://github.com/storytold/soundcraft/commit/54ea9b8283bc3ddcc6136bcdfc749b9b648cdb4d).
  Audio output was Dolby Audio Bridge at 48 kHz and 512 frames. A virtual CoreMIDI source sent
  nine MIDI 1.0 messages to an instrument track set to channel 1: three note-on/off pairs,
  CC1, and a channel-2 note-on/off pair as a control. SoundCraft reported nine messages
  received and zero dropped. The take and its MIDI export kept only notes 60, 64 and 67,
  their velocities (96, 84 and 72), their note-offs, and CC1 value 50. A disarmed track
  recorded nothing. After disconnecting the source, disarming the track and reopening the
  session, the saved clip drove the built-in subtractive synth during transport playback.
  The Mix meter showed signal only with the clip unmuted; a separate offline bounce was
  silent when muted and non-silent when unmuted.

This macOS check verifies record, save, reopen and playback through a virtual input. It does
not retest a physical controller, drivers, or Windows playback on the same revision. The
[alpha gate](roadmap.md#alpha-gate) remains open.
