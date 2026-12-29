//! Optional, bounded probes for dedicated local subtitle readers. No mutation
//! of the playback packet queue, keyframe gate, clock or extraction builders.
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use super::{
    EbmlReader, Header, MatroskaDemuxer, Packet, Result, SubtitleCodec, SubtitleTrackInfo, TimedPacket, demux, id,
    known, slice_vint,
};
use crate::subtitle::{SubtitleCue, decode_packet};
use std::time::Duration;

const MAX_HINTS: usize = 65_536;
const MAX_TARGETS: usize = 64;
const MAX_HEADERS: usize = 4096;
const MAX_NAV_HEADERS: usize = 32_768;
const MAX_ANCHORS: usize = 65_536;
const MAX_CLUSTERS: usize = 24;
const MAX_TEXT_BYTES: u64 = 1024 * 1024;
const MAX_BLOCK_BYTES: u64 = 256 * 1024;

pub(super) fn end_of(h: Header, parent: u64) -> Result<u64> {
    h.data_start
        .checked_add(known(h)?)
        .filter(|&v| v <= parent)
        .ok_or_else(|| demux("element outside parent"))
}

#[derive(Clone, Copy)]
struct Hint {
    track: u32,
    time: u64,
    cluster: u64,
    relative: Option<u64>,
    end: u64,
    max_end: u64,
}

#[derive(Default)]
pub(super) struct PreviewIndex {
    hints: Vec<Hint>,
    // Ordered (ticks, absolute position) from the Segment's structural chain only.
    // Never feed subtitle hints or unverified byte patterns to the video seeker.
    anchors: Vec<(u64, u64)>,
}

impl PreviewIndex {
    pub(super) fn remaining(&self) -> usize {
        MAX_HINTS.saturating_sub(self.hints.len())
    }

    pub(super) fn add(&mut self, track: u32, time: u64, cluster: u64, relative: Option<u64>, duration: Option<u64>) {
        // An omitted CueDuration does not prove that the block expired.
        let end = duration.and_then(|v| time.checked_add(v)).unwrap_or(u64::MAX);
        self.hints.push(Hint {
            track,
            time,
            cluster,
            relative,
            end,
            max_end: 0,
        });
    }

    pub(super) fn prepare(&mut self, tracks: &[SubtitleTrackInfo]) {
        // Front-loaded Cues can precede Tracks. Filter again once all IDs are known.
        let text: HashSet<_> = tracks.iter().filter(|v| v.is_text()).map(|v| v.id).collect();
        self.hints.retain(|h| text.contains(&h.track));
        self.hints
            .sort_unstable_by_key(|h| (h.track, h.time, h.cluster, h.relative, h.end));
        self.hints
            .dedup_by_key(|h| (h.track, h.time, h.cluster, h.relative, h.end));
        let mut last = None;
        let mut max_end = 0;
        for h in &mut self.hints {
            if last != Some(h.track) {
                last = Some(h.track);
                max_end = 0;
            }
            max_end = max_end.max(h.end);
            h.max_end = max_end;
        }
    }

    fn plan(&self, id: u32, ticks: Range<u64>) -> BTreeMap<u64, Vec<Hint>> {
        let lo = self
            .hints
            .partition_point(|h| h.track < id || (h.track == id && h.max_end <= ticks.start));
        let hi = self.hints.partition_point(|h| (h.track, h.time) < (id, ticks.end));
        let mut groups = BTreeMap::new();
        if lo >= hi {
            return groups;
        }
        let items = &self.hints[lo..hi];
        let now = items.partition_point(|h| h.time <= ticks.start);
        // Prefer overlaps to future lines. Do not impose a time-based lookback:
        // an old sign may outlast thousands of intervening dialogue lines.
        let candidates = items[..now]
            .iter()
            .rev()
            .filter(|h| h.end > ticks.start)
            .chain(&items[now..]);
        for &h in candidates.take(MAX_TARGETS) {
            groups.entry(h.cluster).or_insert_with(Vec::new).push(h);
        }
        groups
    }
}

impl MatroskaDemuxer {
    /// Whether the dedicated reader has a container hint at or before this position.
    /// A hint is a scheduling input only. It guarantees neither a usable offset
    /// nor a subtitle at the requested time. Does not perform I/O.
    pub fn has_subtitle_seek_hint(&self, track_id: u32, at: Duration) -> bool {
        let Some(index) = self.preview.as_ref() else {
            return false;
        };
        if self.scale_ns == 0 {
            return false;
        }
        let ticks = u64::try_from(at.as_nanos() / u128::from(self.scale_ns)).unwrap_or(u64::MAX);
        let n = index.hints.partition_point(|h| (h.track, h.time) <= (track_id, ticks));
        self.cues.first().is_some_and(|&(time, _)| time <= ticks)
            || index.hints[..n].last().is_some_and(|h| h.track == track_id)
    }

    /// A cooperative deadline for interactive use. On an unindexed long seek,
    /// abandon a slow group of Cluster reads before spending the entire foreground budget
    /// on random I/O. Completed anchors remain available to subsequent requests.
    /// `None` means stopped (deadline, slow navigation or caller cancellation).
    /// The caller can distinguish cancellation using its own request generation.
    /// One blocking source operation or scheduling delay can exceed the budget.
    pub fn preview_subtitles_for(
        &mut self,
        track_id: u32,
        window: Range<Duration>,
        budget: Duration,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<Vec<SubtitleCue>>> {
        let start = std::time::Instant::now();
        self.preview_impl(track_id, window, true, || cancelled() || start.elapsed() >= budget)
    }

    /// Probe a small half-open playback window on an [`Self::open_for_subtitles`] reader.
    ///
    /// `Ok(None)` means cancelled. `Ok(Some(cues))` contains **provisional** text
    /// in display order, possibly empty or incomplete. Missing, damaged, partial or
    /// oversized indexes cannot establish absence. Never cache this as a whole track.
    /// Follow with [`crate::subtitle::SubtitleScan`] on the same reader and replace
    /// the preview on completion. No packets are consumed, including on cancellation.
    /// Discard the reader on a cursor restoration error. A blocking read cannot be interrupted.
    pub fn preview_subtitles(
        &mut self,
        track_id: u32,
        window: Range<Duration>,
        cancelled: impl FnMut() -> bool,
    ) -> Result<Option<Vec<SubtitleCue>>> {
        self.preview_impl(track_id, window, false, cancelled)
    }

    fn preview_impl(
        &mut self,
        track_id: u32,
        window: Range<Duration>,
        interactive: bool,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<Vec<SubtitleCue>>> {
        if cancelled() {
            return Ok(None);
        }
        let empty = || Ok(Some(Vec::new()));
        if self.preview.is_none() {
            return empty();
        }
        if window.is_empty() || self.scale_ns == 0 {
            return empty();
        }
        let Some(i) = self.streams.iter().position(|s| s.id == track_id) else {
            return empty();
        };
        let Some(info) = SubtitleTrackInfo::for_stream_index(self, i)?.filter(|v| v.is_text()) else {
            return empty();
        };
        let codec = info.codec.clone();
        let Some(len) = self.r.source().byte_len() else {
            return empty();
        };
        let limit = self.segment_end.unwrap_or(len).min(len);
        let scale = u128::from(self.scale_ns);
        let Ok(start) = u64::try_from(window.start.as_nanos() / scale) else {
            return empty();
        };
        let end = u64::try_from(window.end.as_nanos().div_ceil(scale)).unwrap_or(u64::MAX);
        let Some(index) = &mut self.preview else { return empty() };
        let plan = index.plan(track_id, start..end);
        let n = self.cues.partition_point(|&(time, _)| time <= start);
        let video = self.cues[..n]
            .iter()
            .rev()
            .take(16)
            .filter_map(|&(_, p)| (self.first_cluster..limit).contains(&p).then_some(p))
            .take(3)
            .min();
        let mut probe = Probe {
            id: track_id,
            codec,
            scale: self.scale_ns,
            window,
            default: self.default_durations.get(&track_id).copied(),
            remaining: MAX_HEADERS,
            nav: MAX_NAV_HEADERS,
            interactive,
            bytes: MAX_TEXT_BYTES,
            stop: &mut cancelled,
            seen: HashSet::new(),
            out: Vec::new(),
            cancelled: false,
        };
        let first = self.first_cluster;
        self.r.probe_at(|r| {
            for (cluster, hints) in plan {
                if probe.stopped() {
                    break;
                }
                if cluster < first || cluster >= limit {
                    continue;
                }
                // An individual bad hint cannot prevent sequential extraction.
                if let Err(e) = probe.cluster(r, cluster, limit, &hints) {
                    log::debug!("matroska: preview skipped cluster {cluster}: {e}");
                }
            }
            if probe.out.is_empty() && !probe.stopped() {
                // Only walk Cluster headers until close to the window. If a video
                // offset is broken, retry from an independently verified anchor.
                let located = video
                    .filter(|&p| p > first)
                    .is_some_and(|p| probe.nearby(r, p, limit, start..end, None).is_ok());
                if !located && probe.out.is_empty() && !probe.stopped() {
                    let n = index.anchors.partition_point(|&(t, _)| t <= start);
                    let p = if n > 3 { index.anchors[n - 3].1 } else { first };
                    let _ = probe.nearby(r, p, limit, start..end, Some(&mut index.anchors));
                }
            }
        })?;
        if probe.cancelled || (probe.stop)() {
            return Ok(None);
        }
        probe.out.sort_by_key(|(pos, c)| (c.start, *pos));
        Ok(Some(probe.out.into_iter().map(|(_, c)| c).collect()))
    }
}

struct Probe<'a> {
    id: u32,
    codec: SubtitleCodec,
    scale: u64,
    window: Range<Duration>,
    default: Option<Duration>,
    remaining: usize,
    nav: usize,
    interactive: bool,
    bytes: u64,
    stop: &'a mut dyn FnMut() -> bool,
    seen: HashSet<u64>,
    out: Vec<(u64, SubtitleCue)>,
    cancelled: bool,
}

impl Probe<'_> {
    fn stopped(&mut self) -> bool {
        self.cancelled |= (self.stop)();
        self.cancelled || self.remaining == 0 || self.bytes == 0
    }

    fn header(&mut self, r: &mut EbmlReader, end: u64) -> Result<(Header, u64)> {
        if self.stopped() || r.position() >= end {
            return Err(demux("preview stopped"));
        }
        self.remaining -= 1;
        let h = r.read_header()?.ok_or_else(|| demux("preview EOF"))?;
        Ok((h, end_of(h, end)?))
    }

    fn nav_header(&mut self, r: &mut EbmlReader, limit: u64) -> Result<(Header, u64)> {
        if self.nav == 0 || self.stopped() || r.position() >= limit {
            return Err(demux("navigation stopped"));
        }
        self.nav -= 1;
        let h = r.read_header()?.ok_or_else(|| demux("navigation EOF"))?;
        Ok((h, end_of(h, limit)?))
    }

    // No Duration and no constant-bitrate assumption. Traverse known sizes instead
    // of searching inside audio/video payloads for something resembling a Cluster.
    fn nearby(
        &mut self,
        r: &mut EbmlReader,
        mut pos: u64,
        limit: u64,
        ticks: Range<u64>,
        mut cache: Option<&mut Vec<(u64, u64)>>,
    ) -> Result<()> {
        let mut sample = std::time::Instant::now();
        let mut crossed = 0usize;
        let mut recent = std::collections::VecDeque::with_capacity(3);
        let mut after = Vec::new();
        let mut last = None;
        while pos < limit && self.nav != 0 && !self.stopped() {
            r.seek_to(pos)?;
            let (h, end) = self.nav_header(r, limit)?;
            let here = pos;
            pos = end;
            if h.id != id::CLUSTER {
                if cache.is_none() && last.is_none() {
                    return Err(demux("invalid video anchor"));
                }
                continue;
            }
            let ts = loop {
                let (child, next) = self.nav_header(r, end)?;
                match child.id {
                    id::TIMESTAMP => break r.read_uint(known(child)?)?,
                    id::SIMPLE_BLOCK | id::BLOCK_GROUP => return Err(demux("missing Cluster timestamp")),
                    _ => r.skip(next - r.position())?,
                }
            };
            if last.is_some_and(|prev| ts < prev) {
                break;
            }
            last = Some(ts);
            if let Some(entries) = cache.as_deref_mut()
                && entries.len() < MAX_ANCHORS
                && entries.last().is_none_or(|&(t, p)| t <= ts && p < here)
            {
                entries.push((ts, here));
            }
            // The first few MiB may already be resident because the OS read
            // ahead at open. Monitor successive groups, not callback counts.
            // Only abandon long structural walks, not the last few seconds.
            if self.interactive && cache.is_some() {
                crossed += 1;
                if crossed.is_multiple_of(16)
                    && ticks.start.saturating_sub(ts).saturating_mul(self.scale) > 30_000_000_000
                    && sample.elapsed() >= Duration::from_millis(2)
                {
                    self.cancelled = true;
                    break;
                }
                if crossed.is_multiple_of(128) {
                    sample = std::time::Instant::now();
                }
            }
            if ts <= ticks.start {
                if recent.len() == 3 {
                    recent.pop_front();
                }
                recent.push_back(here);
            } else {
                // Include the next Cluster for negative relative timestamps.
                after.push(here);
                if ts >= ticks.end || after.len() + recent.len() >= MAX_CLUSTERS {
                    break;
                }
            }
        }
        // Start at the target, then bounded lookback and forward fill. A malformed
        // or over-budget neighbourhood never proves absence of a subtitle.
        for p in recent.into_iter().rev().chain(after) {
            if self.stopped() {
                break;
            }
            if let Err(e) = self.cluster(r, p, limit, &[]) {
                log::debug!("matroska: preview skipped neighbour {p}: {e}");
            }
        }
        Ok(())
    }

    fn cluster(&mut self, r: &mut EbmlReader, pos: u64, limit: u64, hints: &[Hint]) -> Result<()> {
        r.seek_to(pos)?;
        let (cluster, end) = self.header(r, limit)?;
        if cluster.id != id::CLUSTER {
            return Ok(());
        }
        let ts = loop {
            let (h, next) = self.header(r, end)?;
            match h.id {
                id::TIMESTAMP => break r.read_uint(known(h)?)?,
                id::SIMPLE_BLOCK | id::BLOCK_GROUP => return Ok(()),
                _ => r.skip(next - r.position())?,
            }
        };
        let blocks = r.position();
        let mut walk = hints.is_empty();
        for h in hints {
            if self.stopped() {
                return Ok(());
            }
            let Some(offset) = h
                .relative
                .and_then(|off| cluster.data_start.checked_add(off))
                .filter(|v| (blocks..end).contains(v))
            else {
                walk = true;
                continue;
            };
            if self.seen.contains(&offset) {
                continue;
            }
            r.seek_to(offset)?;
            match self.block(r, ts, end, Some(h.time)) {
                Ok(true) => {}
                Ok(false) | Err(_) => walk = true,
            }
        }
        if walk && !self.stopped() {
            r.seek_to(blocks)?;
            while r.position() < end && !self.stopped() {
                self.block(r, ts, end, None)?;
            }
        }
        Ok(())
    }

    fn block(&mut self, r: &mut EbmlReader, ts: u64, limit: u64, expected: Option<u64>) -> Result<bool> {
        let pos = r.position();
        let (h, end) = self.header(r, limit)?;
        let mut duration = self.default;
        let mut payload = None;
        match h.id {
            id::SIMPLE_BLOCK => payload = self.payload(r, known(h)?)?,
            id::BLOCK_GROUP => {
                while r.position() < end {
                    let (child, next) = self.header(r, end)?;
                    match child.id {
                        id::BLOCK => payload = self.payload(r, known(child)?)?,
                        id::BLOCK_DURATION => {
                            duration = Some(Duration::from_nanos(
                                r.read_uint(known(child)?)?.saturating_mul(self.scale),
                            ));
                        }
                        _ => r.skip(next - r.position())?,
                    }
                }
            }
            _ => r.skip(end - r.position())?,
        }
        let Some((rel, data)) = payload else { return Ok(false) };
        let ticks = ts.saturating_add_signed(i64::from(rel));
        if expected.is_some_and(|v| v != ticks) {
            return Ok(false);
        }
        let pts = Duration::from_nanos(ticks.saturating_mul(self.scale));
        let Some(span) = duration.filter(|v| !v.is_zero()) else {
            return Ok(true);
        };
        if pts >= self.window.end || pts.saturating_add(span) <= self.window.start || !self.seen.insert(pos) {
            return Ok(true);
        }
        let packet = Packet {
            stream: self.id,
            pts,
            keyframe: true,
            data,
            generation: 0,
        };
        let sample = TimedPacket { packet, duration };
        self.out
            .extend(decode_packet(&self.codec, &sample).into_iter().map(|cue| (pos, cue)));
        Ok(true)
    }

    fn payload(&mut self, r: &mut EbmlReader, size: u64) -> Result<Option<(i16, Vec<u8>)>> {
        if size > self.bytes.min(MAX_BLOCK_BYTES) || size < 4 {
            r.skip(size)?;
            return Ok(None);
        }
        // A multi-byte track VINT can straddle a sparse buffer refill.
        let prefix = r.peek(size)?;
        let split = prefix.len() < size.min(8) as usize && slice_vint(prefix).is_none();
        if split {
            let pos = r.position();
            let prefix = r.read_bytes(size.min(8))?;
            if !matches!(slice_vint(&prefix), Some((id, _)) if id == u64::from(self.id)) {
                r.skip(size - prefix.len() as u64)?;
                return Ok(None);
            }
            r.seek_to(pos)?;
        } else if !matches!(slice_vint(prefix), Some((id, _)) if id == u64::from(self.id)) {
            r.skip(size)?;
            return Ok(None);
        }
        self.bytes -= size;
        let mut data = r.read_bytes(size)?;
        let Some((_, n)) = slice_vint(&data) else {
            return Ok(None);
        };
        // Lacing and inferred end times are left to the authoritative scan.
        if data.len() < n + 3 || data[n + 2] & 6 != 0 {
            return Ok(None);
        }
        let rel = i16::from_be_bytes([data[n], data[n + 1]]);
        data.drain(..n + 3);
        Ok(Some((rel, data)))
    }
}
