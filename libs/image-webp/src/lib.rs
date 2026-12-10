//! Decoding of WebP images: lossy (VP8), lossless (VP8L), alpha and animation.
//!
//! Vendored from image-webp 0.2.5 (https://github.com/image-rs/image-webp, MIT or Apache-2.0,
//! see LICENSE-MIT and LICENSE-APACHE) for GH.OS.T: made `no_std` (a small `io` module stands in
//! for `std::io` and `byteorder`), and the encoder removed.

#![no_std]
#![forbid(unsafe_code)]
#![allow(dead_code)] // helpers the removed encoder used

#[macro_use]
extern crate alloc;

mod alpha_blending;
mod decoder;
mod extended;
pub mod io;
mod lossless;
mod lossy;

pub use decoder::{DecodingError, LoopCount, UpsamplingMethod, WebPDecodeOptions, WebPDecoder};
