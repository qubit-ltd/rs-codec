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

/// Returns whether an interrupted transfer has no confirmed progress and no
/// outstanding recovery requirement, so a standard I/O caller may retry it.
///
/// # Parameters
///
/// - `error`: Structured transfer failure to classify.
pub(super) fn is_retryable_interrupted(error: &TransferError) -> bool {
    error.kind() == std::io::ErrorKind::Interrupted
        && error.progress() == TransferProgress::Exact(0)
        && error.recovery_cause().is_none()
}

/// Wraps a structured transfer failure while preserving its kind and source.
///
/// # Parameters
///
/// * `error` - The transfer failure produced by the underlying I/O adapter.
pub(super) fn transfer_error_to_io(error: TransferError) -> Error {
    Error::new(error.kind(), error)
}

/// Converts transfer failures for standard I/O retry boundaries.
///
/// Only a direct interrupted I/O failure with exact zero progress and no
/// recovery requirement retains `Interrupted`; other interrupted failures
/// become `Other` while keeping the structured transfer error as their source.
///
/// # Parameters
///
/// - `error`: Structured transfer failure to convert for a standard I/O call.
pub(super) fn standard_transfer_error_to_io(error: TransferError) -> Error {
    let retryable = matches!(
        &error,
        TransferError::Io { cause, progress: TransferProgress::Exact(0) }
            if cause.kind() == std::io::ErrorKind::Interrupted
    ) && error.recovery_cause().is_none();
    if error.kind() == std::io::ErrorKind::Interrupted && !retryable {
        Error::other(error)
    } else {
        transfer_error_to_io(error)
    }
}

/// Wraps a structured seek failure while preserving its kind and source.
///
/// # Parameters
///
/// * `error` - The seek failure produced by the underlying I/O adapter.
pub(super) fn seek_error_to_io(error: SeekError) -> Error {
    Error::new(error.kind(), error)
}

pub(in crate::transcode::io) use codec_decode_driver::CodecDecodeDriver;
pub(in crate::transcode::io) use encode_output_error::capacity_error_to_invalid_data;
pub(in crate::transcode::io) use encode_output_error::map_encode_value_result;
pub(super) use transcode_progress_validation::validate_decode_progress;
pub(super) use transcode_progress_validation::validate_encode_progress;
pub(super) use transcode_progress_validation::validate_eof_decode_progress;

pub(super) use super::eof_phase::EofPhase;
