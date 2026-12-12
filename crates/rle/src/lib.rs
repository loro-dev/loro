//! Run length encoding library.
//!
//! There are many mergeable types. By merging them together we can get a more compact representation of the data.
//! For example, in many cases, `[0..5, 5..10]` can be merged into `0..10`.
#![deny(clippy::undocumented_unsafe_blocks)]
mod rle_trait;
mod rle_vec;
pub use crate::rle_trait::{HasIndex, HasLength, Mergable, RlePush, Slice, Sliceable};
pub use crate::rle_vec::RleVec;
pub mod rle_impl;
