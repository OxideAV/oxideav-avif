//! Encoding and decoding on a small stack.
//!
//! A caller may run this crate on a thread it did not size — the main
//! thread of a Windows process has 1 MiB, a `std::thread` 2 MiB by
//! default — and `cargo test` compiles the AV1 coder underneath
//! unoptimised, where its frames are at their largest. Each case here
//! runs on a thread of [`SMALL_STACK`] bytes: a burst and a timed
//! sequence through `encode_all` (the shape that once overflowed a
//! 2 MiB test thread), a lossy sequence off the 8-sample grid coded as
//! KEY + P, lossy and lossless stills holding whole 64 × 64
//! superblocks, and the decode of every file.
//!
//! A stack overflow aborts the test process (`SIGABRT` /
//! `STATUS_STACK_OVERFLOW`) with the name of the case's thread; it is
//! not a failure the harness can report.

use std::time::Duration;

use oxideav_avif::{
    AvifImage, EncodeOptions, Frame, SequenceEncodeOptions, StillChroma, StillImage, decode,
    decode_all, encode, encode_all, encode_sequence,
};

/// 512 KiB: half the smallest default stack among the supported hosts
/// (the Windows main thread). The deepest path — the KEY + P partition
/// search of `oxideav-av1` — peaks near 225 KiB in an unoptimised
/// aarch64 build; this crate's own frames above it add under 40 KiB.
const SMALL_STACK: usize = 512 * 1024;

fn on_small_stack(name: &'static str, body: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(SMALL_STACK)
        .spawn(body)
        .expect("spawn")
        .join()
        .unwrap_or_else(|_| panic!("{name}: failed on a {SMALL_STACK}-byte stack"));
}

/// A `w × h` RGB(A) picture: a ramp under a block that moves with `t`.
fn rgb_picture(w: u32, h: u32, alpha: bool, t: usize) -> AvifImage {
    let n = if alpha { 4 } else { 3 };
    let mut data = Vec::with_capacity((w * h) as usize * n);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let moving = (x + 2 * t) % 11 < 4 && (y + t) % 9 < 5;
            let base = (x * 3 + y * 2) as u8;
            let px = if moving {
                [255 - base; 3]
            } else {
                [base, base / 2, 200 - base / 2]
            };
            data.extend_from_slice(&px);
            if alpha {
                data.push((x * 7 + y * 5 + t) as u8);
            }
        }
    }
    if alpha {
        AvifImage::from_rgba8(w, h, data).expect("rgba picture")
    } else {
        AvifImage::from_rgb8(w, h, data).expect("rgb picture")
    }
}

/// Frame `t` of a 4:2:0 scene at any extent.
fn yuv_picture(w: u32, h: u32, t: usize) -> StillImage {
    let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
    let luma = |x: usize, y: usize| -> u16 {
        if (x + 2 * t) % 11 < 4 && (y + t) % 9 < 5 {
            220
        } else {
            (40 + (x * 3 + y * 2) % 160) as u16
        }
    };
    let y: Vec<u16> = (0..h as usize)
        .flat_map(|j| (0..w as usize).map(move |i| luma(i, j)))
        .collect();
    let u: Vec<u16> = (0..cw * ch).map(|i| (100 + i % 40) as u16).collect();
    let v: Vec<u16> = (0..cw * ch).map(|i| (140 - i % 30) as u16).collect();
    StillImage::yuv(w, h, 8, StillChroma::Yuv420, y, u, v).expect("still geometry")
}

/// The shape that overflowed a 2 MiB test thread: small pictures
/// through `encode_all` as a burst (delay-less frames with alpha) and
/// as a timed sequence, both exact.
#[test]
fn encode_all_burst_and_sequence() {
    on_small_stack("encode_all_burst_and_sequence", || {
        let opts = EncodeOptions::default();
        let burst: Vec<Frame> = (0..3)
            .map(|t| Frame::new(rgb_picture(16, 8, true, t), None))
            .collect();
        let bytes = encode_all(&burst, &opts).expect("burst");
        assert_eq!(decode(&bytes).expect("primary"), burst[0].image);
        assert_eq!(decode_all(&bytes).expect("burst members"), burst);

        let seq: Vec<Frame> = (0..3)
            .map(|t| {
                Frame::new(
                    rgb_picture(16, 8, false, t),
                    Some(Duration::from_millis(40)),
                )
            })
            .collect();
        let bytes = encode_all(&seq, &opts).expect("sequence");
        assert_eq!(decode_all(&bytes).expect("sequence frames"), seq);
    });
}

/// A lossy KEY + P sequence at an extent off the 8-sample grid on both
/// axes.
#[test]
fn off_grid_lossy_sequence() {
    on_small_stack("off_grid_lossy_sequence", || {
        let (w, h) = (27u32, 19u32);
        let frames: Vec<StillImage> = (0..2).map(|t| yuv_picture(w, h, t)).collect();
        let opts = SequenceEncodeOptions::default().with_base_q_idx(80);
        let file = encode_sequence(&frames, &opts).expect("KEY + P");
        let back = decode_all(&file).expect("decode_all");
        assert_eq!(back.len(), frames.len());
        for f in &back {
            assert_eq!((f.image.width, f.image.height), (w, h));
        }
    });
}

/// Stills holding whole 64 × 64 superblocks: lossless (exact) and
/// lossy.
#[test]
fn stills_with_whole_superblocks() {
    on_small_stack("stills_with_whole_superblocks", || {
        let picture = rgb_picture(136, 72, false, 0);
        let lossless = encode(&picture, &EncodeOptions::default()).expect("lossless still");
        assert_eq!(decode(&lossless).expect("lossless decode"), picture);

        let lossy =
            encode(&picture, &EncodeOptions::default().with_base_q_idx(100)).expect("lossy still");
        assert!(lossy.len() < lossless.len());
        let back = decode(&lossy).expect("lossy decode");
        assert_eq!((back.width, back.height), (136, 72));
    });
}
