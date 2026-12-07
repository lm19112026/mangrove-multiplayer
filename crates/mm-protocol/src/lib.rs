//! Wire types, encoding, decoding and quantisation for the MM protocol. No I/O.

pub mod codec;
pub mod msg;
pub mod quant;

pub use codec::{
    DecodeError, decode_reliable, decode_unreliable, encode_reliable, encode_unreliable,
};
pub use msg::*;
pub use quant::*;
