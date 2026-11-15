// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The zstd stream of a recording made with `perf record -z`.
//!
//! `perf` compresses what it reads from the kernel's rings through one
//! zstd stream and flushes it into a record whenever it writes: a single
//! frame for the whole recording, never ended, cut into records wherever
//! a write fell. So the pieces are decoded as one stream, a block at a
//! time, and what a piece decodes to is handed out at once.
//!
//! `ruzstd`'s frame decoder holds a window of decoded bytes back until the
//! frame ends, which this frame never does; the last half megabyte of
//! records would stay inside it. So the frame is walked here: `ruzstd`
//! reads the headers and decodes a block's literals and its sequences, and
//! the sequences are carried out here, into a buffer this file owns. That
//! is what lets a block's bytes be handed out the moment they exist, and a
//! block be refused for what it would decode to before a byte of it is
//! written.

use ruzstd::blocks::block::BlockType;
use ruzstd::blocks::literals_section::{LiteralsSection, LiteralsSectionType};
use ruzstd::blocks::sequence_section::SequencesHeader;
use ruzstd::decoding::block_decoder;
use ruzstd::decoding::literals_section_decoder::decode_literals;
use ruzstd::decoding::scratch::DecoderScratch;
use ruzstd::decoding::sequence_section_decoder::decode_sequences;
use ruzstd::frame::{read_frame_header, ReadFrameHeaderError};

/// The longest frame header: magic, descriptor, window, dictionary id,
/// content size.
const FRAME_HEADER_MAX: usize = 18;
const BLOCK_HEADER_LEN: usize = 3;
/// The most a block may decode to: the format's own limit. A block of
/// sequences says nothing of its decoded size up front, and each of its
/// sequences can ask for 128 KiB in two bytes.
const BLOCK_LIMIT: usize = 128 << 10;
/// The most one piece may decode to. A piece is under 64 KiB and holds
/// what a ring gave up in one read; a block of one repeated byte is four
/// bytes for 128 KiB, and a piece made of those would decode to 2 GiB.
const PIECE_LIMIT: usize = 256 << 20;
/// The largest window a frame may ask for: the one of zstd's highest
/// level. `perf` compresses at level 1 unless told otherwise, whose window
/// is half a megabyte. The window is how much of what was decoded is kept
/// for the blocks to come to copy from: a header is free to ask for
/// terabytes.
const WINDOW_LIMIT: u64 = 128 << 20;
/// What is kept past the window before the buffer is cut back to it, at
/// least: cutting back moves a window of bytes, so it is done once per
/// window decoded and not once per block.
const SLACK_MIN: usize = 1 << 20;

#[derive(Default)]
pub struct Decoder {
    /// Compressed bytes not decoded yet: a block is decoded whole.
    packed: Vec<u8>,
    frame: Option<Frame>,
}

struct Frame {
    /// The tables a block may reuse from the one before, and the three
    /// offsets last used. Its own output buffer stays empty.
    scratch: DecoderScratch,
    window: usize,
    /// The end of what the frame has decoded to: a window of it at least,
    /// once there is that much.
    decoded: Vec<u8>,
    /// How much of `decoded` an earlier call handed out; it is only there
    /// to be copied from.
    handed_out: usize,
}

impl Decoder {
    /// Decodes what `piece` completes and appends it to `out`.
    pub fn push(&mut self, piece: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        self.packed.extend_from_slice(piece);
        let limit = out.len().saturating_add(PIECE_LIMIT);
        let mut at = 0;
        loop {
            let rest = &self.packed[at..];
            let Some(frame) = self.frame.as_mut() else {
                let mut source = rest;
                match read_frame_header(&mut source) {
                    Ok((header, used)) => {
                        let window = header
                            .header
                            .window_size()
                            .map_err(|e| format!("zstd: {e}"))?;
                        if window > WINDOW_LIMIT {
                            return Err(format!(
                                "zstd: a window of {window} bytes, which `perf record -z` does not write"
                            ));
                        }
                        self.frame = Some(Frame {
                            // Nothing is allocated for the window until
                            // there are bytes to keep in it.
                            scratch: DecoderScratch::new(0),
                            window: window as usize,
                            decoded: Vec::new(),
                            handed_out: 0,
                        });
                        at += usize::from(used);
                        continue;
                    }
                    // Not all of a header yet.
                    Err(_) if rest.len() < FRAME_HEADER_MAX => break,
                    Err(ReadFrameHeaderError::SkipFrame { length, .. }) => {
                        let end = 8usize.saturating_add(length as usize);
                        if rest.len() < end {
                            break;
                        }
                        at += end;
                        continue;
                    }
                    Err(e) => return Err(format!("zstd: {e}")),
                }
            };
            if rest.len() < BLOCK_HEADER_LEN {
                break;
            }
            let mut source = rest;
            // The header's size is held to the format's 128 KiB here.
            let (header, header_len) = block_decoder::new()
                .read_block_header(&mut source)
                .map_err(|e| format!("zstd: {e}"))?;
            let Some(body) = source.get(..header.content_size as usize) else {
                break;
            };
            match header.block_type {
                BlockType::Raw => frame.decoded.extend_from_slice(body),
                BlockType::RLE => {
                    let Some(byte) = body.first() else { break };
                    let end = frame.decoded.len() + header.decompressed_size as usize;
                    frame.decoded.resize(end, *byte);
                }
                BlockType::Compressed => frame.compressed(body)?,
                BlockType::Reserved => return Err("zstd: a block of no known type".into()),
            }
            at += usize::from(header_len) + body.len();
            frame.hand_out(out);
            if out.len() > limit {
                return Err("zstd: a compressed record decodes to more than 256 MiB".into());
            }
            if header.last_block {
                // perf does not end its frame, but a frame that ends is
                // followed by another or by nothing.
                self.frame = None;
            }
        }
        self.packed.drain(..at);
        Ok(())
    }
}

impl Frame {
    /// Decodes a block of literals and sequences onto the end of `decoded`.
    fn compressed(&mut self, body: &[u8]) -> Result<(), String> {
        let cut_short = || "zstd: a block ends before what its headers announce".to_string();
        let scratch = &mut self.scratch;

        let mut section = LiteralsSection::new();
        let used = section
            .parse_from_header(body)
            .map_err(|e| format!("zstd: {e}"))?;
        let rest = body.get(usize::from(used)..).ok_or_else(cut_short)?;
        let regenerated = section.regenerated_size as usize;
        if regenerated > BLOCK_LIMIT {
            return Err(too_large());
        }
        let packed = match (section.compressed_size, &section.ls_type) {
            (Some(size), _) => size as usize,
            (None, LiteralsSectionType::RLE) => 1,
            (None, _) => regenerated,
        };
        let source = rest.get(..packed).ok_or_else(cut_short)?;
        scratch.literals_buffer.clear();
        decode_literals(
            &section,
            &mut scratch.huf,
            source,
            &mut scratch.literals_buffer,
        )
        .map_err(|e| format!("zstd: {e}"))?;
        if scratch.literals_buffer.len() != regenerated {
            return Err("zstd: a block's literals are not as many as it says".into());
        }
        let rest = &rest[packed..];

        let mut sequences = SequencesHeader::new();
        let used = sequences
            .parse_from_header(rest)
            .map_err(|e| format!("zstd: {e}"))?;
        let rest = rest.get(usize::from(used)..).ok_or_else(cut_short)?;
        scratch.sequences.clear();
        if sequences.num_sequences != 0 {
            decode_sequences(&sequences, rest, &mut scratch.fse, &mut scratch.sequences)
                .map_err(|e| format!("zstd: {e}"))?;
        }

        // Every literal is written once and every match at its length, so
        // what the block decodes to is known before any of it is written.
        let matched: u64 = scratch.sequences.iter().map(|s| u64::from(s.ml)).sum();
        if regenerated as u64 + matched > BLOCK_LIMIT as u64 {
            return Err(too_large());
        }

        let literals = &scratch.literals_buffer;
        let decoded = &mut self.decoded;
        let mut taken = 0;
        for sequence in &scratch.sequences {
            let end = taken + sequence.ll as usize;
            let run = literals.get(taken..end).ok_or_else(|| {
                "zstd: a block's sequences take more literals than it has".to_string()
            })?;
            decoded.extend_from_slice(run);
            taken = end;
            let offset = recent_offset(sequence.of, sequence.ll, &mut scratch.offset_hist) as usize;
            // No dictionary: a match is of bytes this frame decoded to,
            // and of the ones still in its window.
            if offset == 0 || offset > decoded.len() || offset > self.window {
                return Err("zstd: a match reaches back past what was decoded".into());
            }
            let length = sequence.ml as usize;
            let from = decoded.len() - offset;
            if offset >= length {
                decoded.extend_from_within(from..from + length);
            } else {
                // A match that runs into its own output repeats it.
                for at in from..from + length {
                    decoded.push(decoded[at]);
                }
            }
        }
        decoded.extend_from_slice(&literals[taken..]);
        Ok(())
    }

    /// Hands out what has been decoded since the last call, and keeps a
    /// window of it for the blocks to come to copy from.
    fn hand_out(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.decoded[self.handed_out..]);
        if self.decoded.len() - self.window.min(self.decoded.len()) >= self.window.max(SLACK_MIN) {
            self.decoded.drain(..self.decoded.len() - self.window);
        }
        self.handed_out = self.decoded.len();
    }
}

fn too_large() -> String {
    "zstd: a block decodes to more than the 128 KiB a block may".into()
}

/// The distance a sequence copies from, out of the value it carries: a new
/// offset, or one of the three last used (RFC 8878, 3.1.1.5), which are
/// brought up to date. With no literal before the match the three codes
/// mean the second, the third, and the first less one.
fn recent_offset(value: u32, literal_length: u32, recent: &mut [u32; 3]) -> u32 {
    let (offset, rank) = match (value, literal_length) {
        (4.., _) => (value - 3, 2),
        (1, 1..) => (recent[0], 0),
        (2, 1..) | (1, 0) => (recent[1], 1),
        (3, 1..) | (2, 0) => (recent[2], 2),
        // Zero is refused by the caller, like a first offset of one here.
        _ => (recent[0].wrapping_sub(1), 2),
    };
    // The offset used moves to the front, past the ones it was behind.
    if rank == 2 {
        recent[2] = recent[1];
    }
    if rank >= 1 {
        recent[1] = recent[0];
        recent[0] = offset;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::Decoder;

    /// What `testdata/flushed.zst` decodes to: lines of digits that look
    /// random and come back every 22 lines, 836 bytes further on.
    fn plain() -> Vec<u8> {
        let digits = |n: u32| n.wrapping_mul(2_654_435_761);
        (0..350u32)
            .flat_map(|i| {
                let k = 4 * (i % 22);
                format!(
                    "{i:04} {:08x}{:08x}{:08x}{:08x}\n",
                    digits(k + 1),
                    digits(k + 2),
                    digits(k + 3),
                    digits(k + 4)
                )
                .into_bytes()
            })
            .collect()
    }

    /// A stream as `perf record -z` leaves one: compressed for real,
    /// flushed every 1500 bytes, and never ended. Its window is 1 KiB, a
    /// thirteenth of what it holds, and what its blocks copy is most of
    /// a window back, in what an earlier block decoded to. Made with
    /// Python 3.14:
    ///
    /// ```text
    /// c = ZstdCompressor(options={compression_level: 1, window_log: 10})
    /// for each 1500 bytes: out += c.compress(bytes, mode=FLUSH_BLOCK)
    /// ```
    const STREAM: &[u8] = include_bytes!("../testdata/flushed.zst");
    /// Where each flush left the stream, and how much it had taken in.
    const FLUSHES: [(usize, usize); 9] = [
        (547, 1500),
        (1069, 3000),
        (1612, 4500),
        (2137, 6000),
        (2667, 7500),
        (3195, 9000),
        (3730, 10500),
        (4271, 12000),
        (4777, 13300),
    ];

    #[test]
    fn what_a_flush_completes_is_handed_out_at_once_and_the_frame_need_not_end() {
        let plain = plain();
        for cut in [1usize, 7, 546, 547, 1000, STREAM.len()] {
            let mut decoder = Decoder::default();
            let mut out = Vec::new();
            let mut pushed = 0;
            for piece in STREAM.chunks(cut) {
                decoder.push(piece, &mut out).unwrap();
                pushed += piece.len();
                assert_eq!(out, plain[..out.len()], "cut every {cut}");
                // Nothing of a flushed block waits for the next one: the
                // records in it are older than the end of a round that
                // may be the very next thing in the file.
                let due = FLUSHES
                    .iter()
                    .rev()
                    .find(|(packed, _)| *packed <= pushed)
                    .map_or(0, |(_, plain)| *plain);
                assert!(
                    out.len() >= due,
                    "cut every {cut}: {} of {due} bytes after {pushed}",
                    out.len()
                );
            }
            assert_eq!(out.len(), plain.len(), "cut every {cut}");
        }
    }

    #[test]
    fn a_window_no_recording_has_is_refused() {
        // A frame of one segment, whose window is its content size: 4 GiB.
        let mut stream = vec![0x28, 0xb5, 0x2f, 0xfd, 0xe0];
        stream.extend(u64::from(u32::MAX).to_le_bytes());
        // And blocks of 128 KiB of one byte, four bytes each.
        for _ in 0..64 {
            stream.extend(&((131_072u32 << 3) | (1 << 1)).to_le_bytes()[..3]);
            stream.push(8);
        }
        let error = Decoder::default()
            .push(&stream, &mut Vec::new())
            .unwrap_err();
        assert!(error.contains("window"), "{error}");
    }

    /// What `testdata/runs.zst` decodes to: runs of one byte, a word said
    /// over, and four bytes that do not compress.
    fn runs() -> Vec<u8> {
        let mut plain = Vec::new();
        for i in 0..600u32 {
            plain.extend(std::iter::repeat_n(
                (i % 7) as u8,
                (i * 37 % 90 + 1) as usize,
            ));
            plain.extend(b"abc".repeat((i % 5) as usize));
            plain.extend(i.wrapping_mul(2_654_435_761).to_le_bytes());
        }
        plain
    }

    /// A run is a match one byte back and longer than that, which copies
    /// what it is writing, and level 19 says most offsets as one of the
    /// last three. Made like `STREAM`, at level 19 and flushed every 700
    /// bytes.
    #[test]
    fn matches_that_run_into_themselves_and_offsets_said_again() {
        let stream: &[u8] = include_bytes!("../testdata/runs.zst");
        let plain = runs();
        for cut in [1usize, 311, stream.len()] {
            let mut decoder = Decoder::default();
            let mut out = Vec::new();
            for piece in stream.chunks(cut) {
                decoder.push(piece, &mut out).unwrap();
            }
            assert!(
                out == plain,
                "cut every {cut}: {} of {} bytes",
                out.len(),
                plain.len()
            );
        }
    }

    /// A frame of a 1 KiB window, eight bytes, and then `block`.
    fn after_eight_bytes(block: &[u8]) -> Vec<u8> {
        let mut stream = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x00];
        stream.extend(&((8u32 << 3) | (1 << 1)).to_le_bytes()[..3]);
        stream.push(b'a');
        stream.extend(&(((block.len() as u32) << 3) | (2 << 1)).to_le_bytes()[..3]);
        stream.extend(block);
        stream
    }

    /// No literals and `count` sequences, each a match of `extra` bytes
    /// past 65539 (the last length code, with its 16 bits), four bytes
    /// back: the three tables are of one code each, so a sequence is those
    /// 16 bits and nothing else.
    fn long_matches(count: u8, extra: u16) -> Vec<u8> {
        let mut block = vec![0x00, count, 0b0101_0100, 0, 0, 52];
        for _ in 0..count {
            block.extend(extra.to_le_bytes());
        }
        // The bit the stream is read back from.
        block.push(1);
        block
    }

    #[test]
    fn a_block_is_held_to_what_a_block_may_decode_to() {
        // One match of 65539 bytes is a block like another.
        let mut out = Vec::new();
        Decoder::default()
            .push(&after_eight_bytes(&long_matches(1, 0)), &mut out)
            .unwrap();
        assert_eq!(out.len(), 8 + 65539);
        assert!(out.iter().all(|byte| *byte == b'a'));

        // Two of 131074 are not, and 100 of them (200 bytes, for 13 MiB)
        // are refused before anything is written: a 64 KiB record of such
        // sequences would be gigabytes.
        for count in [2, 100] {
            let mut out = Vec::new();
            let error = Decoder::default()
                .push(&after_eight_bytes(&long_matches(count, u16::MAX)), &mut out)
                .unwrap_err();
            assert!(error.contains("128 KiB"), "{error}");
            assert_eq!(out.len(), 8, "{count} sequences");
        }
    }

    #[test]
    fn a_small_block_does_not_cost_a_window() {
        // An 8 MiB window, filled, and then 20,000 blocks of one byte.
        // Moving the window at each of them is 300 GiB of copies.
        let mut stream = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 13 << 3];
        for _ in 0..64 {
            stream.extend(&((131_072u32 << 3) | (1 << 1)).to_le_bytes()[..3]);
            stream.push(b'w');
        }
        for _ in 0..20_000 {
            stream.extend(&((1u32 << 3) | (1 << 1)).to_le_bytes()[..3]);
            stream.push(b'x');
        }
        // And a match of three bytes a whole window back, which must still
        // be there: offset code 23 is 2^23 and 23 bits more, here the three
        // that say the offset is a new one.
        stream.extend(&((9u32 << 3) | (2 << 1)).to_le_bytes()[..3]);
        stream.extend([0x00, 1, 0b0101_0100, 0, 23, 0, 0x03, 0x00, 0x80]);
        let mut out = Vec::new();
        let started = std::time::Instant::now();
        Decoder::default().push(&stream, &mut out).unwrap();
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
        assert_eq!(out.len(), (8 << 20) + 20_000 + 3);
        assert!(out[(8 << 20)..(8 << 20) + 20_000]
            .iter()
            .all(|byte| *byte == b'x'));
        assert_eq!(&out[out.len() - 3..], b"www");
    }
}
