// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

/// Tracks whether the current input window still needs EOF work.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum EofPhase {
    /// Ordinary decoding may proceed.
    #[default]
    Open,
    /// EOF stopped at an output-capacity boundary and must be retried.
    RetryPending,
    /// EOF completed for this input window.
    Complete,
}
