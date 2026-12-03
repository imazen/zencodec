#![no_std]
#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

extern crate alloc;

#[cfg(any(feature = "gainmap", feature = "xmp", feature = "apple"))]
pub(crate) mod rational;

#[cfg(feature = "apple")]
pub mod apple;
#[cfg(feature = "audit")]
pub mod audit;
#[cfg(feature = "apple")]
pub mod bplist;
pub mod display;
pub mod exif;
#[cfg(feature = "gainmap")]
pub mod gainmap;
#[cfg(feature = "inventory")]
pub mod ifd;
pub mod metadata;
#[cfg(feature = "xmp")]
pub mod xmp;

#[cfg(feature = "rewrite")]
pub mod rewrite;
