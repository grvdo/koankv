//! kv.rs — motor clave-valor embebido en memoria con persistencia WAL.
//!
//! * [`engine::KvStore`]: API principal (`set`/`get`/`delete`/`compact`/`stats`).
//! * [`wal`]: formato binario append-only, recuperación y compactación.
//! * [`crc32`]: CRC-32 IEEE en Rust puro, sin dependencias externas.
//! * [`ffi`]: ABI C mínima para bindings (ctypes sobre la cdylib).

pub mod crc32;
pub mod engine;
pub mod ffi;
pub mod wal;

pub use engine::{CompactionReport, KvError, KvStore, Stats};
