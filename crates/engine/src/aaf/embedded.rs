//! Map a seekable AAF preview onto editable SoundCraft tracks. Selected tracks share complete decoded sources
//! and each edit retains its original source offset. The caller commits the completely built session in one undo step.
use super::level::{self, Level, Levels, Notes, TrackLevel, TrackNotes, samples};
use super::stereo;
use super::{bad, selection};
use crate::Result;
use craft_aaf::{
    aaf::preview::Preview,
    model::{CClip, CItem, CKind, CTrack, Composition, Document, Gain, TrackMix},
    time::Tick,
};
use serde_json::{Value, json};
use soundcraft_interchange::aaf::{fade_shape, mob_urn_from_hex};
use soundcraft_interchange::{HandleReport, ImportMarker, Imported, Rational, Report, marker_locations, marker_losses};
use soundcraft_model::{ChannelFormat, Clip, ClipId, Fade, FadeShape, FileFormat, Session, Source, SourceAudio, SourceId, Track, TrackId, TrackKind};
use soundcraft_time::{FrameRate, MAX_POSITION, SampleRate, TimeFormat};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

struct Opened {
    preview: Preview,
    token: Value,
    warnings: Vec<String>,
    /// The file's size and modification time when it was opened, with a handle to check them again.
    stamp: crate::io::AafStamp,
}

fn open(path: &str, media_dir: &str) -> Result<Option<Opened>> {
    let (file, path) = crate::io::open_aaf(path, media_dir)?;
    let stamp = crate::io::AafStamp::new(&file)?;
    let mut report = craft_aaf::Report::default();
    let preview = match Preview::open_with_stereo(file, &Default::default(), &mut report) {
        Ok(reader) => reader,
        Err(_) if stamp.bytes <= 512 << 20 => return Ok(None), // Preserve the external reader's diagnostics.
        Err(e) => return Err(bad(e.to_string())),
    };
    if !(0..preview.document().sources.len()).any(|i| preview.is_embedded(i)) {
        return Ok(None);
    }
    // The reader reports what it skips over the whole file, not only the chosen composition's tracks.
    let warnings: Vec<_> = report.entries.into_iter().map(|e| format!("{} ({} occurrences in the whole file)", e.message, e.count)).collect();
    // The token carries the checked path, as given and made absolute, as JSON text, so it must be UTF-8.
    let path =
        path.to_str().ok_or_else(|| bad("The AAF file's location contains characters that are not valid UTF-8; move or rename it and try again"))?;
    let token = json!({"path":path,"bytes":stamp.bytes,"modified_ns":stamp.modified_ns});
    Ok(Some(Opened { preview, warnings, token, stamp }))
}

/// Notes what the import approximates on these sound tracks, only when they have it: transitions
/// that name no other curve become equal-power fades, and of several gain lines on one edit only
/// the outermost is kept. Pan and plugins are effects, which the reader already reports.
fn approximations<'a>(doc: &Document, tracks: impl IntoIterator<Item = &'a CTrack>, warnings: &mut Vec<String>) {
    let (mut transitions, mut lines) = (0usize, 0usize);
    for item in tracks.into_iter().flat_map(|t| &t.items) {
        match item {
            CItem::Transition(t) if fade_shape(&t.effect) == FadeShape::EqualPower => transitions += 1,
            CItem::Clip(c) if several_lines(doc, c) => lines += 1,
            _ => {}
        }
    }
    if transitions > 0 {
        warnings.push(format!("Sound transitions become equal-power fades ({transitions} occurrences)"));
    }
    if lines > 0 {
        warnings.push(format!("Clip gain lines inside a nested clip that has its own gain line are bypassed ({lines} occurrences)"));
    }
}

/// Notes each of these sources whose audio is converted to the composition's rate `sr`.
fn conversions(doc: &Document, used: impl IntoIterator<Item = usize>, sr: u32, warnings: &mut Vec<String>) {
    let used: BTreeSet<usize> = used.into_iter().collect();
    for s in used.into_iter().filter_map(|i| doc.sources.get(i)).filter(|s| s.sample_rate != sr) {
        warnings.push(format!("Converted to the song's sample rate: {} is {} Hz, the song {sr} Hz", s.name, s.sample_rate));
    }
}

/// Notes what the composition holds that no import carries over: its picture tracks and what its
/// markers lose, when those are wanted.
fn omissions(c: &Composition, markers: &[ImportMarker], warnings: &mut Vec<String>) {
    warnings.extend(marker_losses(markers));
    let pictures = c.tracks.iter().filter(|t| t.kind == CKind::Picture).count();
    if pictures > 0 {
        warnings.push(format!("Picture tracks are not imported ({pictures} occurrences)"));
    }
}

/// A sound track's name. The reader gives a slot without a name an empty one; like the external
/// reader, the import calls it `Audio N` after its track number, and says so.
fn track_name(t: &CTrack) -> String {
    if t.name.trim().is_empty() { format!("Audio {}", t.number) } else { t.name.clone() }
}

/// Notes each of these sound tracks that [`track_name`] names.
fn unnamed<'a>(tracks: impl IntoIterator<Item = &'a CTrack>, warnings: &mut Vec<String>) {
    for t in tracks.into_iter().filter(|t| t.name.trim().is_empty()) {
        warnings.push(format!("Unnamed AAF sound track {}: assigned {}", t.number, track_name(t)));
    }
}

/// Whether more than one of the clip and the nested clips it plays through has a gain line. Their
/// product is no line, so [`leaf`] keeps the first.
fn several_lines(doc: &Document, outer: &CClip) -> bool {
    let mut clip = outer;
    let mut found = false;
    for _ in 0..=16 {
        if matches!(clip.gain, Some(Gain::Varying { .. })) {
            if found {
                return true;
            }
            found = true;
        }
        let inner = doc.sources.get(clip.source).and_then(|s| s.nested).and_then(|n| doc.nested.get(n)).and_then(|nc| match nc.tracks.as_slice() {
            [track] => match track.items.as_slice() {
                [CItem::Clip(inner)] => Some(inner),
                _ => None,
            },
            _ => None,
        });
        let Some(inner) = inner else { return false };
        clip = inner;
    }
    false
}

fn composition<'a>(doc: &'a Document, id: Option<&str>) -> Result<&'a Composition> {
    if let [only] = doc.compositions.as_slice()
        && id.is_none()
    {
        return Ok(only);
    }
    // The MobID as craft-aaf gives it (hex) or as the external reader lists it (a SMPTE URN).
    let matches = |c: &Composition| c.aaf_mob_id.as_deref().is_some_and(|m| Some(m) == id || mob_urn_from_hex(m).as_deref() == id);
    if let Some(c) = doc.compositions.iter().find(|c| id.is_some() && matches(c)) {
        return Ok(c);
    }
    let choices: Vec<_> = doc.compositions.iter().filter_map(|c| Some((&c.name, c.aaf_mob_id.as_ref()?))).collect();
    Err(bad(format!("Choose exactly one composition by MobID: {choices:?}")))
}

/// Whether the composition's sound tracks use embedded essence, directly or through nested
/// compositions. One that uses only external files goes to the external reader, even when another
/// composition in the same file embeds its media.
/// Each nested composition is looked at once per depth: the reader shares a nested composition
/// among every clip that uses it, so walking every path could take exponential time.
fn uses_embedded(preview: &Preview, c: &Composition) -> bool {
    type Seen = HashMap<(usize, u8), bool>;
    fn clip(preview: &Preview, clip: &CClip, depth: u8, seen: &mut Seen) -> bool {
        preview.is_embedded(clip.source)
            || depth < 16 && preview.document().sources.get(clip.source).and_then(|s| s.nested).is_some_and(|n| nested(preview, n, depth, seen))
    }
    fn nested(preview: &Preview, n: usize, depth: u8, seen: &mut Seen) -> bool {
        if let Some(&known) = seen.get(&(n, depth)) {
            return known;
        }
        seen.insert((n, depth), false);
        let found = preview.document().nested.get(n).is_some_and(|nc| {
            nc.tracks.iter().flat_map(|t| &t.items).any(|i| matches!(i, CItem::Clip(inner) if clip(preview, inner, depth + 1, seen)))
        });
        seen.insert((n, depth), found);
        found
    }
    let mut seen = Seen::new();
    c.tracks.iter().filter(|t| t.kind == CKind::Sound).flat_map(|t| &t.items).any(|i| matches!(i, CItem::Clip(cl) if clip(preview, cl, 0, &mut seen)))
}

fn session(c: &Composition, warnings: &mut Vec<String>) -> Result<Session> {
    let sr = SampleRate::new(c.sample_rate).map_err(|e| bad(e.to_string()))?;
    let mut s = Session::new(&c.name, sr);
    // With no picture or timecode slot the reader takes a sound slot's edit rate, the sample rate,
    // as the composition's. That is no frame clock: keep the session's default one, as the external
    // reader does for a composition without timecode.
    let audio_clock = c.start_tc == 0
        && !c.tracks.iter().any(|t| t.kind == CKind::Picture)
        && i128::from(c.rate.num) == i128::from(c.sample_rate) * i128::from(c.rate.den);
    if audio_clock {
        warnings.push(format!("No composition timecode: start=0, frame rate defaults to {}", s.frame_rate.label()));
        return Ok(s);
    }
    s.frame_rate = FrameRate::ALL
        .into_iter()
        .find(|r| {
            let (n, d) = r.rational();
            i128::from(n) * i128::from(c.rate.den) == i128::from(d) * i128::from(c.rate.num) && r.is_drop() == c.drop
        })
        .ok_or_else(|| bad("unsupported composition frame rate"))?;
    s.timecode_start = Rational(c.start_tc.checked_mul(c.rate.den).ok_or_else(|| bad("timecode overflow"))?, c.rate.num)
        .samples(c.sample_rate)
        .map_err(|e| bad(e.to_string()))?;
    Ok(s)
}

/// What [`analyze`] found.
pub(super) enum Analysis {
    /// The preview of a composition that uses embedded media.
    Embedded(Value),
    /// The external reader reads it: with this composition (a SMPTE URN, the form it matches) when
    /// one was chosen here, otherwise with the caller's.
    External(Option<String>),
}

pub(super) fn analyze(path: &str, dir: &str, id: Option<&str>) -> Result<Analysis> {
    // The external reader matches only the SMPTE URN form, so a hex MobID is converted here too.
    let Some(mut opened) = open(path, dir)? else { return Ok(Analysis::External(id.and_then(mob_urn_from_hex))) };
    let doc = opened.preview.document();
    let c = composition(doc, id)?;
    if !uses_embedded(&opened.preview, c) {
        return Ok(Analysis::External(c.aaf_mob_id.as_deref().and_then(mob_urn_from_hex)));
    }
    let s = session(c, &mut opened.warnings)?;
    opened.token["composition"] = json!(c.aaf_mob_id);
    // The sources this composition's sound edits use, as the external preview counts them.
    let mut used = HashSet::new();
    let mut refused = Vec::new();
    let (mixes, rights) = (track_mixes(&opened.preview, c), right_channels(&opened.preview, c));
    let (mut notes, mut track_notes) = (Notes::default(), TrackNotes::default());
    let mut imported = Vec::new();
    let tracks: Vec<_> = c
        .tracks
        .iter()
        .filter(|t| t.kind == CKind::Sound)
        .enumerate()
        .map(|(index, t)| {
            let right = rights.get(index).copied().flatten();
            let clips = t.items.iter().filter_map(|i| if let CItem::Clip(cl) = i { Some(cl) } else { None });
            let others = right.into_iter().flat_map(|t| &t.items).filter_map(|i| if let CItem::Clip(cl) = i { Some(cl) } else { None });
            let leaves: Vec<_> = clips.clone().chain(others).filter_map(|cl| leaf(doc, cl, c.sample_rate).ok()).map(|l| l.index).collect();
            used.extend(leaves.iter().copied());
            let channels = if right.is_some() { Some(2) } else { leaves.iter().map(|&i| doc.sources[i].channels).max() };
            // The checks the import makes, from the file's metadata: no audio is read here.
            let name = track_name(t);
            match check_channels(&opened.preview, s.sample_rate.hz(), t, right, mixes.get(index).copied().flatten()) {
                Ok((checked, right)) => {
                    let alone = note_edits(&checked, right.as_ref(), &mut notes);
                    imported.extend(checked.edits.iter().chain(right.iter().flat_map(|r| &r.edits)).map(|e| e.leaf.index));
                    track_notes.add(&checked.level);
                    json!({"index":index,"name":name,"channels":channels,"clips":clips.count() + alone,"importable":true})
                }
                Err(e) => {
                    let problem = e.to_string();
                    refused.push(format!("Track {} ({name}) cannot be imported: {problem}", index + 1));
                    json!({"index":index,"name":name,"channels":channels,"clips":clips.count(),"importable":false,"problem":problem})
                }
            }
        })
        .collect();
    unnamed(c.tracks.iter().filter(|t| t.kind == CKind::Sound), &mut opened.warnings);
    opened.warnings.extend(refused);
    // With no rate tag and sound slots clocked at the picture rate, the reader assumes 48 kHz for
    // the composition. Audio all at one other rate is then all converted.
    let mut rates = used.iter().map(|&i| doc.sources[i].sample_rate);
    if let Some(rate) = rates.next()
        && rate != c.sample_rate
        && rates.all(|r| r == rate)
    {
        opened.warnings.push(format!(
            "The composition's sample rate reads as {} Hz but its audio is {rate} Hz; the file may not state the composition's rate",
            c.sample_rate
        ));
    }
    conversions(doc, imported, c.sample_rate, &mut opened.warnings);
    approximations(doc, c.tracks.iter().filter(|t| t.kind == CKind::Sound), &mut opened.warnings);
    notes.warn_lines(&mut opened.warnings);
    notes.warn_limited(&mut opened.warnings);
    track_notes.warn(&mut opened.warnings);
    omissions(c, &c.markers.iter().map(ImportMarker::from).collect::<Vec<_>>(), &mut opened.warnings);
    Ok(Analysis::Embedded(
        json!({"plan":{"embedded_aaf":opened.token},"name":s.name,"sample_rate":c.sample_rate,"frame_rate":s.frame_rate.label(),"timecode_start":s.timecode_start,
        "start_timecode":s.format_position(0,TimeFormat::Timecode),"tracks":tracks,"sources":used.len(),"markers":c.markers.len(),"warnings":opened.warnings}),
    ))
}

struct Leaf<'a> {
    index: usize,
    first: i64,
    /// The exact source offset that `first` rounds.
    start: Tick,
    /// The static gains along the way, multiplied.
    gain: f64,
    /// The outermost gain line along the way.
    line: Option<level::Line<'a>>,
}

fn leaf<'a>(doc: &'a Document, outer: &'a CClip, rate: u32) -> Result<Leaf<'a>> {
    let mut clip = outer;
    let mut start = Tick::ZERO;
    let mut gain = 1.0;
    let mut line = None;
    for _ in 0..=16 {
        // Where the edit begins in this clip, which its gain line counts from.
        let begins = start;
        // The nested offsets add up exactly and are rounded to samples once: rounding each would
        // put a clip whose offsets aren't whole samples (29.97 fps at 48 kHz) a sample out.
        start = Tick(start.0.checked_add(clip.start.0).ok_or_else(|| bad("source offset overflow"))?);
        let first = samples(start, rate);
        match &clip.gain {
            Some(Gain::Constant(g)) => gain *= g,
            Some(Gain::Varying { linear, points }) if line.is_none() => line = Some(level::Line { begins, linear: *linear, points }),
            _ => {}
        }
        let src = doc.sources.get(clip.source).ok_or_else(|| bad("edit names a missing source"))?;
        let Some(n) = src.nested else { return Ok(Leaf { index: clip.source, first, start, gain, line }) };
        let nested = doc.nested.get(n).ok_or_else(|| bad("edit names a missing nested composition"))?;
        let [track] = nested.tracks.as_slice() else { return Err(bad("nested edit does not address one sound slot")) };
        let [CItem::Clip(inner)] = track.items.as_slice() else { return Err(bad("nested sequence needs multiple edits or gaps")) };
        let end = start.0.checked_add(outer.len.0).ok_or_else(|| bad("source offset overflow"))?;
        if track.kind != CKind::Sound || first < 0 || samples(Tick(end), rate) > samples(inner.len, rate) {
            return Err(bad("edit outside nested sound slot"));
        }
        clip = inner;
    }
    Err(bad("too many nested compositions"))
}

/// Builds and checks the selected tracks from the AAF's metadata and returns them with the step
/// that reads their sources' audio, which the caller runs only after its own destination checks.
pub(super) fn import(token: &Value, params: &Value) -> Result<(Imported, super::Decode)> {
    let path = token["path"].as_str().ok_or_else(|| bad("missing AAF path"))?;
    let dir = params["media_dir"].as_str().ok_or_else(|| bad("missing media folder"))?;
    let mut opened = open(path, dir)?.ok_or_else(|| bad("embedded AAF changed since analysis"))?;
    let c = composition(opened.preview.document(), token["composition"].as_str())?;
    opened.token["composition"] = json!(c.aaf_mob_id);
    if *token != opened.token {
        return Err(bad("AAF changed since analysis; analyze it again"));
    }
    let tracks: Vec<_> = c.tracks.iter().filter(|t| t.kind == CKind::Sound).collect();
    let selected = selection(params, tracks.len())?;
    let chosen = tracks.iter().enumerate().filter(|(i, _)| selected.contains(i)).map(|(_, t)| *t);
    unnamed(chosen.clone(), &mut opened.warnings);
    approximations(opened.preview.document(), chosen, &mut opened.warnings);
    let markers: Vec<_> = if super::with_markers(params)? { c.markers.iter().map(ImportMarker::from).collect() } else { Vec::new() };
    omissions(c, &markers, &mut opened.warnings);
    let (mixes, rights) = (track_mixes(&opened.preview, c), right_channels(&opened.preview, c));
    let mut builder = Builder {
        reader: &opened.preview,
        session: {
            let mut s = session(c, &mut opened.warnings)?;
            s.markers = marker_locations(&markers, Some(Rational(c.rate.num, c.rate.den)), c.sample_rate);
            s
        },
        sources: HashMap::new(),
        handles: Vec::new(),
        samples: 0,
        notes: Notes::default(),
        track_notes: TrackNotes::default(),
        lefts: Vec::new(),
    };
    for (i, t) in tracks.into_iter().enumerate().filter(|(i, _)| selected.contains(i)) {
        let right = rights.get(i).copied().flatten();
        builder.track(t, right, mixes.get(i).copied().flatten()).map_err(|e| bad(format!("track {} ({}): {e}", i + 1, track_name(t))))?;
    }
    let rate = c.sample_rate;
    conversions(opened.preview.document(), builder.sources.keys().copied(), rate, &mut opened.warnings);
    builder.notes.warn_lines(&mut opened.warnings);
    builder.notes.warn_limited(&mut opened.warnings);
    builder.track_notes.warn(&mut opened.warnings);
    // All selected edits and the aggregate pool size are checked; no audio has been read yet.
    let Builder { mut session, sources, handles, lefts, .. } = builder;
    let decoded = |src: &Source| src.frames.checked_mul(u64::from(src.channels));
    let joins = stereo::join(&mut session, &lefts, decoded, &mut opened.warnings);
    let Opened { preview, stamp, .. } = opened;
    let read_audio: super::Decode = Box::new(move |incoming: &mut Session| {
        for (index, id) in sources {
            let buffer = crate::io::at_rate(decode(&preview, index)?, rate, crate::io::MAX_IMPORT_SAMPLES)
                .map_err(|e| bad(e.message("an embedded recording is too long to convert")))?;
            incoming.pool.insert(id, Arc::new(SourceAudio::new(buffer)));
        }
        // A save in place during the reads changes the open file's size or modification time;
        // the caller then discards the staged audio.
        stamp.check_unchanged()?;
        joins.complete(incoming)
    });
    Ok((Imported { session, report: Report { warnings: opened.warnings, handles } }, read_audio))
}

/// One edit of a sound track that the import supports, as [`check_track`] found it.
struct Edit<'a> {
    clip: &'a CClip,
    leaf: Leaf<'a>,
    level: Level,
    /// Timeline position and length, in samples.
    start: i64,
    len: i64,
    fade_in: Fade,
    fade_out: Fade,
    /// Sample frames in the edit's source, at the session's rate.
    frames: i64,
}

/// A sound track whose every edit the import supports.
struct CheckedTrack<'a> {
    layout: Option<ChannelFormat>,
    edits: Vec<Edit<'a>>,
    level: TrackLevel,
}

/// Whether the import supports every edit of a sound track at the session's sample rate `sr`,
/// judged from the AAF's metadata alone (no audio is read): the timeline range, nested edits, the
/// channel layout, embedded PCM, the source window and rate, gain and transitions. The preview flags
/// a track this refuses, and the import checks each selected track with it before reading audio, so
/// the two agree.
/// `joined` is for one channel of a stereo track, whose mix that track has.
fn check_track<'a>(reader: &'a Preview, sr: u32, t: &'a CTrack, mix: Option<&TrackMix>, joined: bool) -> Result<CheckedTrack<'a>> {
    let doc = reader.document();
    let mut pos = Tick::ZERO;
    let mut edits = Vec::new();
    let mut layout = None;
    let mut levels = Levels::default();
    // Each source's full decoded size, counted once however many of the track's edits use it.
    let mut full_sources: HashMap<usize, u64> = HashMap::new();
    for (i, item) in t.items.iter().enumerate() {
        let delta = if matches!(item, CItem::Transition(_)) { -item.len().0 } else { item.len().0 };
        let end = Tick(pos.0.checked_add(delta).ok_or_else(|| bad("timeline overflow"))?);
        let start = samples(pos, sr);
        let stop = samples(end, sr);
        if !(0..=MAX_POSITION).contains(&stop) {
            return Err(bad("timeline outside supported range"));
        }
        if let CItem::Clip(c) = item {
            let mut l = leaf(doc, c, sr)?;
            let src = &doc.sources[l.index];
            let mut len = stop - start;
            let this = match src.channels {
                1 => ChannelFormat::Mono,
                2 => ChannelFormat::Stereo,
                _ => return Err(bad("unsupported channel layout")),
            };
            if layout.replace(this).is_some_and(|old| old != this) {
                return Err(bad("mixed channel layouts on track"));
            }
            let frames = source_window(reader, sr, &mut l, &mut len, c.len)?;
            let level = levels.level(l.gain, l.line.as_ref(), c.len, len, sr)?;
            // A fade spans the clip's own rounded edge and the rounded edge of its neighbour,
            // so two fades that meet share one boundary sample.
            let transition = |at: Option<&CItem>| match at {
                Some(CItem::Transition(tr)) => (tr.len.0, fade_shape(&tr.effect)),
                _ => (0, FadeShape::default()),
            };
            let (len_in, shape_in) = transition(i.checked_sub(1).and_then(|n| t.items.get(n)));
            let (len_out, shape_out) = transition(t.items.get(i + 1));
            let edge = |t: Option<i64>| t.map(|t| samples(Tick(t), sr)).ok_or_else(|| bad("timeline overflow"));
            let fade_in = edge(pos.0.checked_add(len_in))? - start;
            // An edit shortened to its source's end can end before a fade-out of no length would start.
            let fade_out = (start + len - edge(end.0.checked_sub(len_out))?).max(0);
            // A transition as long as the edit spans all of its rounded timeline edges, however the
            // edit was shortened.
            if fade_in > stop - start || fade_out > len {
                return Err(bad("transition exceeds clip duration"));
            }
            let fade_in = fade_in.min(len);
            // The edit model has only pairwise crossfades: a clip's two fades may not overlap.
            if fade_in + fade_out > len {
                return Err(bad("overlapping transitions on one clip"));
            }
            let size =
                u64::try_from(frames).ok().and_then(|n| n.checked_mul(u64::from(src.channels))).ok_or_else(|| bad("source length overflow"))?;
            full_sources.insert(l.index, size);
            let fade = |len, shape| Fade { len, shape, curvature: 0.0 };
            edits.push(Edit { clip: c, leaf: l, level, start, len, fade_in: fade(fade_in, shape_in), fade_out: fade(fade_out, shape_out), frames });
        }
        pos = end;
    }
    // A track whose sources alone exceed the import's decoded budget can never be imported.
    if full_sources.values().try_fold(0u64, |sum, n| sum.checked_add(*n)).is_none_or(|n| n > crate::io::MAX_IMPORT_SAMPLES as u64) {
        return Err(bad("the track's full sources exceed the decoded import limit"));
    }
    // Both channels of a stereo track have the same lines, wherever their last edits end.
    let end = if joined { samples(pos, sr) } else { edits.iter().map(|e: &Edit| e.start + e.len).max().unwrap_or(0) };
    let stereo = joined || layout == Some(ChannelFormat::Stereo);
    let level = TrackLevel::new(&mut Levels::fader(), mix.unwrap_or(&TrackMix::default()), stereo, end, sr)?;
    edits.iter_mut().for_each(|e| level.lift(&mut e.level));
    Ok(CheckedTrack { layout, edits, level })
}

/// [`check_track`] for a track and, when it joins two mono channels, its right one.
fn check_channels<'a>(
    reader: &'a Preview,
    sr: u32,
    t: &'a CTrack,
    right: Option<&'a CTrack>,
    mix: Option<&TrackMix>,
) -> Result<(CheckedTrack<'a>, Option<CheckedTrack<'a>>)> {
    let left = check_track(reader, sr, t, mix, right.is_some())?;
    Ok((left, right.map(|right| check_track(reader, sr, right, mix, true)).transpose()?))
}

/// Notes the levels of a track's edits. One with a left and a right channel counts once when both have
/// the same to say. Returns how many edits have only a right channel.
fn note_edits(left: &CheckedTrack, right: Option<&CheckedTrack>, notes: &mut Notes) -> usize {
    let said = |e: &Edit| (e.start, (e.level.kept, e.level.limited));
    let lefts: HashMap<_, _> = left.edits.iter().map(said).collect();
    left.edits.iter().for_each(|e| notes.add(&e.level));
    let rights = right.into_iter().flat_map(|r| &r.edits);
    rights.clone().filter(|e| lefts.get(&e.start) != Some(&said(e).1)).for_each(|e| notes.add(&e.level));
    rights.filter(|e| !lefts.contains_key(&e.start)).count()
}

/// The right channel of each of a composition's sound tracks that joins two mono ones.
fn right_channels<'a>(reader: &'a Preview, c: &Composition) -> Vec<Option<&'a CTrack>> {
    let place = reader.document().compositions.iter().position(|other| std::ptr::eq(other, c));
    let sound = c.tracks.iter().enumerate().filter(|(_, t)| t.kind == CKind::Sound);
    sound.map(|(i, _)| place.and_then(|place| reader.right_channel(place, i))).collect()
}

/// The volume and pan the AAF gives each whole sound track of one of its compositions.
fn track_mixes<'a>(reader: &'a Preview, c: &Composition) -> Vec<Option<&'a TrackMix>> {
    let place = reader.document().compositions.iter().position(|other| std::ptr::eq(other, c));
    let sound = c.tracks.iter().enumerate().filter(|(_, t)| t.kind == CKind::Sound);
    sound.map(|(i, _)| place.and_then(|place| reader.track_mix(place, i))).collect()
}

/// Checks an edit's source window from the source's PCM descriptor and returns the source's length
/// in frames. `len` is the edit's length between its rounded timeline edges and `exact_len` its
/// length before rounding. When the window goes past the source's end only because of that
/// rounding, `leaf.first` is moved back so the window ends at the source's end. Where there is no
/// audio before it to move back to, `len` is shortened instead.
fn source_window(reader: &Preview, sr: u32, leaf: &mut Leaf, len: &mut i64, exact_len: Tick) -> Result<i64> {
    let s = &reader.document().sources[leaf.index];
    let pcm = reader.pcm(leaf.index).ok_or_else(|| bad(format!("{} requires supported embedded PCM", s.name)))?;
    let frames = i64::try_from(pcm.frames).map_err(|_| bad("source length overflow"))?;
    // Audio at another rate is converted to the composition's: from here on its length is the
    // converted one.
    let frames = if s.sample_rate == sr {
        frames
    } else {
        let channels = u16::try_from(s.channels).map_err(|_| bad("unsupported channels"))?;
        if SampleRate::new(s.sample_rate).is_err() || !crate::io::fits_whole(pcm.frames, channels, s.sample_rate, sr) {
            return Err(bad(format!("{} is {} Hz and can't be converted to the composition's {sr} Hz", s.name, s.sample_rate)));
        }
        Rational(frames, i64::from(s.sample_rate)).samples(sr).map_err(|e| bad(e.to_string()))?
    };
    let mut end = leaf.first.checked_add(*len).ok_or_else(|| bad("edit length overflow"))?;
    // The offset and the two timeline edges are rounded to samples separately. At a frame rate
    // whose frames are not whole samples (29.97 fps at 48 kHz) the window can then end a sample
    // past a source that the edit's exact end, rounded once, still fits.
    let exact_end = leaf.start.0.checked_add(exact_len.0).ok_or_else(|| bad("edit length overflow"))?;
    if end > frames && samples(Tick(exact_end), sr) <= frames {
        let over = end - frames;
        let back = over.min(leaf.first.max(0));
        leaf.first -= back;
        *len -= over - back;
        end = frames;
    }
    if *len <= 0 || leaf.first < 0 || end > frames {
        return Err(bad(format!("{} has an edit outside its source's audio", s.name)));
    }
    Ok(frames)
}

struct Builder<'a> {
    reader: &'a Preview,
    session: Session,
    sources: HashMap<usize, SourceId>,
    handles: Vec<HandleReport>,
    samples: u64,
    notes: Notes,
    track_notes: TrackNotes,
    /// The left channels of the stereo tracks to join, each with its right one after it.
    lefts: Vec<TrackId>,
}
impl Builder<'_> {
    fn track(&mut self, t: &CTrack, right: Option<&CTrack>, mix: Option<&TrackMix>) -> Result<()> {
        let (left, right) = check_channels(self.reader, self.session.sample_rate.hz(), t, right, mix)?;
        note_edits(&left, right.as_ref(), &mut self.notes);
        self.track_notes.add(&left.level);
        let id = self.channel(t, left)?;
        if let Some(right) = right {
            self.channel(t, right)?;
            self.lefts.push(id);
        }
        Ok(())
    }

    fn channel(&mut self, t: &CTrack, checked: CheckedTrack) -> Result<TrackId> {
        let mut clips = Vec::with_capacity(checked.edits.len());
        for edit in checked.edits {
            let id = self.source_for_edit(&edit)?;
            let mut clip = Clip::audio(ClipId(self.session.alloc()), &edit.clip.name, id, edit.leaf.first, edit.start, edit.len);
            edit.level.set(&mut clip);
            clip.fade_in = edit.fade_in;
            clip.fade_out = edit.fade_out;
            clips.push(clip);
        }
        let id = TrackId(self.session.alloc());
        let mut track =
            Track::new(id, track_name(t), TrackKind::Audio, checked.layout.unwrap_or(ChannelFormat::Mono), self.session.next_track_color());
        track.playlist_mut().ok_or_else(|| bad("missing playlist"))?.clips = clips;
        checked.level.set(&mut track);
        self.session.tracks.push(track);
        Ok(id)
    }

    /// Reports the edit's handles and returns its source, created on first use and counted once
    /// against the decoded import budget of the whole selection.
    fn source_for_edit(&mut self, edit: &Edit) -> Result<SourceId> {
        let end = edit.leaf.first + edit.len;
        self.handles.push(HandleReport { clip: edit.clip.name.clone(), before: edit.leaf.first, after: edit.frames - end });
        if let Some(&id) = self.sources.get(&edit.leaf.index) {
            return Ok(id);
        }
        let s = &self.reader.document().sources[edit.leaf.index];
        let frames = u64::try_from(edit.frames).map_err(|_| bad("source length overflow"))?;
        let channels = u16::try_from(s.channels).map_err(|_| bad("unsupported channels"))?;
        self.samples = frames
            .checked_mul(u64::from(channels))
            .and_then(|n| self.samples.checked_add(n))
            .filter(|n| *n <= crate::io::MAX_IMPORT_SAMPLES as u64)
            .ok_or_else(|| bad("selected full sources exceed the decoded import limit; select fewer tracks"))?;
        let id = SourceId(self.session.alloc());
        self.session.sources.push(Source {
            id,
            name: s.name.clone(),
            path: String::new(),
            channels,
            frames,
            sample_rate: self.session.sample_rate.hz(),
            format: FileFormat::Wav,
            media_identity: None,
            original_media_identity: None,
            reference: Default::default(),
            time_reference: 0,
            unsaved: true,
        });
        self.sources.insert(edit.leaf.index, id);
        Ok(id)
    }
}

/// Decodes one embedded source in bounded blocks.
fn decode(reader: &Preview, index: usize) -> Result<craft_audio::AudioBuffer> {
    let s = &reader.document().sources[index];
    let pcm = reader.pcm(index).ok_or_else(|| bad("missing PCM descriptor"))?;
    let frames = pcm.frames;
    let channels = u16::try_from(s.channels).map_err(|_| bad("unsupported channels"))?;
    let file_channels = u16::try_from(s.file_channels).map_err(|_| bad("unsupported file channels"))?;
    let mut buffer = craft_audio::AudioBuffer::new(s.sample_rate, channels, frames as usize);
    let mut done = 0;
    while done < frames {
        let count = (frames - done).min((64 * 1024 / u64::from(pcm.block_align)).max(1));
        let mut wav = craft_audio::pcm_wav_header((count * u64::from(pcm.block_align)) as u32, file_channels, s.sample_rate, s.bits);
        reader.copy_pcm(index, done, count, &mut wav).map_err(|e| bad(e.to_string()))?;
        if !wav.len().is_multiple_of(2) {
            wav.push(0);
        }
        let (_, chunk) = craft_audio::decode(&wav, Some("wav")).map_err(|e| bad(e.to_string()))?;
        for (i, dest) in buffer.channels.iter_mut().enumerate() {
            let input = s.channel.map_or(i, |c| c as usize);
            let values = chunk.channels.get(input).filter(|v| v.len() == count as usize).ok_or_else(|| bad("invalid PCM channel or frame count"))?;
            dest[done as usize..(done + count) as usize].copy_from_slice(values);
        }
        done += count;
    }
    Ok(buffer)
}
