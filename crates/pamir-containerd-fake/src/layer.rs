//! A layer's bytes as containerd's differ reads them, and the means for a
//! test to build a layer.
//!
//! containerd chooses how to read a layer from its media type, and then from
//! its first bytes (containerd's source, `core/images/mediatypes.go`,
//! `DiffCompression`, and `pkg/archive/compression/compression.go`). The
//! uncompressed bytes have to be a tar archive. The fake reads every entry
//! of the archive and writes none of them out.

use std::io::{self, Read, Write, copy, sink};

use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use ruzstd::{
    decoding::{
        BlockDecodingStrategy, FrameDecoder,
        errors::{FrameDecoderError, ReadFrameHeaderError},
    },
    encoding::{CompressionLevel, compress_to_vec},
};
use tar::{Archive, Builder, Header};
use tonic::Status;

/// The size of a tar archive's block.
const TAR_BLOCK: usize = 512;

/// The first bytes of a stream compressed with gzip.
const GZIP_MAGIC: [u8; 3] = [0x1f, 0x8b, 0x08];

/// The first bytes of a Zstandard frame.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The bits of a skippable frame's first four bytes, read as a
/// little-endian number, that every skippable frame shares.
const ZSTD_SKIPPABLE_MASK: u32 = 0xffff_fff0;

/// The value of those bits.
const ZSTD_SKIPPABLE: u32 = 0x184d_2a50;

/// How containerd reads a layer of a media type.
pub(crate) enum Reading {
    /// The bytes are the archive.
    Raw,
    /// The bytes are the archive, compressed or not, and the first bytes
    /// tell which.
    Detected,
}

/// The way containerd reads a layer of one of OCI's three layer media types.
/// containerd reads Docker's layer media types too, and the fake answers
/// those, and every other, as unimplemented.
pub(crate) fn readable(media_type: &str) -> Result<Reading, Status> {
    match media_type {
        "application/vnd.oci.image.layer.v1.tar" => Ok(Reading::Raw),
        "application/vnd.oci.image.layer.v1.tar+gzip"
        | "application/vnd.oci.image.layer.v1.tar+zstd" => Ok(Reading::Detected),
        _ => Err(Status::unimplemented(
            "the fake reads a layer of OCI's layer media types alone",
        )),
    }
}

/// The error containerd's differ gives. Its errors carry none of
/// containerd's own codes, so its answer's code is `Unknown`.
fn failed(message: impl ToString) -> Status {
    Status::unknown(message.to_string())
}

/// Reads every frame of a Zstandard stream. containerd skips a skippable
/// frame, and the fake answers one as unimplemented, as no tool Pamir meets
/// writes one.
fn unzstd(mut input: &[u8]) -> Result<Vec<u8>, Status> {
    let mut output = Vec::new();
    let mut decoder = FrameDecoder::new();
    while !input.is_empty() {
        match decoder.reset(&mut input) {
            Ok(()) => {}
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                ..
            })) => {
                return Err(Status::unimplemented(
                    "the fake reads no skippable Zstandard frame",
                ));
            }
            Err(error) => return Err(failed(format!("zstd: {error}"))),
        }
        decoder
            .decode_blocks(&mut input, BlockDecodingStrategy::All)
            .map_err(|error| failed(format!("zstd: {error}")))?;
        // The decoder computes a frame's checksum as its bytes are
        // collected, so the bytes are collected first.
        output.extend(decoder.collect().unwrap_or_default());
        if let (Some(written), Some(computed)) = (
            decoder.get_checksum_from_data(),
            decoder.get_calculated_checksum(),
        ) && written != computed
        {
            return Err(failed("zstd: the frame's checksum does not match"));
        }
    }
    Ok(output)
}

/// Reads a layer as containerd's differ does, and gives the archive's
/// bytes.
pub(crate) fn uncompressed(reading: Reading, layer: &[u8]) -> Result<Vec<u8>, Status> {
    let archive = match reading {
        Reading::Raw => layer.to_vec(),
        Reading::Detected if layer.starts_with(&GZIP_MAGIC) => {
            let mut archive = Vec::new();
            MultiGzDecoder::new(layer)
                .read_to_end(&mut archive)
                .map_err(|error| failed(format!("gzip: {error}")))?;
            archive
        }
        Reading::Detected
            if layer.starts_with(&ZSTD_MAGIC)
                || layer
                    .first_chunk::<4>()
                    .filter(|_| layer.len() >= 8)
                    .is_some_and(|first| {
                        u32::from_le_bytes(*first) & ZSTD_SKIPPABLE_MASK == ZSTD_SKIPPABLE
                    }) =>
        {
            unzstd(layer)?
        }
        Reading::Detected => layer.to_vec(),
    };
    let mut entries = Archive::new(archive.as_slice());
    let read = entries.entries().and_then(|entries| {
        for entry in entries {
            copy(&mut entry?, &mut sink())?;
        }
        Ok(())
    });
    match read {
        Ok(()) => Ok(archive),
        // Go's reader reads an archive a block at a time, and reports a
        // block cut short as an unexpected end.
        Err(_) if archive.len() % TAR_BLOCK != 0 => Err(failed("unexpected EOF")),
        Err(error) => Err(failed(error)),
    }
}

/// Builds a layer's tar archive, with one regular file for each name and
/// contents, in order. Every file may be run, so a layer can hold a
/// container's program.
pub fn archive(files: &[(&str, &[u8])]) -> io::Result<Vec<u8>> {
    let mut builder = Builder::new(Vec::new());
    for (name, contents) in files {
        let mut header = Header::new_ustar();
        header.set_size(u64::try_from(contents.len()).unwrap_or(u64::MAX));
        header.set_mode(0o755);
        builder.append_data(&mut header, name, *contents)?;
    }
    builder.into_inner()
}

/// Compresses bytes with gzip, as a builder compresses a layer.
pub fn gzip(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    encoder.finish()
}

/// Compresses bytes with Zstandard, as a builder asked for it compresses a
/// layer.
pub fn zstd(bytes: &[u8]) -> Vec<u8> {
    compress_to_vec(bytes, CompressionLevel::Fastest)
}
