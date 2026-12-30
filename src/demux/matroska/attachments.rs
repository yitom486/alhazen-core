//! Attachment discovery shares the cover-art pass. Only an explicit font
//! request may follow a secondary SeekHead or probe past the first cluster.

use super::{CoverPick, EbmlReader, FontAttachment, Header, Result, SeekTargets, demux, end_of, id, known};
use crate::demux::metadata::MAX_PICTURE;
use std::io;

const MAX_FONTS: usize = 128;
const MAX_BYTES: u64 = 24 << 20;
pub(super) const MAX_HEADERS: usize = 4096;

fn child(r: &mut EbmlReader, parent: u64, budget: &mut usize) -> Result<(Header, u64)> {
    *budget = budget
        .checked_sub(1)
        .ok_or_else(|| demux("too many attachment headers"))?;
    let h = r.read_child_header(parent)?;
    Ok((h, end_of(h, parent)?))
}

pub(super) fn seek_targets(r: &mut EbmlReader, h: Header, budget: &mut usize) -> Result<SeekTargets> {
    let mut found = SeekTargets::default();
    let end = end_of(h, u64::MAX)?;
    while r.position() < end {
        let (seek, stop) = child(r, end, budget)?;
        if seek.id != id::SEEK {
            r.skip(known(seek)?)?;
            continue;
        }
        let (mut target, mut pos) = (None, None);
        while r.position() < stop {
            let (c, _) = child(r, stop, budget)?;
            let size = known(c)?;
            match c.id {
                id::SEEK_ID if (1..=4).contains(&size) => target = Some(r.read_uint(size)? as u32),
                id::SEEK_POSITION if (1..=8).contains(&size) => pos = Some(r.read_uint(size)?),
                _ => r.skip(size)?,
            }
        }
        match target {
            Some(id::CUES) => found.cues = pos,
            Some(id::TAGS) => found.tags = pos,
            Some(id::ATTACHMENTS) => found.attachments = pos,
            Some(id::SEEK_HEAD) => found.secondary = pos,
            _ => {}
        }
    }
    Ok(found)
}

#[derive(Default)]
enum Discovery {
    #[default]
    Pending,
    Miss,
    Late(Header),
    Indexed,
}

#[derive(Default)]
pub(super) struct Catalog {
    pub secondary: Option<u64>,
    entries: Vec<FontAttachment>,
    offsets: Vec<u64>,
    untyped: Vec<usize>,
    discovery: Discovery,
}

fn local_end(r: &EbmlReader) -> Option<u64> {
    let src = r.source();
    if !r.is_seekable() || !src.is_local() || src.is_live() {
        return None;
    }
    src.byte_len()
}

fn font_hint(name: &str, mime: &str) -> bool {
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc" | "otc")
        || matches!(
            mime.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "application/x-font"
                | "font/ttc"
                | "font/ttf"
                | "font/otf"
                | "font/collection"
                | "font/sfnt"
                | "application/font-sfnt"
                | "application/vnd.ms-opentype"
                | "application/x-font-ttf"
                | "application/x-truetype-font"
                | "application/x-font-otf"
                | "application/x-font-ttc"
                | "application/x-font-truetype"
                | "application/x-font-opentype"
                | "application/x-opentype-font"
        )
}

impl Catalog {
    pub fn note(&mut self, h: Header) {
        if matches!(self.discovery, Discovery::Pending | Discovery::Miss) {
            self.discovery = Discovery::Late(h);
        }
    }

    pub fn parse(&mut self, r: &mut EbmlReader, h: Header, covers: Option<&mut CoverPick>) -> Result<()> {
        let end = end_of(h, u64::MAX)?;
        let local = local_end(r);
        if local.is_some() {
            r.with_sparse_reads(|r| self.directory(r, end, local, covers))
        } else {
            self.directory(r, end, local, covers)
        }
    }

    fn directory(
        &mut self,
        r: &mut EbmlReader,
        end: u64,
        local: Option<u64>,
        mut covers: Option<&mut CoverPick>,
    ) -> Result<()> {
        let mut budget = MAX_HEADERS;
        self.discovery = Discovery::Indexed;
        while r.position() < end {
            let (file, stop) = child(r, end, &mut budget)?;
            if file.id == id::ATTACHED_FILE {
                // A bad file must not hide valid neighbours. The parent
                // boundary is already known, so never scan a payload for IDs.
                if let Err(e) = self.file(r, stop, &mut budget, local, covers.as_deref_mut()) {
                    log::debug!("matroska: ignoring damaged attachment: {e}");
                }
            }
            r.seek_to(stop)?;
        }
        Ok(())
    }

    fn file(
        &mut self,
        r: &mut EbmlReader,
        end: u64,
        budget: &mut usize,
        local: Option<u64>,
        covers: Option<&mut CoverPick>,
    ) -> Result<()> {
        let (mut name, mut mime) = (String::new(), String::new());
        let (mut uid, mut body, mut image) = (None, None, None);
        while r.position() < end {
            let (c, _) = child(r, end, budget)?;
            let size = known(c)?;
            match c.id {
                id::FILE_NAME if size <= 1024 => name = r.read_string(size)?,
                id::FILE_MIME_TYPE if size <= 256 => mime = r.read_string(size)?,
                id::FILE_UID if (1..=8).contains(&size) => uid = Some(r.read_uint(size)?),
                id::FILE_DATA => {
                    if body.replace((c.data_start, size)).is_some() {
                        return Err(demux("duplicate FileData"));
                    }
                    if covers.is_some()
                        && size <= MAX_PICTURE as u64
                        && !font_hint(&name, &mime)
                        && (mime.starts_with("image/") || name.to_ascii_lowercase().starts_with("cover"))
                    {
                        image = Some(r.read_bytes(size)?);
                    } else {
                        r.skip(size)?;
                    }
                }
                _ => r.skip(size)?,
            }
        }
        if let (Some(covers), Some(data)) = (covers, image) {
            let lower = name.to_ascii_lowercase();
            covers.offer(lower.starts_with("cover.") || lower.starts_with("cover_"), &mime, &data);
        } else if let Some((offset, size)) = body
            && local.is_some_and(|limit| end <= limit)
            && self.entries.len() < MAX_FONTS
            && (12..=MAX_BYTES).contains(&size)
        {
            if !font_hint(&name, &mime) {
                // Matroska files sometimes use a generic MIME and omit the
                // extension. Defer even the signature check until first use.
                let kind = mime.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
                if !matches!(kind.as_str(), "" | "application/octet-stream" | "binary/octet-stream") {
                    return Ok(());
                }
                self.untyped.push(self.entries.len());
            }
            self.entries.push(FontAttachment { name, mime, size, uid });
            self.offsets.push(offset);
        }
        Ok(())
    }

    pub fn list(
        &mut self,
        r: &mut EbmlReader,
        base: u64,
        start: u64,
        segment_end: Option<u64>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<&[FontAttachment]> {
        let Some(len) = local_end(r) else { return Ok(&[]) };
        if matches!(self.discovery, Discovery::Pending | Discovery::Late(_)) {
            let end = segment_end.unwrap_or(len).min(len);
            r.probe_at(|r| {
                let header = match self.discovery {
                    Discovery::Late(h) => Some(h),
                    _ => locate(r, base, start, end, self.secondary, cancelled)?,
                };
                check(cancelled)?;
                if let Some(h) = header
                    && end_of(h, end).is_ok()
                {
                    r.seek_to(h.data_start)?;
                    if let Err(e) = self.parse(r, h, None) {
                        log::warn!("matroska: ignoring damaged attachment directory: {e}");
                    }
                } else {
                    self.discovery = Discovery::Miss;
                }
                Ok::<_, crate::Error>(())
            })??;
        }
        if !self.untyped.is_empty() {
            // Descending removals preserve order and the remaining indices.
            r.probe_at(|r| {
                while let Some(&index) = self.untyped.last() {
                    check(cancelled)?;
                    r.seek_to(self.offsets[index])?;
                    let mut header = [0; 12];
                    r.read_into(&mut header)?;
                    if !valid_header(&header, self.entries[index].size as usize) {
                        self.entries.remove(index);
                        self.offsets.remove(index);
                    }
                    self.untyped.pop();
                }
                Ok::<_, crate::Error>(())
            })??;
        }
        Ok(&self.entries)
    }

    pub fn read(
        &self,
        r: &mut EbmlReader,
        index: usize,
        max_bytes: usize,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Vec<u8>>> {
        let Some(font) = self.entries.get(index) else {
            return Ok(None);
        };
        let start = self.offsets[index];
        if font.size > max_bytes as u64 || local_end(r).is_none_or(|n| start + font.size > n) {
            return Ok(None);
        }
        r.probe_at(|r| {
            check(cancelled)?;
            r.seek_to(start)?;
            let mut header = [0; 12];
            r.read_into(&mut header)?;
            let len = font.size as usize;
            if !valid_header(&header, len) {
                return Ok(None);
            }
            check(cancelled)?;
            let mut data = vec![0; len];
            data[..12].copy_from_slice(&header);
            for chunk in data[12..].chunks_mut(64 * 1024) {
                check(cancelled)?;
                r.read_into(chunk)?;
            }
            check(cancelled)?;
            if &header[..4] == b"ttcf" {
                let count = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
                for bytes in data[12..12 + count * 4].as_chunks::<4>().0 {
                    let at = u32::from_be_bytes(*bytes) as usize;
                    if at < 12 + 4 * count
                        || at > len - 12
                        || &data[at..at + 4] == b"ttcf"
                        || !valid_header(&data[at..at + 12], len - at)
                    {
                        return Ok(None);
                    }
                }
            }
            Ok(Some(data))
        })?
    }
}

pub(super) fn check(cancelled: &mut dyn FnMut() -> bool) -> Result<()> {
    if cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    Ok(())
}

fn valid_header(bytes: &[u8], len: usize) -> bool {
    match &bytes[..4] {
        b"ttcf" => {
            let count = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
            matches!(&bytes[4..8], b"\0\x01\0\0" | b"\0\x02\0\0") && (1..=64).contains(&count) && 12 + 4 * count <= len
        }
        b"\0\x01\0\0" | b"OTTO" | b"true" => {
            let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
            count != 0 && 12 + 16 * count <= len
        }
        _ => false,
    }
}

// Never follow offsets outside this Segment. A bad, cyclic or absent index
// falls back to a short level-one walk, skipping only known-size elements.
fn locate(
    r: &mut EbmlReader,
    base: u64,
    start: u64,
    end: u64,
    mut next: Option<u64>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<Header>> {
    let mut budget = MAX_HEADERS;
    let mut seen = Vec::new();
    for _ in 0..4 {
        let Some(pos) = next.and_then(|n| base.checked_add(n)).filter(|&p| p < end) else {
            break;
        };
        if seen.contains(&pos) {
            break;
        }
        seen.push(pos);
        check(cancelled)?;
        r.seek_to(pos)?;
        let Ok((head, _)) = child(r, end, &mut budget) else {
            break;
        };
        if head.id != id::SEEK_HEAD {
            break;
        }
        let Ok(targets) = seek_targets(r, head, &mut budget) else {
            break;
        };
        if let Some(pos) = targets
            .attachments
            .and_then(|n| base.checked_add(n))
            .filter(|&p| p < end)
        {
            check(cancelled)?;
            r.seek_to(pos)?;
            if let Ok((h, _)) = child(r, end, &mut budget)
                && h.id == id::ATTACHMENTS
            {
                return Ok(Some(h));
            }
        }
        next = targets.secondary;
    }
    let mut pos = start;
    for _ in 0..64 {
        if pos >= end {
            break;
        }
        check(cancelled)?;
        r.seek_to(pos)?;
        let Ok((h, stop)) = child(r, end, &mut budget) else {
            break;
        };
        if h.id == id::ATTACHMENTS {
            return Ok(Some(h));
        }
        pos = stop;
    }
    Ok(None)
}
