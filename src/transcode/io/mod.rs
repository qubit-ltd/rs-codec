// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Buffered synchronous and asynchronous I/O adapters for transcoders.
//!
//! I/O failures from [`qubit_io`] are wrapped in [`std::io::Error`] at the
//! inherent and standard-library trait boundaries. The wrapper retains the
//! original [`qubit_io::TransferError`] or [`qubit_io::SeekError`] as its
//! source and preserves its [`std::io::ErrorKind`]. Callers that need transfer
//! progress or the original OS error can inspect that source:
//!
//! ```
//! fn inspect(error: &std::io::Error) {
//!     if let Some(transfer) = error
//!         .get_ref()
//!         .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
//!     {
//!         let progress = transfer.progress();
//!         let raw_io_error = transfer.raw_io_error();
//!         let _ = (progress, raw_io_error);
//!     }
//! }
//! ```
//!
//! Async output [`AsyncTranscodeEncodeOutput::into_parts`] returns a
//! [`qubit_io::BufferedOutputRecovery`]. Handle `Pending` as known-undelivered
//! data; reconcile `Indeterminate` with the destination before replaying any
//! retained items.

mod async_transcode_decode_input;
mod async_transcode_decode_step;
mod async_transcode_encode_output;
mod eof_phase;
mod internal;
mod transcode_decode_input;
mod transcode_encode_output;

pub use async_transcode_decode_input::AsyncTranscodeDecodeInput;
pub use async_transcode_decode_step::AsyncTranscodeDecodeStep;
pub use async_transcode_encode_output::AsyncTranscodeEncodeOutput;
pub use transcode_decode_input::TranscodeDecodeInput;
pub use transcode_encode_output::TranscodeEncodeOutput;
