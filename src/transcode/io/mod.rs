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
//! source. Inherent methods generally preserve the wrapped I/O error kind.
//! When recovery is already required, synchronous
//! [`TranscodeEncodeOutput::finish_to_buffer`] returns
//! [`std::io::ErrorKind::Other`] and retains the structured
//! [`qubit_io::TransferError::RecoveryRequired`] payload and its cause.
//! [`TranscodeEncodeOutput::finish`] propagates that error unchanged. Standard
//! `Read`/`Write` operations preserve `Interrupted` only when retrying is safe:
//! an interrupted transfer with progress or an outstanding recovery
//! requirement uses outer [`std::io::ErrorKind::Other`] to prevent automatic
//! retry. Inspect the structured source for its kind and progress:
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
//! Standard `Read::read` may return a short count after one successful refill;
//! use `Read::read_exact` when the whole destination must be filled. A refill
//! error leaves the caller's destination unchanged, while confirmed bytes
//! retained in the adapter can be returned by a later read.
//!
//! Async output [`AsyncTranscodeEncodeOutput::into_parts`] returns a
//! [`qubit_io::BufferedOutputRecovery`]. For normal returns with valid `Exact`
//! progress, `Pending` is the known-undelivered adapter-owned suffix after the
//! confirmed prefix. `AtLeast` is only a lower bound and not a replay boundary.
//! A caught inner panic can have external effects even when `into_parts`
//! returns `Pending`; reconcile delivery before replaying. `Indeterminate`
//! also requires reconciliation, including when its buffer is empty. During
//! asynchronous cancellation, only units still held by the adapter are
//! retained, and a confirmed prefix may already have been removed. Progress
//! on the current input is separate from delivery of older pending units.
//!
//! Standard I/O errors wrap the structured transfer error directly. Use
//! [`std::io::Error::get_ref`] and downcast that payload to
//! [`qubit_io::TransferError`] before inspecting nested causes.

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
