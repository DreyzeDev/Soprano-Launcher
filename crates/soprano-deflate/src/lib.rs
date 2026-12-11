//! libdeflate's whole-buffer zlib decompression (libdeflate 1.27, Eric Biggers, MIT), built from its source folder
//! by `build.rs`, behind a small safe type: one decompressor per thread.

use std::ffi::c_void;

unsafe extern "C" {
    fn libdeflate_alloc_decompressor() -> *mut c_void;
    fn libdeflate_free_decompressor(d: *mut c_void);
    fn libdeflate_zlib_decompress_ex(
        d: *mut c_void,
        input: *const c_void,
        in_nbytes: usize,
        out: *mut c_void,
        out_nbytes_avail: usize,
        actual_in_nbytes_ret: *mut usize,
        actual_out_nbytes_ret: *mut usize,
    ) -> i32;
}

/// What a decompression ended with (`enum libdeflate_result`): 1 bad data, 2 short output (not given when the
/// actual size is asked for), 3 insufficient space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub i32);

/// A decompressor (a few KB of tables); not shared between threads.
pub struct Decompressor(*mut c_void);

impl Decompressor {
    pub fn new() -> Option<Decompressor> {
        // SAFETY: a plain call; null when out of memory.
        let d = unsafe { libdeflate_alloc_decompressor() };
        (!d.is_null()).then_some(Decompressor(d))
    }

    /// Decompresses the zlib stream at the start of `input` into `out`: the bytes written (the stream may be
    /// shorter than `out`; bytes after the stream in `input` are left alone). Its Adler-32 is checked.
    pub fn zlib(&mut self, input: &[u8], out: &mut [u8]) -> Result<usize, Error> {
        let (mut used, mut written) = (0usize, 0usize);
        // SAFETY: a live decompressor; the input and output hold what is passed.
        let r = unsafe {
            libdeflate_zlib_decompress_ex(
                self.0,
                input.as_ptr().cast(),
                input.len(),
                out.as_mut_ptr().cast(),
                out.len(),
                &mut used,
                &mut written,
            )
        };
        if r == 0 { Ok(written) } else { Err(Error(r)) }
    }
}

impl Drop for Decompressor {
    fn drop(&mut self) {
        // SAFETY: the decompressor this owns.
        unsafe { libdeflate_free_decompressor(self.0) };
    }
}

#[cfg(test)]
mod tests {
    //! A differential test of this build of libdeflate (the C sources through `build.rs`, with the
    //! compiler and flags this workspace uses) against the bytes zlib-rs compressed. Issues #551 and #559
    //! report `INVALID_DATA` on streams that decode elsewhere; if this build decoded streams wrongly
    //! on a machine, it would show here. Deterministic data: no random seed from the system.
    use super::*;
    use zlib_rs::{DeflateConfig, Strategy, compress_bound, compress_slice};

    struct Xorshift(u64);

    impl Xorshift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// `kind` 0: random (does not compress); 1: a short pattern repeated (long matches); 2: text-like
    /// words; 3: runs of zeros with a few bytes; 4: 16-byte blocks that repeat in part, as block-compressed
    /// textures do.
    fn data(kind: u8, len: usize, seed: u64) -> Vec<u8> {
        let mut rng = Xorshift(seed | 1);
        let mut out = Vec::with_capacity(len);
        match kind {
            0 => out.extend((0..len).map(|_| rng.next() as u8)),
            1 => {
                let pattern: Vec<u8> = (0..7 + (seed % 23) as usize).map(|_| rng.next() as u8).collect();
                out.extend((0..len).map(|i| pattern[i % pattern.len()]));
            }
            2 => {
                let words: Vec<Vec<u8>> =
                    (0..64).map(|_| (0..3 + rng.next() % 8).map(|_| b'a' + (rng.next() % 26) as u8).collect()).collect();
                while out.len() < len {
                    out.extend_from_slice(&words[(rng.next() % rng.next().max(1).min(64)) as usize % 64]);
                    out.push(b' ');
                }
                out.truncate(len);
            }
            3 => out.extend((0..len).map(|_| if rng.next() % 61 == 0 { rng.next() as u8 } else { 0 })),
            _ => {
                let block: Vec<u8> = (0..16).map(|_| rng.next() as u8).collect();
                while out.len() < len {
                    let mut b = block.clone();
                    if rng.next() % 3 == 0 {
                        b[(rng.next() % 16) as usize] ^= rng.next() as u8;
                    }
                    out.extend_from_slice(&b);
                }
                out.truncate(len);
            }
        }
        out
    }

    fn compress(input: &[u8], level: i32, strategy: Strategy) -> Vec<u8> {
        let mut buf = vec![0u8; compress_bound(input.len()) + 64];
        let config = DeflateConfig { level, strategy, ..DeflateConfig::default() };
        let (done, rc) = compress_slice(&mut buf, input, config);
        assert_eq!(rc, zlib_rs::ReturnCode::Ok, "the test's own compression failed");
        done.to_vec()
    }

    #[test]
    fn libdeflate_decodes_what_zlib_rs_made_for_every_size_kind_level_and_strategy() {
        // The sizes of the failing requests in issues #551 and #559, and the edges around block sizes.
        let sizes = [0usize, 1, 2, 3, 17, 255, 4096, 32_767, 32_768, 65_535, 65_536, 65_537, 131_072, 458_752, 655_360];
        let mut d = Decompressor::new().expect("a decompressor");
        let mut checked = 0;
        for (n, &len) in sizes.iter().enumerate() {
            for kind in 0..5u8 {
                for (level, strategy) in [(0, Strategy::Default), (1, Strategy::Default), (6, Strategy::Default),
                    (9, Strategy::Filtered), (6, Strategy::HuffmanOnly), (6, Strategy::Rle), (6, Strategy::Fixed)]
                {
                    let seed = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(n as u64 * 5 + u64::from(kind) + 1);
                    let original = data(kind, len, seed);
                    let stream = compress(&original, level, strategy);
                    let mut out = vec![0xA5u8; len];
                    let written = d.zlib(&stream, &mut out).unwrap_or_else(|e| {
                        panic!("len {len} kind {kind} level {level} {strategy:?}: libdeflate refused a valid stream: {e:?}")
                    });
                    assert_eq!(written, len, "len {len} kind {kind} level {level} {strategy:?}");
                    assert!(out == original, "len {len} kind {kind} level {level} {strategy:?}: wrong bytes");
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, sizes.len() * 5 * 7);
    }

    #[test]
    fn the_big_destination_sizes_of_the_issues_decode_in_one_piece() {
        let mut d = Decompressor::new().unwrap();
        for (len, kind) in [(1_048_576usize, 4u8), (3_866_624, 4), (3_866_624, 2)] {
            let original = data(kind, len, 0xC0FFEE ^ len as u64);
            let stream = compress(&original, 1, Strategy::Default);
            let mut out = vec![0u8; len];
            assert_eq!(d.zlib(&stream, &mut out), Ok(len), "len {len} kind {kind}");
            assert!(out == original);
        }
    }

    #[test]
    fn bytes_after_the_stream_are_left_alone_and_a_larger_destination_is_not_overrun() {
        let mut d = Decompressor::new().unwrap();
        let original = data(2, 70_000, 7);
        let mut stream = compress(&original, 6, Strategy::Default);
        stream.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0]);
        let mut out = vec![0x5Au8; original.len() + 33];
        assert_eq!(d.zlib(&stream, &mut out), Ok(original.len()));
        assert!(out[..original.len()] == original[..]);
        assert!(out[original.len()..].iter().all(|&b| b == 0x5A), "wrote past the stream's end");
    }

    #[test]
    fn damaged_short_and_cut_streams_are_refused_not_decoded() {
        let mut d = Decompressor::new().unwrap();
        let original = data(2, 50_000, 11);
        let stream = compress(&original, 6, Strategy::Default);
        let mut out = vec![0u8; original.len()];
        assert!(d.zlib(&stream[..stream.len() - 1], &mut out).is_err(), "a stream cut by one byte");
        assert!(d.zlib(&stream[..stream.len() / 2], &mut out).is_err(), "a stream cut in half");
        let mut flipped = stream.clone();
        flipped[stream.len() / 2] ^= 0x10;
        assert!(d.zlib(&flipped, &mut out).is_err(), "a damaged stream, by the checksum or the code");
        let mut small = vec![0u8; original.len() - 1];
        assert_eq!(d.zlib(&stream, &mut small), Err(Error(3)), "a destination one byte short is insufficient space");
        // The decompressor is usable after each refusal.
        assert_eq!(d.zlib(&stream, &mut out), Ok(original.len()));
    }
}
