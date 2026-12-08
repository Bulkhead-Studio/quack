// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Bounded local Ogg/Opus pinned audio cache (`music-pinned/`) with pure-Rust WebM/Opus ->
//! Ogg/Opus remuxing, strict `O_NOFOLLOW`/canonical-root/SHA-256 verification, LRU eviction,
//! and SSRF-guarded non-redirecting URL downloads.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backup::{read_private_regular_file, write_file_atomic_durable};
use crate::policy::sanitize_text;
use crate::security::{
    SsrfPolicy, constant_time_eq_str, is_blocked_ip, sha256_hex, validate_ssrf_url,
};
use crate::voice::ensure_rustls_crypto_provider;

pub const PINNED_MUSIC_DIR: &str = "music-pinned";
pub const MAX_PINNED_CACHE_BYTES: u64 = 80 * 1024 * 1024;
pub const MAX_PINNED_FILE_BYTES: u64 = 25 * 1024 * 1024;
const PINNED_MANIFEST_FILE: &str = "manifest.json";
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const PINNED_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const OGG_SERIAL_QUACK: u32 = 0x5155_4143; // "QUAC"

static NEXT_TEMP_DIR_ID: AtomicU64 = AtomicU64::new(1);

fn now_unix_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

/// Validate a pinned track ID (`1..=64` ASCII `[A-Za-z0-9_-]`, zero path separators or dots).
pub fn validate_pinned_id(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty() || clean.len() > 64 {
        return Err("pinned audio id must be 1..=64 characters".into());
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("pinned audio id must contain only ASCII [A-Za-z0-9_-]".into());
    }
    Ok(clean.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMusicEntry {
    pub id: String,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    pub size_bytes: u64,
    pub sha256: String,
    pub pinned_at_epoch: i64,
    pub filename: String,
}

// ---------------------------------------------------------------------------
// Ogg/Opus validation & pure-Rust WebM/Opus -> Ogg/Opus remuxer
// ---------------------------------------------------------------------------

/// Standard Ogg CRC-32 (polynomial `0x04C11DB7`, MSB-first, unreflected, init 0, no final XOR).
const OGG_CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub(crate) fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &byte in data {
        let idx = ((crc >> 24) ^ u32::from(byte)) as usize;
        crc = (crc << 8) ^ OGG_CRC32_TABLE[idx];
    }
    crc
}

fn verify_ogg_page_crc(page: &[u8]) -> bool {
    if page.len() < 27 {
        return false;
    }
    let stored = u32::from_le_bytes([page[22], page[23], page[24], page[25]]);
    let mut copy = page.to_vec();
    copy[22] = 0;
    copy[23] = 0;
    copy[24] = 0;
    copy[25] = 0;
    ogg_crc32(&copy) == stored
}

fn validate_ogg_opus_passthrough(raw: &[u8]) -> Result<(), String> {
    if raw.len() < 28 || &raw[0..4] != b"OggS" {
        return Err("invalid OggS header".into());
    }
    let mut offset = 0usize;
    let mut page_index = 0usize;
    while offset < raw.len() {
        if offset + 27 > raw.len() {
            return Err("truncated Ogg page header".into());
        }
        if &raw[offset..offset + 4] != b"OggS" {
            return Err("corrupt Ogg page capture pattern".into());
        }
        if raw[offset + 4] != 0 {
            return Err(format!("unsupported Ogg version {}", raw[offset + 4]));
        }
        let header_type = raw[offset + 5];
        let seg_count = raw[offset + 26] as usize;
        let seg_end = offset + 27 + seg_count;
        if seg_count == 0 || seg_end > raw.len() {
            return Err("truncated Ogg segment table".into());
        }
        let body_len: usize = raw[offset + 27..seg_end]
            .iter()
            .map(|&b| b as usize)
            .sum();
        let page_end = seg_end
            .checked_add(body_len)
            .ok_or_else(|| "Ogg page length overflow".to_string())?;
        if page_end > raw.len() {
            return Err("truncated Ogg page body".into());
        }
        let page = &raw[offset..page_end];
        if !verify_ogg_page_crc(page) {
            return Err("Ogg page CRC-32 mismatch".into());
        }
        if page_index == 0 {
            if (header_type & 0x02) == 0 {
                return Err("first Ogg page missing BOS flag".into());
            }
            let body = &raw[seg_end..page_end];
            if body.len() < 19 || &body[0..8] != b"OpusHead" {
                return Err("Ogg stream is not Opus (missing OpusHead)".into());
            }
        }
        offset = page_end;
        page_index += 1;
    }
    if page_index == 0 {
        return Err("empty Ogg stream".into());
    }
    Ok(())
}

/// Ensure raw bytes represent a valid Ogg/Opus container:
/// - Ogg/Opus (`OggS`) inputs are validated and returned unchanged.
/// - WebM/Matroska (`0x1A 0x45 0xDF 0xA3`) inputs with an `A_OPUS` track are remuxed in pure
///   Rust into spec-compliant Ogg/Opus pages (`OpusHead` BOS, `OpusTags`, audio pages with valid
///   granule positions and Ogg CRC-32 `0x04C11DB7`, EOS).
/// - All other containers are rejected.
pub fn ensure_ogg_opus_bytes(raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.len() as u64 > MAX_PINNED_FILE_BYTES {
        return Err(format!(
            "pinned audio exceeds {MAX_PINNED_FILE_BYTES} byte limit"
        ));
    }
    if raw.starts_with(b"OggS") {
        validate_ogg_opus_passthrough(raw)?;
        return Ok(raw.to_vec());
    }
    if raw.len() >= 4 && raw[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        let remuxed = remux_webm_opus_to_ogg(raw)?;
        if remuxed.len() as u64 > MAX_PINNED_FILE_BYTES {
            return Err(format!(
                "remuxed Ogg/Opus exceeds {MAX_PINNED_FILE_BYTES} byte limit"
            ));
        }
        return Ok(remuxed);
    }
    Err("unsupported pinned audio container; expected Ogg/Opus or WebM/Opus".into())
}

// --- Minimal EBML/WebM parser for Opus tracks ---

const EBML_ID_HEADER: u32 = 0x1A45_DFA3;
const EBML_ID_SEGMENT: u32 = 0x1853_8067;
const EBML_ID_TRACKS: u32 = 0x1654_AE6B;
const EBML_ID_TRACK_ENTRY: u32 = 0xAE;
const EBML_ID_TRACK_NUMBER: u32 = 0xD7;
const EBML_ID_CODEC_ID: u32 = 0x86;
const EBML_ID_CODEC_PRIVATE: u32 = 0x63A2;
const EBML_ID_CODEC_DELAY: u32 = 0x56AA;
const EBML_ID_AUDIO: u32 = 0xE1;
const EBML_ID_CHANNELS: u32 = 0x9F;
const EBML_ID_CLUSTER: u32 = 0x1F43_B675;
const EBML_ID_SIMPLE_BLOCK: u32 = 0xA3;
const EBML_ID_BLOCK_GROUP: u32 = 0xA0;
const EBML_ID_BLOCK: u32 = 0xA1;

fn is_segment_level_id(id: u32) -> bool {
    matches!(
        id,
        0x114D_9B74 // SeekHead
            | 0x1549_A966 // Info
            | 0x1654_AE6B // Tracks
            | 0x1F43_B675 // Cluster
            | 0x1C53_BB6B // Cues
            | 0x1941_A469 // Attachments
            | 0x1043_A770 // Chapters
            | 0x1254_C367 // Tags
    )
}

fn read_ebml_id(buf: &[u8], pos: usize) -> Result<(u32, usize), String> {
    let first = *buf.get(pos).ok_or_else(|| "truncated EBML element ID".to_string())?;
    if first == 0 {
        return Err("invalid EBML element ID".into());
    }
    let z = first.leading_zeros() as usize;
    if z > 3 {
        return Err("EBML element ID exceeds 4 bytes".into());
    }
    let len = z + 1;
    if pos + len > buf.len() {
        return Err("truncated EBML element ID".into());
    }
    let mut id = 0u32;
    for &b in &buf[pos..pos + len] {
        id = (id << 8) | u32::from(b);
    }
    Ok((id, pos + len))
}

fn read_ebml_vint_size(buf: &[u8], pos: usize) -> Result<(Option<u64>, usize), String> {
    let first = *buf.get(pos).ok_or_else(|| "truncated EBML size".to_string())?;
    if first == 0 {
        return Err("invalid EBML VINT size".into());
    }
    let z = first.leading_zeros() as usize;
    if z > 7 {
        return Err("EBML VINT exceeds 8 bytes".into());
    }
    let len = z + 1;
    if pos + len > buf.len() {
        return Err("truncated EBML size".into());
    }
    let mask = if z == 7 { 0u8 } else { (1u8 << (7 - z)) - 1 };
    let mut val = u64::from(first & mask);
    for &b in &buf[pos + 1..pos + len] {
        val = (val << 8) | u64::from(b);
    }
    let unknown_sentinel = (1u64 << (7 * len)) - 1;
    if val == unknown_sentinel {
        Ok((None, pos + len))
    } else {
        Ok((Some(val), pos + len))
    }
}

fn read_ebml_uint(slice: &[u8]) -> Result<u64, String> {
    if slice.len() > 8 {
        return Err("EBML unsigned integer exceeds 8 bytes".into());
    }
    let mut val = 0u64;
    for &b in slice {
        val = (val << 8) | u64::from(b);
    }
    Ok(val)
}

fn synthesize_opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(channels.clamp(1, 2));
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&48_000u32.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    head.push(0); // channel mapping family 0
    head
}

struct ParsedOpusTrack {
    track_number: u64,
    opus_head: Vec<u8>,
}

fn parse_tracks_element(buf: &[u8]) -> Result<Option<ParsedOpusTrack>, String> {
    let mut pos = 0usize;
    while pos < buf.len() {
        let (id, after_id) = read_ebml_id(buf, pos)?;
        let (size_opt, data_start) = read_ebml_vint_size(buf, after_id)?;
        let size = size_opt.ok_or_else(|| "unknown size inside Tracks".to_string())? as usize;
        let data_end = data_start
            .checked_add(size)
            .filter(|&e| e <= buf.len())
            .ok_or_else(|| "truncated Tracks child".to_string())?;
        if id == EBML_ID_TRACK_ENTRY
            && let Some(track) = parse_track_entry(&buf[data_start..data_end])?
        {
            return Ok(Some(track));
        }
        pos = data_end;
    }
    Ok(None)
}

fn parse_track_entry(buf: &[u8]) -> Result<Option<ParsedOpusTrack>, String> {
    let mut track_number: Option<u64> = None;
    let mut codec_id = String::new();
    let mut codec_private: Option<Vec<u8>> = None;
    let mut codec_delay_ns: u64 = 0;
    let mut channels: u8 = 2;

    let mut pos = 0usize;
    while pos < buf.len() {
        let (id, after_id) = read_ebml_id(buf, pos)?;
        let (size_opt, data_start) = read_ebml_vint_size(buf, after_id)?;
        let size = size_opt.ok_or_else(|| "unknown size inside TrackEntry".to_string())? as usize;
        let data_end = data_start
            .checked_add(size)
            .filter(|&e| e <= buf.len())
            .ok_or_else(|| "truncated TrackEntry child".to_string())?;
        let slice = &buf[data_start..data_end];
        match id {
            EBML_ID_TRACK_NUMBER => {
                track_number = Some(read_ebml_uint(slice)?);
            }
            EBML_ID_CODEC_ID => {
                codec_id = String::from_utf8_lossy(slice)
                    .trim_end_matches('\0')
                    .to_string();
            }
            EBML_ID_CODEC_PRIVATE => {
                if slice.len() <= 4096 {
                    codec_private = Some(slice.to_vec());
                }
            }
            EBML_ID_CODEC_DELAY => {
                codec_delay_ns = read_ebml_uint(slice)?;
            }
            EBML_ID_AUDIO => {
                let mut apos = 0usize;
                while apos < slice.len() {
                    let (aid, a_after) = read_ebml_id(slice, apos)?;
                    let (asize_opt, a_start) = read_ebml_vint_size(slice, a_after)?;
                    let asize = asize_opt
                        .ok_or_else(|| "unknown size inside Audio".to_string())?
                        as usize;
                    let a_end = a_start
                        .checked_add(asize)
                        .filter(|&e| e <= slice.len())
                        .ok_or_else(|| "truncated Audio child".to_string())?;
                    if aid == EBML_ID_CHANNELS {
                        let ch = read_ebml_uint(&slice[a_start..a_end])?;
                        if (1..=8).contains(&ch) {
                            channels = ch as u8;
                        }
                    }
                    apos = a_end;
                }
            }
            _ => {}
        }
        pos = data_end;
    }

    if codec_id != "A_OPUS" {
        return Ok(None);
    }
    let track_number = track_number.unwrap_or(1);
    let opus_head = match codec_private {
        Some(cp) if cp.len() >= 19 && &cp[0..8] == b"OpusHead" => cp,
        _ => {
            let pre_skip = if codec_delay_ns > 0 {
                ((codec_delay_ns.saturating_mul(48_000)) / 1_000_000_000)
                    .min(u16::MAX as u64) as u16
            } else {
                312
            };
            synthesize_opus_head(channels, pre_skip)
        }
    };
    Ok(Some(ParsedOpusTrack {
        track_number,
        opus_head,
    }))
}

fn extract_block_opus_frames<'a>(
    block: &'a [u8],
    opus_track_number: u64,
    out: &mut Vec<&'a [u8]>,
) -> Result<(), String> {
    let (track_opt, after_track) = read_ebml_vint_size(block, 0)?;
    let track_num = track_opt.ok_or_else(|| "invalid block track number".to_string())?;
    if track_num != opus_track_number {
        return Ok(());
    }
    if after_track + 3 > block.len() {
        return Err("truncated Matroska block header".into());
    }
    // Bytes [after_track..after_track+2] are relative int16 timecode; [after_track+2] is flags.
    let flags = block[after_track + 2];
    let lacing = (flags >> 1) & 0x03;
    let payload_start = after_track + 3;
    match lacing {
        0 => {
            let frame = &block[payload_start..];
            if !frame.is_empty() {
                out.push(frame);
            }
        }
        1 => {
            // Xiph lacing
            let num_frames = usize::from(
                *block
                    .get(payload_start)
                    .ok_or_else(|| "truncated Xiph lace count".to_string())?,
            ) + 1;
            let mut pos = payload_start + 1;
            let mut sizes = Vec::with_capacity(num_frames);
            for _ in 0..num_frames - 1 {
                let mut sz = 0usize;
                loop {
                    let b = *block
                        .get(pos)
                        .ok_or_else(|| "truncated Xiph lace size".to_string())?;
                    pos += 1;
                    sz = sz
                        .checked_add(usize::from(b))
                        .ok_or_else(|| "Xiph lace size overflow".to_string())?;
                    if b < 255 {
                        break;
                    }
                }
                sizes.push(sz);
            }
            for sz in sizes {
                let end = pos
                    .checked_add(sz)
                    .filter(|&e| e <= block.len())
                    .ok_or_else(|| "truncated Xiph laced frame".to_string())?;
                if sz > 0 {
                    out.push(&block[pos..end]);
                }
                pos = end;
            }
            if pos < block.len() {
                out.push(&block[pos..]);
            }
        }
        2 => {
            // Fixed-size lacing
            let num_frames = usize::from(
                *block
                    .get(payload_start)
                    .ok_or_else(|| "truncated fixed lace count".to_string())?,
            ) + 1;
            let data = &block[payload_start + 1..];
            if data.len() % num_frames != 0 {
                return Err("fixed-size laced block length not divisible by frame count".into());
            }
            let frame_len = data.len() / num_frames;
            if frame_len > 0 {
                for chunk in data.chunks_exact(frame_len) {
                    out.push(chunk);
                }
            }
        }
        3 => {
            // EBML lacing (encodes `num_frames - 1` sizes; 0 sizes when `num_frames == 1`).
            let num_frames = usize::from(
                *block
                    .get(payload_start)
                    .ok_or_else(|| "truncated EBML lace count".to_string())?,
            ) + 1;
            let mut pos = payload_start + 1;
            if num_frames == 1 {
                if pos < block.len() {
                    out.push(&block[pos..]);
                }
                return Ok(());
            }
            let mut sizes = Vec::with_capacity(num_frames);
            let (first_opt, next_pos) = read_ebml_vint_size(block, pos)?;
            let mut cur_size =
                i64::try_from(first_opt.ok_or_else(|| "invalid EBML lace size".to_string())?)
                    .map_err(|_| "EBML lace size overflow".to_string())?;
            pos = next_pos;
            sizes.push(cur_size as usize);
            for _ in 1..num_frames - 1 {
                let before = pos;
                let (delta_raw_opt, next_p) = read_ebml_vint_size(block, pos)?;
                let delta_raw = delta_raw_opt
                    .ok_or_else(|| "invalid EBML lace delta".to_string())?;
                let vlen = next_p - before;
                let bias = (1i64 << (7 * vlen - 1)) - 1;
                let delta = (delta_raw as i64) - bias;
                cur_size = cur_size
                    .checked_add(delta)
                    .filter(|&s| s >= 0)
                    .ok_or_else(|| "invalid negative EBML lace size".to_string())?;
                pos = next_p;
                sizes.push(cur_size as usize);
            }
            for sz in sizes {
                let end = pos
                    .checked_add(sz)
                    .filter(|&e| e <= block.len())
                    .ok_or_else(|| "truncated EBML laced frame".to_string())?;
                if sz > 0 {
                    out.push(&block[pos..end]);
                }
                pos = end;
            }
            if pos < block.len() {
                out.push(&block[pos..]);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

/// Compute exact 48 kHz sample count of an Opus packet per RFC 6716 Section 3.1/3.2.
fn opus_packet_samples_48k(packet: &[u8]) -> u64 {
    let Some(&toc) = packet.first() else {
        return 960;
    };
    let config = toc >> 3;
    let frame_samples: u64 = match config {
        0..=11 => match config % 4 {
            0 => 480,  // 10 ms
            1 => 960,  // 20 ms
            2 => 1920, // 40 ms
            _ => 2880, // 60 ms
        },
        12..=15 => match config % 2 {
            0 => 480, // 10 ms
            _ => 960, // 20 ms
        },
        _ => match config % 4 {
            0 => 120, // 2.5 ms
            1 => 240, // 5 ms
            2 => 480, // 10 ms
            _ => 960, // 20 ms
        },
    };
    let code = toc & 0x03;
    let frame_count: u64 = match code {
        0 => 1,
        1 | 2 => 2,
        _ => packet
            .get(1)
            .map(|&b| u64::from((b & 0x3F).max(1)))
            .unwrap_or(1),
    };
    frame_samples.saturating_mul(frame_count)
}

fn write_ogg_page(
    out: &mut Vec<u8>,
    header_type: u8,
    granule_pos: u64,
    serial: u32,
    seq: u32,
    segments: &[u8],
    payload: &[u8],
) {
    let page_start = out.len();
    out.extend_from_slice(b"OggS");
    out.push(0); // stream structure version
    out.push(header_type);
    out.extend_from_slice(&granule_pos.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    out.push(segments.len() as u8);
    out.extend_from_slice(segments);
    out.extend_from_slice(payload);

    let crc = ogg_crc32(&out[page_start..]);
    let crc_bytes = crc.to_le_bytes();
    out[page_start + 22..page_start + 26].copy_from_slice(&crc_bytes);
}

fn encode_packet_segments(packet_len: usize) -> Vec<u8> {
    let mut segs = Vec::with_capacity(packet_len / 255 + 1);
    let mut rem = packet_len;
    while rem >= 255 {
        segs.push(255u8);
        rem -= 255;
    }
    segs.push(rem as u8);
    segs
}

fn build_opus_tags_packet() -> Vec<u8> {
    let vendor = b"quack-agent";
    let mut out = Vec::with_capacity(16 + vendor.len());
    out.extend_from_slice(b"OpusTags");
    out.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor);
    out.extend_from_slice(&0u32.to_le_bytes()); // 0 user comments
    out
}

fn remux_webm_opus_to_ogg(raw: &[u8]) -> Result<Vec<u8>, String> {
    // 1. Locate Segment element after EBML header.
    let mut pos = 0usize;
    let mut segment_range: Option<(usize, usize)> = None;
    while pos < raw.len() {
        let (id, after_id) = read_ebml_id(raw, pos)?;
        let (size_opt, data_start) = read_ebml_vint_size(raw, after_id)?;
        let data_end = match size_opt {
            Some(sz) => data_start
                .checked_add(sz as usize)
                .filter(|&e| e <= raw.len())
                .ok_or_else(|| "truncated top-level EBML element".to_string())?,
            None if id == EBML_ID_SEGMENT => raw.len(),
            None => return Err("unknown size on non-Segment top-level EBML element".into()),
        };
        if id == EBML_ID_SEGMENT {
            segment_range = Some((data_start, data_end));
            break;
        }
        if id != EBML_ID_HEADER && pos == 0 {
            return Err("invalid WebM/EBML header".into());
        }
        pos = data_end;
    }
    let (seg_start, seg_end) =
        segment_range.ok_or_else(|| "WebM container missing Segment".to_string())?;

    // 2. Scan Segment children for Tracks + Cluster audio frames.
    let mut opus_track: Option<ParsedOpusTrack> = None;
    let mut packets: Vec<&[u8]> = Vec::new();
    let mut cur = seg_start;
    while cur < seg_end {
        let (id, after_id) = read_ebml_id(raw, cur)?;
        let (size_opt, data_start) = read_ebml_vint_size(raw, after_id)?;
        let elem_end = match size_opt {
            Some(sz) => data_start
                .checked_add(sz as usize)
                .filter(|&e| e <= seg_end)
                .ok_or_else(|| "truncated Segment child element".to_string())?,
            None if id == EBML_ID_CLUSTER => seg_end,
            None => return Err("unsupported unknown-size element inside Segment".into()),
        };

        match id {
            EBML_ID_TRACKS => {
                if opus_track.is_none() {
                    opus_track = parse_tracks_element(&raw[data_start..elem_end])?;
                }
                cur = elem_end;
            }
            EBML_ID_CLUSTER => {
                let track_num = opus_track
                    .as_ref()
                    .ok_or_else(|| "WebM container does not contain an Opus audio track".to_string())?
                    .track_number;
                let mut cpos = data_start;
                while cpos < elem_end {
                    let (cid, c_after) = read_ebml_id(raw, cpos)?;
                    if size_opt.is_none() && is_segment_level_id(cid) {
                        // Reached the next Segment-level element terminating an unknown-size Cluster.
                        break;
                    }
                    let (csize_opt, c_start) = read_ebml_vint_size(raw, c_after)?;
                    let csize = csize_opt
                        .ok_or_else(|| "unknown-size element inside Cluster".to_string())?
                        as usize;
                    let c_end = c_start
                        .checked_add(csize)
                        .filter(|&e| e <= elem_end)
                        .ok_or_else(|| "truncated Cluster child element".to_string())?;
                    match cid {
                        EBML_ID_SIMPLE_BLOCK => {
                            extract_block_opus_frames(
                                &raw[c_start..c_end],
                                track_num,
                                &mut packets,
                            )?;
                        }
                        EBML_ID_BLOCK_GROUP => {
                            let mut bpos = c_start;
                            while bpos < c_end {
                                let (bid, b_after) = read_ebml_id(raw, bpos)?;
                                let (bsize_opt, b_start) = read_ebml_vint_size(raw, b_after)?;
                                let bsize = bsize_opt
                                    .ok_or_else(|| "unknown-size element in BlockGroup".to_string())?
                                    as usize;
                                let b_end = b_start
                                    .checked_add(bsize)
                                    .filter(|&e| e <= c_end)
                                    .ok_or_else(|| "truncated BlockGroup child".to_string())?;
                                if bid == EBML_ID_BLOCK {
                                    extract_block_opus_frames(
                                        &raw[b_start..b_end],
                                        track_num,
                                        &mut packets,
                                    )?;
                                }
                                bpos = b_end;
                            }
                        }
                        _ => {}
                    }
                    cpos = c_end;
                }
                cur = if size_opt.is_none() { cpos } else { elem_end };
            }
            _ => {
                cur = elem_end;
            }
        }
    }

    let opus_track = opus_track
        .ok_or_else(|| "WebM container does not contain an Opus audio track".to_string())?;
    if packets.is_empty() {
        return Err("WebM/Opus stream contained no audio frames".into());
    }

    // 3. Emit Ogg/Opus pages (Page 0: OpusHead BOS, Page 1: OpusTags, Page 2+: audio + EOS).
    let mut out = Vec::with_capacity(raw.len().saturating_add(4096));
    let mut seq = 0u32;

    let head_segs = encode_packet_segments(opus_track.opus_head.len());
    if head_segs.len() > 255 {
        return Err("OpusHead exceeds single Ogg page".into());
    }
    write_ogg_page(
        &mut out,
        0x02, // BOS
        0,
        OGG_SERIAL_QUACK,
        seq,
        &head_segs,
        &opus_track.opus_head,
    );
    seq = seq.wrapping_add(1);

    let tags_pkt = build_opus_tags_packet();
    let tags_segs = encode_packet_segments(tags_pkt.len());
    write_ogg_page(
        &mut out,
        0x00,
        0,
        OGG_SERIAL_QUACK,
        seq,
        &tags_segs,
        &tags_pkt,
    );
    seq = seq.wrapping_add(1);

    let mut granule: u64 = 0;
    let mut page_segs: Vec<u8> = Vec::with_capacity(255);
    let mut page_payload: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut page_packets = 0usize;
    let total_packets = packets.len();

    for (idx, pkt) in packets.iter().enumerate() {
        let is_last = idx + 1 == total_packets;
        let pkt_segs = encode_packet_segments(pkt.len());
        let pkt_samples = opus_packet_samples_48k(pkt);

        if pkt_segs.len() > 255 {
            // Flush pending page first if non-empty.
            if !page_segs.is_empty() {
                write_ogg_page(
                    &mut out,
                    0x00,
                    granule,
                    OGG_SERIAL_QUACK,
                    seq,
                    &page_segs,
                    &page_payload,
                );
                seq = seq.wrapping_add(1);
                page_segs.clear();
                page_payload.clear();
                page_packets = 0;
            }
            granule = granule.saturating_add(pkt_samples);
            let mut seg_cursor = 0usize;
            let mut byte_cursor = 0usize;
            let mut continued = false;
            while seg_cursor < pkt_segs.len() {
                let take = (pkt_segs.len() - seg_cursor).min(255);
                let chunk_segs = &pkt_segs[seg_cursor..seg_cursor + take];
                let chunk_bytes: usize = chunk_segs.iter().map(|&s| s as usize).sum();
                let is_pkt_final = seg_cursor + take == pkt_segs.len();
                let mut htype = if continued { 0x01 } else { 0x00 };
                if is_last && is_pkt_final {
                    htype |= 0x04;
                }
                let gpos = if is_pkt_final { granule } else { u64::MAX };
                write_ogg_page(
                    &mut out,
                    htype,
                    gpos,
                    OGG_SERIAL_QUACK,
                    seq,
                    chunk_segs,
                    &pkt[byte_cursor..byte_cursor + chunk_bytes],
                );
                seq = seq.wrapping_add(1);
                seg_cursor += take;
                byte_cursor += chunk_bytes;
                continued = true;
            }
            continue;
        }

        if !page_segs.is_empty()
            && (page_segs.len() + pkt_segs.len() > 255 || page_packets >= 50)
        {
            write_ogg_page(
                &mut out,
                0x00,
                granule,
                OGG_SERIAL_QUACK,
                seq,
                &page_segs,
                &page_payload,
            );
            seq = seq.wrapping_add(1);
            page_segs.clear();
            page_payload.clear();
            page_packets = 0;
        }

        granule = granule.saturating_add(pkt_samples);
        page_segs.extend_from_slice(&pkt_segs);
        page_payload.extend_from_slice(pkt);
        page_packets += 1;

        if is_last {
            write_ogg_page(
                &mut out,
                0x04, // EOS
                granule,
                OGG_SERIAL_QUACK,
                seq,
                &page_segs,
                &page_payload,
            );
            page_segs.clear();
            page_payload.clear();
        }
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Connection-time DNS SSRF validator for pinned audio downloads
// ---------------------------------------------------------------------------

struct CheckedPinnedDnsResolver {
    policy: SsrfPolicy,
}

impl reqwest::dns::Resolve for CheckedPinnedDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let policy = self.policy;
        Box::pin(async move {
            let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if resolved.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no addresses resolved for pinned audio host",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &resolved {
                if is_blocked_ip(addr.ip(), policy) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "DNS resolved to blocked IP address",
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let addrs: reqwest::dns::Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

// ---------------------------------------------------------------------------
// Bounded local PinnedAudioCache
// ---------------------------------------------------------------------------

/// Bounded on-disk Ogg/Opus offline audio cache (`music-pinned/`).
pub struct PinnedAudioCache {
    root_dir: PathBuf,
    owns_temp_dir: bool,
    max_cache_bytes: u64,
    max_file_bytes: u64,
    /// Ordered oldest-first (LRU at index 0, MRU at back); `list()` reverses to newest-first.
    entries: Mutex<Vec<PinnedMusicEntry>>,
}

impl Drop for PinnedAudioCache {
    fn drop(&mut self) {
        if self.owns_temp_dir {
            let _ = fs::remove_dir_all(&self.root_dir);
        }
    }
}

impl PinnedAudioCache {
    pub fn open(state_dir: &Path) -> Self {
        Self::open_with_limits(
            state_dir.join(PINNED_MUSIC_DIR),
            false,
            MAX_PINNED_CACHE_BYTES,
            MAX_PINNED_FILE_BYTES,
        )
    }

    pub fn in_memory_temp() -> Self {
        let seq = NEXT_TEMP_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "quack-pinned-music-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Self::open_with_limits(dir, true, MAX_PINNED_CACHE_BYTES, MAX_PINNED_FILE_BYTES)
    }

    fn open_with_limits(
        root_dir: PathBuf,
        owns_temp_dir: bool,
        max_cache_bytes: u64,
        max_file_bytes: u64,
    ) -> Self {
        let manifest_path = root_dir.join(PINNED_MANIFEST_FILE);
        let mut loaded = read_private_regular_file(&manifest_path, MAX_MANIFEST_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Vec<PinnedMusicEntry>>(&bytes).ok())
            .unwrap_or_default();
        loaded.retain(|e| {
            validate_pinned_id(&e.id).is_ok()
                && e.filename == format!("{}.ogg", e.id)
                && e.sha256.len() == 64
                && e.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                && e.size_bytes <= max_file_bytes
        });
        Self {
            root_dir,
            owns_temp_dir,
            max_cache_bytes,
            max_file_bytes,
            entries: Mutex::new(loaded),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn list(&self) -> Vec<PinnedMusicEntry> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    pub fn total_bytes(&self) -> u64 {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.size_bytes))
    }

    /// Resolve a verified local `.ogg` file path for `id` if present in the manifest, strictly
    /// inside canonical `root_dir()`, non-symlink (`O_NOFOLLOW` + regular `0600`), and matching
    /// its recorded SHA-256 digest.
    pub fn resolve_local_ogg(&self, id: &str) -> Option<PathBuf> {
        let clean_id = validate_pinned_id(id).ok()?;
        let entry = {
            let guard = self.entries.lock().unwrap();
            guard.iter().find(|e| e.id == clean_id).cloned()?
        };
        let expected_filename = format!("{clean_id}.ogg");
        if entry.filename != expected_filename {
            return None;
        }
        let canonical_root = fs::canonicalize(&self.root_dir).ok()?;
        let candidate = self.root_dir.join(&expected_filename);
        let bytes = read_private_regular_file(&candidate, self.max_file_bytes as usize)
            .ok()
            .flatten()?;
        if bytes.len() as u64 != entry.size_bytes {
            tracing::warn!(
                event = "music_pinned_integrity_mismatch",
                reason = "size_mismatch",
                "pinned audio file size does not match manifest"
            );
            return None;
        }
        let canonical_file = fs::canonicalize(&candidate).ok()?;
        if canonical_file.parent() != Some(canonical_root.as_path())
            || !canonical_file.starts_with(&canonical_root)
        {
            return None;
        }
        let actual_sha = sha256_hex(&bytes);
        if !constant_time_eq_str(&actual_sha, &entry.sha256) {
            tracing::warn!(
                event = "music_pinned_integrity_mismatch",
                reason = "sha256_mismatch",
                "pinned audio file failed sha256 verification"
            );
            return None;
        }
        Some(canonical_file)
    }

    pub fn pin_from_bytes(
        &self,
        id: &str,
        title: &str,
        artist: &str,
        channel_id: Option<String>,
        raw_bytes: &[u8],
    ) -> Result<PinnedMusicEntry, String> {
        let clean_id = validate_pinned_id(id)?;
        if raw_bytes.len() as u64 > self.max_file_bytes {
            return Err(format!(
                "pinned audio exceeds {} byte per-file limit",
                self.max_file_bytes
            ));
        }
        let ogg_bytes = ensure_ogg_opus_bytes(raw_bytes)?;
        let size_bytes = ogg_bytes.len() as u64;
        if size_bytes > self.max_file_bytes {
            return Err(format!(
                "pinned Ogg/Opus exceeds {} byte per-file limit",
                self.max_file_bytes
            ));
        }
        if size_bytes > self.max_cache_bytes {
            return Err(format!(
                "pinned Ogg/Opus exceeds {} byte cache budget",
                self.max_cache_bytes
            ));
        }
        let digest = sha256_hex(&ogg_bytes);
        let filename = format!("{clean_id}.ogg");
        let clean_title = {
            let s = sanitize_text(title.trim(), 160);
            if s.is_empty() {
                "Pinned Track".to_string()
            } else {
                s
            }
        };
        let clean_artist = {
            let s = sanitize_text(artist.trim(), 96);
            if s.is_empty() {
                "YouTube Music".to_string()
            } else {
                s
            }
        };
        let clean_channel_id = channel_id
            .as_deref()
            .map(str::trim)
            .filter(|cid| crate::youtube_policy::is_valid_channel_id(cid))
            .map(ToString::to_string);

        let entry = PinnedMusicEntry {
            id: clean_id.clone(),
            title: clean_title,
            artist: clean_artist,
            channel_id: clean_channel_id,
            size_bytes,
            sha256: digest,
            pinned_at_epoch: now_unix_epoch_secs(),
            filename: filename.clone(),
        };

        let mut guard = self.entries.lock().unwrap();
        fs::create_dir_all(&self.root_dir)
            .map_err(|e| format!("create pinned music directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.root_dir, fs::Permissions::from_mode(0o700));
        }

        // Remove any prior entry with the same ID before computing LRU eviction budget.
        guard.retain(|e| e.id != clean_id);
        let mut current_total = guard
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.size_bytes));
        let mut evicted_count = 0usize;
        while current_total.saturating_add(size_bytes) > self.max_cache_bytes && !guard.is_empty() {
            let oldest = guard.remove(0);
            current_total = current_total.saturating_sub(oldest.size_bytes);
            let old_path = self.root_dir.join(&oldest.filename);
            let _ = fs::remove_file(&old_path);
            evicted_count += 1;
        }

        let target_path = self.root_dir.join(&filename);
        write_file_atomic_durable(&target_path, &ogg_bytes, 0o600)
            .map_err(|e| format!("write pinned audio file: {e}"))?;
        guard.push(entry.clone());
        let manifest_bytes = serde_json::to_vec_pretty(&*guard)
            .map_err(|e| format!("serialize pinned manifest: {e}"))?;
        write_file_atomic_durable(&self.root_dir.join(PINNED_MANIFEST_FILE), &manifest_bytes, 0o600)
            .map_err(|e| format!("write pinned manifest: {e}"))?;

        let new_total = current_total.saturating_add(size_bytes);
        let entry_count = guard.len();
        drop(guard);
        tracing::info!(
            event = "music_pinned_saved",
            size_bytes = size_bytes,
            total_bytes = new_total,
            entry_count = entry_count,
            evicted_count = evicted_count,
            "pinned offline audio track"
        );
        Ok(entry)
    }

    /// Download audio bytes from `url` under strict centralized `SsrfPolicy` + connection-time
    /// DNS validation + `redirect::Policy::none()` + streaming `<= MAX_PINNED_FILE_BYTES` cap,
    /// then validate/remux and pin atomically.
    #[allow(clippy::too_many_arguments)]
    pub async fn pin_from_url(
        &self,
        id: &str,
        title: &str,
        artist: &str,
        channel_id: Option<String>,
        url: &str,
        user_agent: Option<&str>,
        policy: SsrfPolicy,
    ) -> Result<PinnedMusicEntry, String> {
        let _ = validate_pinned_id(id)?;
        let parsed = validate_ssrf_url(url, policy)
            .map_err(|e| format!("blocked pinned audio URL: {e}"))?;

        ensure_rustls_crypto_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(PINNED_DOWNLOAD_TIMEOUT)
            .dns_resolver(Arc::new(CheckedPinnedDnsResolver { policy }))
            .build()
            .map_err(|e| format!("init pinned audio HTTP client: {e}"))?;

        let mut req = client.get(parsed);
        if let Some(ua) = user_agent
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        {
            req = req.header(reqwest::header::USER_AGENT, ua);
        }

        let mut resp = req
            .send()
            .await
            .map_err(|e| format!("pinned audio download error: {}", e.without_url()))?;
        if resp.status().is_redirection() {
            return Err("redirects are forbidden for pinned audio downloads".into());
        }
        if !resp.status().is_success() {
            return Err(format!("pinned audio download HTTP {}", resp.status()));
        }
        if let Some(len) = resp.content_length()
            && len > self.max_file_bytes
        {
            return Err(format!(
                "pinned audio response exceeds {} byte cap",
                self.max_file_bytes
            ));
        }

        let max_bytes = self.max_file_bytes as usize;
        let mut raw = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("pinned audio body error: {}", e.without_url()))?
        {
            if raw.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!(
                    "pinned audio response exceeds {} byte cap",
                    self.max_file_bytes
                ));
            }
            raw.extend_from_slice(&chunk);
        }

        self.pin_from_bytes(id, title, artist, channel_id, &raw)
    }

    pub fn unpin(&self, id: &str) -> Result<bool, String> {
        let clean_id = validate_pinned_id(id)?;
        let mut guard = self.entries.lock().unwrap();
        let Some(pos) = guard.iter().position(|e| e.id == clean_id) else {
            return Ok(false);
        };
        let removed = guard.remove(pos);
        let file_path = self.root_dir.join(&removed.filename);
        match fs::remove_file(&file_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove pinned audio file: {e}")),
        }
        let manifest_bytes = serde_json::to_vec_pretty(&*guard)
            .map_err(|e| format!("serialize pinned manifest: {e}"))?;
        write_file_atomic_durable(&self.root_dir.join(PINNED_MANIFEST_FILE), &manifest_bytes, 0o600)
            .map_err(|e| format!("write pinned manifest: {e}"))?;
        let total_bytes = guard
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.size_bytes));
        let entry_count = guard.len();
        drop(guard);
        tracing::info!(
            event = "music_pinned_removed",
            total_bytes = total_bytes,
            entry_count = entry_count,
            "unpinned offline audio track"
        );
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::HttpSchemePolicy;
    use tempfile::tempdir;

    fn encode_ebml_size(size: usize) -> Vec<u8> {
        if size < 0x7F {
            vec![0x80 | (size as u8)]
        } else if size < 0x3FFF {
            vec![0x40 | ((size >> 8) as u8), (size & 0xFF) as u8]
        } else {
            vec![
                0x20 | ((size >> 16) as u8),
                ((size >> 8) & 0xFF) as u8,
                (size & 0xFF) as u8,
            ]
        }
    }

    fn ebml_elem(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(id);
        out.extend_from_slice(&encode_ebml_size(body.len()));
        out.extend_from_slice(body);
        out
    }

    fn build_synthetic_webm_opus(frames: &[&[u8]]) -> Vec<u8> {
        let ebml_header = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_elem(&[0x42, 0x82], b"webm"));

        let opus_head = synthesize_opus_head(2, 312);
        let mut track_entry_body = Vec::new();
        track_entry_body.extend_from_slice(&ebml_elem(&[0xD7], &[1])); // TrackNumber = 1
        track_entry_body.extend_from_slice(&ebml_elem(&[0x86], b"A_OPUS")); // CodecID
        track_entry_body.extend_from_slice(&ebml_elem(&[0x63, 0xA2], &opus_head)); // CodecPrivate
        let track_entry = ebml_elem(&[0xAE], &track_entry_body);
        let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &track_entry);

        let mut cluster_body = Vec::new();
        cluster_body.extend_from_slice(&ebml_elem(&[0xE7], &[0])); // Timestamp = 0
        for (idx, frame) in frames.iter().enumerate() {
            let mut blk = Vec::new();
            blk.push(0x81); // track_number = 1 (VINT)
            let rel_ts = (idx as i16) * 20;
            blk.extend_from_slice(&rel_ts.to_be_bytes());
            blk.push(0x80); // flags: keyframe, no lacing
            blk.extend_from_slice(frame);
            if idx % 2 == 0 {
                cluster_body.extend_from_slice(&ebml_elem(&[0xA3], &blk)); // SimpleBlock
            } else {
                let inner_blk = ebml_elem(&[0xA1], &blk); // Block
                cluster_body.extend_from_slice(&ebml_elem(&[0xA0], &inner_blk)); // BlockGroup
            }
        }
        let cluster = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster_body);

        let mut seg_body = Vec::new();
        seg_body.extend_from_slice(&tracks);
        seg_body.extend_from_slice(&cluster);
        let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_body);

        let mut webm = Vec::new();
        webm.extend_from_slice(&ebml_header);
        webm.extend_from_slice(&segment);
        webm
    }

    fn build_valid_ogg_opus_bytes(payload_extra: usize) -> Vec<u8> {
        let mut frame = vec![0xFC, 0xFF, 0xFE]; // 20ms stereo CELT Opus packet
        frame.resize(frame.len() + payload_extra, 0x00);
        let webm = build_synthetic_webm_opus(&[&frame]);
        ensure_ogg_opus_bytes(&webm).expect("remux synthetic webm")
    }

    #[test]
    fn ogg_passthrough_accepts_valid_and_rejects_corrupt_or_unknown() {
        let valid_ogg = build_valid_ogg_opus_bytes(32);
        let passed = ensure_ogg_opus_bytes(&valid_ogg).unwrap();
        assert_eq!(passed, valid_ogg);

        // Corrupt a payload byte without updating CRC-32 -> rejected!
        let mut corrupt = valid_ogg.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xFF;
        assert!(ensure_ogg_opus_bytes(&corrupt).is_err());

        // Non-Ogg/non-WebM container -> rejected!
        assert!(ensure_ogg_opus_bytes(b"RIFF\x24\x00\x00\x00WAVEfmt ").is_err());
        assert!(ensure_ogg_opus_bytes(b"ID3\x03\x00\x00\x00\x00\x00\x00").is_err());
    }

    #[test]
    fn webm_opus_to_ogg_opus_remux_produces_valid_pages_crc32_and_parses_in_symphonia() {
        // 3 standard 20 ms stereo Opus packets (TOC 0xFC => config 31 CELT 20ms, stereo, 1 frame => 960 samples).
        let f1 = [0xFCu8, 0xFF, 0xFE];
        let f2 = [0xFCu8, 0xFF, 0xFE];
        let f3 = [0xFCu8, 0xFF, 0xFE];
        let webm = build_synthetic_webm_opus(&[&f1, &f2, &f3]);

        let ogg = ensure_ogg_opus_bytes(&webm).expect("webm->ogg remux must succeed");
        assert!(ogg.starts_with(b"OggS"));

        // Walk every Ogg page and verify capture, BOS/EOS flags, OpusHead, OpusTags, granule, and CRC-32.
        let mut offset = 0usize;
        let mut pages = Vec::new();
        while offset < ogg.len() {
            assert_eq!(&ogg[offset..offset + 4], b"OggS");
            assert_eq!(ogg[offset + 4], 0);
            let htype = ogg[offset + 5];
            let granule = u64::from_le_bytes(ogg[offset + 6..offset + 14].try_into().unwrap());
            let stored_crc = u32::from_le_bytes(ogg[offset + 22..offset + 26].try_into().unwrap());
            assert_ne!(stored_crc, 0, "remuxer must write non-zero Ogg CRC-32");
            let segs = ogg[offset + 26] as usize;
            let body_len: usize = ogg[offset + 27..offset + 27 + segs]
                .iter()
                .map(|&b| b as usize)
                .sum();
            let page_end = offset + 27 + segs + body_len;
            assert!(verify_ogg_page_crc(&ogg[offset..page_end]));
            pages.push((htype, granule, ogg[offset + 27 + segs..page_end].to_vec()));
            offset = page_end;
        }
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].0, 0x02); // BOS
        assert!(pages[0].2.starts_with(b"OpusHead"));
        assert!(pages[1].2.starts_with(b"OpusTags"));
        assert_eq!(pages[2].0 & 0x04, 0x04); // EOS
        assert_eq!(pages[2].1, 960 * 3); // 3 x 20 ms = 2880 samples at 48 kHz

        // Verify Symphonia's OggReader parses our remuxed Ogg/Opus container cleanly.
        use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
        use symphonia::core::formats::{FormatReader, TrackType};
        use symphonia::core::io::MediaSourceStream;
        use symphonia::default::formats::OggReader;

        let mss = MediaSourceStream::new(Box::new(std::io::Cursor::new(ogg)), Default::default());
        let format = OggReader::try_new(mss, Default::default())
            .expect("symphonia OggReader must accept remuxed Ogg/Opus");
        let audio = format
            .default_track(TrackType::Audio)
            .and_then(|t| t.codec_params.as_ref()?.audio())
            .expect("audio track");
        assert_eq!(audio.codec, CODEC_ID_OPUS);
    }

    #[test]
    fn pin_rejects_oversize_evicts_lru_and_rejects_symlink_or_sha256_tamper() {
        assert_eq!(MAX_PINNED_CACHE_BYTES, 80 * 1024 * 1024);
        assert_eq!(MAX_PINNED_FILE_BYTES, 25 * 1024 * 1024);

        // 1. > 25 MiB per-file cap rejected immediately.
        let cache = PinnedAudioCache::in_memory_temp();
        let too_big = vec![0u8; MAX_PINNED_FILE_BYTES as usize + 1];
        assert!(
            cache
                .pin_from_bytes("bigTrack001", "Big", "Artist", None, &too_big)
                .is_err()
        );

        // 2. LRU eviction enforces total cache budget and removes evicted files from disk.
        let dir = tempdir().unwrap();
        let ogg_a = build_valid_ogg_opus_bytes(120);
        let ogg_size = ogg_a.len() as u64;
        // Budget fits strictly 2 tracks, so pinning a 3rd evicts track 1 (oldest).
        let bounded = PinnedAudioCache::open_with_limits(
            dir.path().join(PINNED_MUSIC_DIR),
            false,
            ogg_size * 2 + 16,
            ogg_size * 2,
        );
        let e1 = bounded
            .pin_from_bytes("trkOne00001", "Song 1", "Art", None, &ogg_a)
            .unwrap();
        let e2 = bounded
            .pin_from_bytes("trkTwo00002", "Song 2", "Art", None, &ogg_a)
            .unwrap();
        assert_eq!(bounded.list().len(), 2);
        assert!(bounded.resolve_local_ogg(&e1.id).is_some());
        assert!(bounded.resolve_local_ogg(&e2.id).is_some());

        let e3 = bounded
            .pin_from_bytes("trkThr00003", "Song 3", "Art", None, &ogg_a)
            .unwrap();
        assert_eq!(bounded.list().len(), 2);
        assert!(bounded.total_bytes() <= ogg_size * 2 + 16);
        assert!(bounded.resolve_local_ogg(&e1.id).is_none());
        assert!(!bounded.root_dir().join(&e1.filename).exists());
        assert!(bounded.resolve_local_ogg(&e2.id).is_some());
        assert!(bounded.resolve_local_ogg(&e3.id).is_some());

        // 3. SHA-256 tamper rejection.
        let p2 = bounded.root_dir().join(&e2.filename);
        let mut tampered = fs::read(&p2).unwrap();
        tampered[0] ^= 0x01;
        write_file_atomic_durable(&p2, &tampered, 0o600).unwrap();
        assert!(
            bounded.resolve_local_ogg(&e2.id).is_none(),
            "tampered pinned audio must fail SHA-256 verification"
        );

        // 4. Symlink / O_NOFOLLOW rejection.
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.ogg");
            write_file_atomic_durable(&outside, &ogg_a, 0o600).unwrap();
            let p3 = bounded.root_dir().join(&e3.filename);
            fs::remove_file(&p3).unwrap();
            std::os::unix::fs::symlink(&outside, &p3).unwrap();
            assert!(
                bounded.resolve_local_ogg(&e3.id).is_none(),
                "symlinked pinned audio must be rejected"
            );
        }

        // 5. Path traversal IDs rejected.
        assert!(bounded.resolve_local_ogg("../escape").is_none());
        assert!(bounded.unpin("../escape").is_err());
    }

    #[tokio::test]
    async fn pin_from_url_enforces_ssrf_and_blocks_redirects() {
        let cache = PinnedAudioCache::in_memory_temp();
        let strict = SsrfPolicy {
            scheme: HttpSchemePolicy::HttpsOnly,
            allow_loopback: false,
            allow_private_lan: false,
            allow_cgnat: false,
            allow_query_or_fragment: true,
            block_local_tld: true,
            block_internal_tld: true,
            block_env_placeholders: true,
        };
        assert!(
            cache
                .pin_from_url(
                    "ssrfTest001",
                    "Bad",
                    "Art",
                    None,
                    "http://127.0.0.1:8080/a.ogg",
                    None,
                    strict
                )
                .await
                .is_err()
        );
        let imds_ip = std::net::Ipv4Addr::new(169, 254, 169, 254);
        assert!(
            cache
                .pin_from_url(
                    "ssrfTest002",
                    "Bad",
                    "Art",
                    None,
                    &format!("https://{imds_ip}/latest/meta-data"),
                    None,
                    strict
                )
                .await
                .is_err()
        );

        // Spin up a loopback server returning 302 redirect and verify pin_from_url refuses redirects.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/other.ogg\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });
        let loopback_policy = SsrfPolicy {
            scheme: HttpSchemePolicy::HttpsOrLoopbackHttp,
            allow_loopback: true,
            allow_private_lan: false,
            allow_cgnat: false,
            allow_query_or_fragment: true,
            block_local_tld: true,
            block_internal_tld: true,
            block_env_placeholders: true,
        };
        let err = cache
            .pin_from_url(
                "redirTest01",
                "Redir",
                "Art",
                None,
                &format!("http://{addr}/track.ogg"),
                Some("QuackTest/1.0"),
                loopback_policy,
            )
            .await
            .unwrap_err();
        assert!(err.contains("redirect"), "unexpected err: {err}");
        let _ = server.await;
    }

    #[test]
    fn rejects_zeroed_ogg_crc_and_remuxes_single_frame_ebml_lacing() {
        // 1. Zeroed CRC-32 bytes on an otherwise valid Ogg/Opus page must be rejected.
        let mut zero_crc = build_valid_ogg_opus_bytes(32);
        zero_crc[22..26].copy_from_slice(&0u32.to_le_bytes());
        assert!(
            ensure_ogg_opus_bytes(&zero_crc).is_err(),
            "zeroed Ogg CRC-32 must never bypass integrity validation"
        );

        // 2. Matroska EBML lacing (lacing == 3) with 1 frame (lace count byte 0x00) encodes 0 sizes.
        let opus_frame = [0xFCu8, 0x11, 0x22, 0x33];
        let mut simple_block = vec![0x81, 0x00, 0x00, 0x06, 0x00]; // track 1, tc 0, flags=EBML(0x06), num_frames-1=0
        simple_block.extend_from_slice(&opus_frame);
        let mut extracted = Vec::new();
        extract_block_opus_frames(&simple_block, 1, &mut extracted)
            .expect("1-frame EBML laced block must parse cleanly");
        assert_eq!(extracted, vec![&opus_frame[..]]);
    }
}
