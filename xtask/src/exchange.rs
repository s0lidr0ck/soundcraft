//! `cargo xtask exchange <song.aaf|song.omf> [options]`: imports a song from another program (or one of
//! ours) through `soundcraft-cli`, saves and reopens it, and writes what came in as a page to compare
//! with the other program. See `docs/exchange-tries/README.md`.

use super::plugins::{Ended, Runner, SETTINGS, answer, cli, far_apart, read_wav, remove_run, remove_stopped_runs, work_folder};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const USAGE: &str =
    "usage: cargo xtask exchange <song.aaf|song.omf> [--media <folder>] [--from <session.scraft>] [--cli <soundcraft-cli>] [--out <page.md>]";
/// How far apart two renders may be, sample by sample, and still count as the same: about -100 dB.
const SAME: f32 = 1e-5;

struct Options {
    song: PathBuf,
    /// Where its audio files are: the song's own folder when not given.
    media: Option<PathBuf>,
    /// The SoundCraft session it was exported from.
    from: Option<PathBuf>,
    cli: Option<PathBuf>,
    out: PathBuf,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let path = |p: &String| std::path::absolute(p).map_err(|e| format!("{p}: {e}"));
        let (mut song, mut media, mut from, mut cli) = (None, None, None, None);
        let mut out = super::root().join("target/exchange/result.md");
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || path(args.next().ok_or_else(|| format!("{arg} needs a value\n{USAGE}"))?);
            match arg.as_str() {
                "--media" => media = Some(value()?),
                "--from" => from = Some(value()?),
                "--cli" => cli = Some(value()?),
                "--out" => out = value()?,
                _ if arg.starts_with("--") || song.is_some() => return Err(format!("unknown option {arg}\n{USAGE}")),
                _ => song = Some(path(arg)?),
            }
        }
        Ok(Self { song: song.ok_or(USAGE)?, media, from, cli, out })
    }
}

/// Runs engine commands in a `soundcraft-cli` of their own, on the session `from` if there is one, and
/// returns what it printed. They go through a file: a long song's plan is too long for a command line.
fn script(r: &Runner, from: Option<&Path>, commands: &[(&str, Value)]) -> Result<String, String> {
    let file = r.file("commands.txt");
    let lines: String = commands.iter().map(|(id, params)| format!("{id} {params}\n")).collect();
    std::fs::write(&file, lines).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut c = Command::new(&r.cli);
    c.arg("script").arg(&file).current_dir(&r.dir).env("SOUNDCRAFT_CONFIG_DIR", r.file(SETTINGS)).env("SOUNDCRAFT_NO_PREFS", "0");
    if let Some(from) = from {
        c.arg("--in").arg(from);
    }
    match r.wait(c, r.timeout)? {
        Ended::Fine(out, _) => Ok(out),
        Ended::Error(why, _) => Err(why),
        Ended::Crashed(how) => Err(format!("soundcraft-cli crashed: {how}")),
        Ended::TimedOut => Err("soundcraft-cli took more than an hour".into()),
    }
}

fn bounce(to: &Path) -> (&'static str, Value) {
    ("file.bounce_mix", json!({"path": to, "format": "wav", "bit_depth": "32f"}))
}

/// A place or a length in samples, as minutes and seconds with the samples in brackets.
fn time(samples: &Value, rate: f64) -> String {
    let samples = samples.as_f64().unwrap_or(0.0);
    let ms = (samples / rate * 1000.0).round() as i64;
    format!("{}:{:02}.{:03} ({samples})", ms / 60_000, ms / 1000 % 60, ms % 1000)
}

/// The clips of an inspected session, a row for each: track, clip, start, length, where it starts in
/// its file, the file's channels, fades, gain.
fn clips(session: &Value) -> Vec<[String; 8]> {
    let rate = session["sample_rate"].as_f64().unwrap_or(1.0);
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let at = |v: &Value| time(v, rate);
    let fade = |v: &Value| if v.as_f64().unwrap_or(0.0) > 0.0 { at(v) } else { "none".into() };
    let text = |v: &Value| v.as_str().unwrap_or_default().replace('|', "/");
    let sources = list(&session["sources"]);
    let mut rows = Vec::new();
    for track in list(&session["tracks"]) {
        for clip in list(&track["clips"]) {
            let file = sources.iter().find(|s| s["id"] == clip["source"]);
            let channels = file.map_or("?".into(), |f| format!("{}{}", f["channels"], if f["loaded"] == false { ", offline" } else { "" }));
            rows.push([
                text(&track["name"]),
                text(&clip["name"]),
                at(&clip["start"]),
                at(&clip["length"]),
                at(&clip["offset"]),
                channels,
                format!("{} / {}", fade(&clip["fade_in"]), fade(&clip["fade_out"])),
                format!("{:.1} dB", clip["gain_db"].as_f64().unwrap_or(0.0)),
            ]);
        }
    }
    rows
}

/// How two renders of a song compare, in words.
fn compared(a: &[Vec<f32>], b: &[Vec<f32>]) -> String {
    match far_apart(a, b) {
        far if far <= SAME => "the same".into(),
        far if far.is_finite() => format!("different, by up to {:.0} dBFS", 20.0 * far.log10()),
        _ => "different in length or channels".into(),
    }
}

/// Imports the song and writes the page. An error when what was saved doesn't come back the same.
fn check(r: &Runner, o: &Options) -> Result<(), String> {
    let folder = o.media.as_deref().or(o.song.parent()).ok_or("the song has no folder")?;
    let preview = answer(&script(r, None, &[("file.preview_aaf", json!({"path": o.song, "media_dir": folder}))])?, "file.preview_aaf")?;
    let plan = &preview["plan"];
    let tracks = preview["tracks"].as_array().or(plan["tracks"].as_array()).ok_or("the preview lists no tracks")?;
    let (selected, left_out): (Vec<usize>, Vec<usize>) = (0..tracks.len()).partition(|i| tracks[*i]["importable"] != false);
    let rate = preview["sample_rate"].as_u64().or(plan["sample_rate"].as_u64()).ok_or("the preview names no sample rate")?;

    let (session, first, again) = (r.file("song.scraft"), r.file("first.wav"), r.file("again.wav"));
    let out = script(
        r,
        None,
        &[
            ("session.new", json!({"sample_rate": rate})),
            ("file.import_aaf", json!({"plan": plan, "media_dir": folder, "selected": selected, "mapping": "relative"})),
            ("session.inspect", json!({"detail": "full"})),
            bounce(&first),
            ("session.save_as", json!({"path": session})),
        ],
    )?;
    let (report, imported) = (answer(&out, "file.import_aaf")?, answer(&out, "session.inspect")?);
    let out = script(r, Some(&session), &[("session.inspect", json!({"detail": "full"})), bounce(&again)])?;
    let (was, is) = (clips(&imported), clips(&answer(&out, "session.inspect")?));
    let (sound, reopened) = (read_wav(&first)?, read_wav(&again)?);
    let same_sound = compared(&sound, &reopened);

    let file_name = o.song.file_name().unwrap_or_default().to_string_lossy();
    let mut page = format!("# {file_name} in SoundCraft {}\n\n", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(page, "{} {}, {rate} Hz, {} of {} tracks.\n", std::env::consts::OS, std::env::consts::ARCH, selected.len(), tracks.len());
    let _ = writeln!(page, "- Clips after save and reopen: {}", if was == is { "the same" } else { "different" });
    let _ = writeln!(page, "- Sound after save and reopen: {same_sound}");
    if let Some(from) = &o.from {
        let original = r.file("original.wav");
        script(r, Some(from), &[bounce(&original)])?;
        let _ = writeln!(page, "- Sound against the session it was exported from: {}", compared(&read_wav(&original)?, &sound));
    }
    page.push_str("\nTimes are minutes:seconds from the start of the song, with samples in brackets.\n");
    page.push_str(
        "\n| Track | Clip | Start | Length | Starts in its file at | Channels | Fade in / out | Gain |\n|---|---|---|---|---|---|---|---|\n",
    );
    for row in &was {
        let _ = writeln!(page, "| {} |", row.join(" | "));
    }
    let markers = imported["markers"].as_array().into_iter().flatten();
    let markers: Vec<_> = markers.map(|m| format!("- {} at {}\n", m["name"].as_str().unwrap_or_default(), time(&m["start"], rate as f64))).collect();
    if !markers.is_empty() {
        let _ = write!(page, "\n## Markers\n\n{}", markers.concat());
    }
    let names = |of: &Value| of.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
    let missed = left_out.iter().map(|i| format!("Track left out: {}", tracks[*i]["name"].as_str().unwrap_or_default()));
    let notes: Vec<String> = missed.chain(names(&report["warnings"])).chain(names(&report["offline"])).collect();
    if !notes.is_empty() {
        page.push_str("\n## Notes from the import\n\nThey can hold folder names. Take those out before you share this page.\n\n");
        for note in notes {
            let _ = writeln!(page, "- {}", note.replace('\n', " "));
        }
    }
    if let Some(dir) = o.out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&o.out, page).map_err(|e| format!("{}: {e}", o.out.display()))?;
    println!("{}", o.out.display());
    if was == is && same_sound == "the same" { Ok(()) } else { Err("the song isn't the same after save and reopen".into()) }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let o = Options::parse(args)?;
    let dir = super::root().join("target/exchange");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let cli = cli(o.cli.clone())?;
    remove_stopped_runs(&dir);
    let (work, running) = work_folder(&dir)?;
    let r = Runner { cli, dir: work, timeout: Duration::from_secs(3_600) };
    let done = check(&r, &o);
    drop(running);
    remove_run(&r.dir);
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What people compare with the other program, and what tells a changed song from the same one.
    #[test]
    fn a_clip_is_described_and_a_change_is_seen() {
        let song = |offset: u32, loaded: bool| {
            json!({"sample_rate": 48_000, "sources": [{"id": 7, "channels": 2, "loaded": loaded}],
                "tracks": [{"name": "Lead | Vox", "clips": [{"name": "Take", "source": 7, "start": 48_000 * 61, "length": 24_000, "offset": offset}]}]})
        };
        let rows = clips(&song(4_800, true));
        assert_eq!(rows[0][..6], ["Lead / Vox", "Take", "1:01.000 (2928000)", "0:00.500 (24000)", "0:00.100 (4800)", "2"]);
        assert_ne!(rows, clips(&song(4_801, true)), "one sample off");
        assert!(clips(&song(4_800, false))[0][5].contains("offline"));

        let sound = vec![vec![0.5, 0.25]];
        assert_eq!(compared(&sound, &sound), "the same");
        assert!(compared(&sound, &[vec![0.5, 0.15]]).contains("-20 dBFS"));
        assert!(compared(&sound, &[vec![0.5]]).contains("length"));
    }

    #[test]
    fn options_are_read() {
        let parse = |args: &[&str]| Options::parse(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>());
        let o = parse(&["song.aaf", "--media", "Audio", "--from", "song.scraft"]).unwrap();
        assert!(o.song.is_absolute() && o.song.ends_with("song.aaf") && o.media.unwrap().ends_with("Audio") && o.from.is_some());
        for wrong in [&[][..], &["--media"], &["a.aaf", "b.aaf"], &["a.aaf", "--nope", "x"]] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }
}
