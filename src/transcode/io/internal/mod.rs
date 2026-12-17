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
use std::io::ErrorKind;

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

/// Reports whether a direct interrupted I/O failure is safe to retry.
///
/// # Parameters
///
/// * `error` - The structured failure returned by the wrapped output.
///
/// # Returns
///
/// Whether the failure is a direct `Interrupted` I/O error with exact zero
/// progress and no unresolved earlier delivery to reconcile.
pub(super) fn is_retryable_interrupted(error: &TransferError) -> bool {
    matches!(
        error,
        TransferError::Io {
            cause,
            progress: TransferProgress::Exact(0),
        } if cause.kind() == ErrorKind::Interrupted
    )
}

pub(in crate::transcode::io) use codec_decode_driver::CodecDecodeDriver;
pub(in crate::transcode::io) use encode_output_error::capacity_error_to_invalid_data;
pub(in crate::transcode::io) use encode_output_error::map_encode_value_result;
pub(super) use transcode_progress_validation::validate_decode_progress;
pub(super) use transcode_progress_validation::validate_encode_progress;
pub(super) use transcode_progress_validation::validate_eof_decode_progress;

pub(super) use super::eof_phase::EofPhase;

#[cfg(test)]
mod tests {
    use std::io::Error;
    use std::io::ErrorKind;
    use std::sync::Arc;

    use qubit_io::TransferError;
    use qubit_io::TransferProgress;

    use super::is_retryable_interrupted;

    #[test]
    fn test_recovery_required_interrupted_error_is_not_retryable() {
        let cause = Arc::new(TransferError::from_io(
            Error::from(ErrorKind::Interrupted),
            TransferProgress::AtLeast(0),
        ));
        let error = TransferError::recovery_required(cause);

        assert_eq!(TransferProgress::Exact(0), error.progress());
        assert_eq!(ErrorKind::Interrupted, error.kind());
        assert!(!is_retryable_interrupted(&error));
    }
}
