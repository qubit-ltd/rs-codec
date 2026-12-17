// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Internal drivers and error translation used by buffered transcode adapters.

mod codec_decode_driver;
mod encode_output_error;
mod transcode_progress_validation;

use std::io::Error;

use qubit_io::SeekError;
use qubit_io::TransferError;
use qubit_io::TransferProgress;

/// Wraps a structured transfer failure while preserving its kind and source.
///
/// # Parameters
///
/// * `error` - The transfer failure produced by the underlying I/O adapter.
pub(super) fn transfer_error_to_io(error: TransferError) -> Error {
    Error::new(error.kind(), error)
}

/// Wraps a structured seek failure while preserving its kind and source.
///
/// # Parameters
///
/// * `error` - The seek failure produced by the underlying I/O adapter.
pub(super) fn seek_error_to_io(error: SeekError) -> Error {
    Error::new(error.kind(), error)
}

/// Reports whether a failed transfer confirms that no data was delivered.
///
/// # Parameters
///
/// * `error` - The transfer failure whose confirmed progress is inspected.
pub(super) fn is_zero_progress(error: &TransferError) -> bool {
    matches!(error.progress(), TransferProgress::Exact(0))
}

pub(in crate::transcode::io) use codec_decode_driver::CodecDecodeDriver;
pub(in crate::transcode::io) use encode_output_error::capacity_error_to_invalid_data;
pub(in crate::transcode::io) use encode_output_error::map_encode_value_result;
pub(super) use transcode_progress_validation::validate_decode_progress;
pub(super) use transcode_progress_validation::validate_encode_progress;
pub(super) use transcode_progress_validation::validate_eof_decode_progress;

pub(super) use super::eof_phase::EofPhase;
