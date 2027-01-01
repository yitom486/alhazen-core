//! Run on a worker with its own file handle. Arguments: FILE POSITION_MS [TRACK_ID ...].
//! A UI should tag both previews and complete tracks with its request generation,
//! ignore stale messages on receipt, and replace all preview data at completion.
use std::time::Duration;

use dawnsight_engine::{
    Error, Result,
    demux::{Demuxer, MatroskaDemuxer},
    source::FileSource,
    subtitle::{EmbeddedSubtitleTrack, ScanProgress, SubtitleCue, SubtitleScan},
};

fn load(
    path: &str,
    position: Duration,
    requested: &[u32],
    cancelled: impl Fn() -> bool,
    mut preview: impl FnMut(u32, &[SubtitleCue]),
) -> Result<Option<Vec<EmbeddedSubtitleTrack>>> {
    if cancelled() {
        return Ok(None);
    }
    let mut reader = MatroskaDemuxer::open_for_subtitles(Box::new(FileSource::open(path)?))?;
    let mut ids = Vec::new();
    for info in reader.subtitle_tracks().iter().filter(|t| t.is_text()) {
        if requested.is_empty() || requested.contains(&info.id) {
            ids.push(info.id);
        }
    }
    if ids.is_empty() || !requested.iter().all(|id| ids.contains(id)) {
        return Err(Error::Demux("requested text track unavailable".into()));
    }
    // Keep latency-sensitive work small, then fill all selected tracks in one pass.
    let window = position..position.saturating_add(Duration::from_secs(5));
    let mut pending = Vec::new();
    for &id in &ids {
        let Some(cues) = reader.preview_subtitles(id, window.clone(), &cancelled)? else {
            return Ok(None);
        };
        if cancelled() {
            return Ok(None);
        }
        if cues.iter().any(|c| c.start <= position && position < c.end) {
            preview(id, &cues);
        } else {
            pending.push(id);
        }
    }
    let mut scan = SubtitleScan::new(&mut reader, |s| ids.contains(&s.id))?;
    loop {
        let status = scan.advance_for(4096, Duration::from_millis(4), &cancelled)?;
        if status == ScanProgress::Cancelled {
            return Ok(None);
        }
        for &id in &pending {
            let batch: Vec<_> = scan
                .new_cues(id)
                .filter(|c| c.start < window.end && c.end > window.start)
                .cloned()
                .collect();
            if cancelled() {
                return Ok(None);
            }
            if !batch.is_empty() {
                preview(id, &batch);
            }
        }
        if status == ScanProgress::Complete {
            break;
        }
    }
    if cancelled() {
        return Ok(None);
    }
    let tracks = scan.finish()?;
    Ok((!cancelled()).then_some(tracks))
}

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("expected FILE POSITION_MS [TRACK_ID ...]")?;
    let ms = args.next().ok_or("missing POSITION_MS")?.parse()?;
    let ids = args
        .map(|s| s.parse::<u32>())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if let Some(tracks) = load(
        &path,
        Duration::from_millis(ms),
        &ids,
        || false,
        |id, cues| {
            println!("preview track {id}, {} cues", cues.len());
        },
    )? {
        for t in tracks {
            println!("complete track {}, {} cues", t.info.id, t.track.cues().len());
        }
    }
    Ok(())
}
