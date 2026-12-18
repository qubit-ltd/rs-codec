// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use core::cell::Cell;
use core::convert::Infallible;
use core::fmt::Display;
use core::fmt::Formatter;
use core::fmt::Result as FmtResult;
use std::collections::VecDeque;
use std::error::Error as StdError;
use std::io::Cursor;
use std::io::Error;
use std::io::ErrorKind;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use qubit_codec as codec;
use qubit_codec::CapacityError;
use qubit_codec::Codec;
use qubit_codec::DecodeFailure;
use qubit_codec::TranscodeDomainError;
use qubit_codec::TranscodeEncodeError;
use qubit_codec::TranscodeEncodeOutput;
use qubit_codec::TranscodeEncoder;
use qubit_codec::TranscodeProgress;
use qubit_codec::TranscodeStatus;
use qubit_codec::Transcoder;
use qubit_io::BufferedOutputRecovery;
use qubit_io::Output;
use qubit_io::TransferProgress;
use thiserror::Error as ThisError;

use super::internal::PairEncodeError;
use super::internal::UnitOutput;
use super::internal::encode_with;
use super::internal::finish_with;
use super::internal::map_codec_error;
use super::internal::map_error;
use super::internal::panic_codec_error;

#[test]
fn test_try_with_capacity_allocates_encode_buffer() {
    let output = TranscodeEncodeOutput::try_with_capacity(Vec::<u8>::new(), 1).expect("encode buffer should allocate");

    assert!(output.spare_capacity() >= 1);
    assert!(TranscodeEncodeOutput::try_with_capacity(Vec::<u8>::new(), usize::MAX).is_err());
}

#[test]
fn test_transcode_step_completes_one_encoder_call() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 8);
    let mut encoder = CountedEncoder::default();
    let mut map_error = |_| Error::other("encode error");
    let input = [0x1234_5678_u32, 0x9abc_def0];

    let progress = output
        .transcode_step(&mut encoder, &mut map_error, &input, 0, input.len())
        .expect("step succeeds");

    assert_eq!(progress, TranscodeProgress::complete(2, 2));
    assert_eq!(encoder.calls, 1);
    output.flush().expect("flush succeeds");
    assert_eq!(output.inner().units, &[0x5678, 0xdef0]);
}

#[test]
fn test_transcode_step_returns_partial_progress() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 2);
    let mut encoder = PairEncoder;
    let mut map_error = |_| Error::other("encode error");
    let input = [1_u32, 2, 3];

    let progress = output
        .transcode_step(&mut encoder, &mut map_error, &input, 0, input.len())
        .expect("step succeeds");

    assert_eq!(progress.read(), 1);
    assert_eq!(progress.written(), 2);
    assert!(matches!(progress.status(), TranscodeStatus::NeedOutput { .. }));

    let mut offset = progress.read();
    while offset < input.len() {
        let next = output
            .transcode_step(&mut encoder, &mut map_error, &input, offset, input.len() - offset)
            .expect("next step succeeds");
        offset += next.read();
        if let TranscodeStatus::NeedOutput { required, .. } = next.status() {
            output
                .ensure_spare_capacity(required.get())
                .expect("space can be provided");
        }
    }
    output.flush().expect("flush succeeds");
    assert_eq!(output.inner().units, &[0, 1, 0, 2, 0, 3]);
}

#[test]
fn test_transcode_step_keeps_window_bounded() {
    for count in [64, 65_536] {
        let values: Vec<u16> = (0..count).map(|value| value as u16).collect();
        let mut output = TranscodeEncodeOutput::with_capacity(CountingSink::default(), 8);
        let mut encoder = WindowEncoder::default();
        let mut map_error = |_| Error::other("encode error");
        let mut offset = 0;
        while offset < values.len() {
            let progress = output
                .transcode_step(&mut encoder, &mut map_error, &values, offset, values.len() - offset)
                .expect("step succeeds");
            offset += progress.read();
            if let TranscodeStatus::NeedOutput { required, .. } = progress.status() {
                output
                    .ensure_spare_capacity(required.get())
                    .expect("space can be provided");
            }
        }
        output.flush().expect("flush succeeds");
        let expected_sum: u64 = values.iter().map(|value| u64::from(*value)).sum();
        assert_eq!(output.inner().count, count);
        assert_eq!(output.inner().sum, expected_sum);
        assert!(encoder.max_window <= 8);
    }
}

#[derive(Debug, Default)]
struct CountingSink {
    count: usize,
    sum: u64,
}

impl Output for CountingSink {
    type Item = u16;

    unsafe fn write_unchecked(&mut self, input: &[u16], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        for value in &input[index..index + count] {
            self.sum += u64::from(*value);
        }
        self.count += count;
        Ok(count)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Ok(())
    }
}

#[derive(Debug, Default)]
struct WindowEncoder {
    max_window: usize,
}

impl Transcoder for WindowEncoder {
    type Input = u16;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u16>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(1)
    }
    fn reset(&mut self, output: &mut [u16], index: usize) -> Result<usize, Self::Error> {
        codec::TranscodeFailure::ensure_output_index(output.len(), index)?;
        Ok(0)
    }
    fn transcode(
        &mut self,
        input: &[u16],
        index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        self.max_window = self.max_window.max(output.len() - output_index);
        let mut read = 0;
        while index + read < input.len() && output_index + read < output.len() {
            output[output_index + read] = input[index + read];
            read += 1;
        }
        if index + read < input.len() {
            Ok(TranscodeProgress::need_output(crate::nonzero(1), read, read))
        } else {
            Ok(TranscodeProgress::complete(read, read))
        }
    }
    fn finish(&mut self, output: &mut [u16], index: usize) -> Result<usize, Self::Error> {
        codec::TranscodeFailure::ensure_output_index(output.len(), index)?;
        Ok(0)
    }
}

impl TranscodeEncoder for WindowEncoder {
    type EncodeError = PairEncodeError;
}

#[test]
fn test_transcode_step_honors_indices() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 4);
    let mut encoder = PairEncoder;
    let mut map_error = |_| Error::other("encode error");
    let input = [u32::MAX, 7, 8, u32::MAX];

    let progress = output
        .transcode_step(&mut encoder, &mut map_error, &input, 1, 2)
        .expect("selected range encodes");

    assert_eq!(progress, TranscodeProgress::complete(2, 4));
    output.flush().expect("flush succeeds");
    assert_eq!(output.inner().units, &[0, 7, 0, 8]);
}

#[test]
fn test_transcode_step_validates_empty_range() {
    let mut output = TranscodeEncodeOutput::with_capacity(
        UnitOutput {
            fail_write: true,
            ..UnitOutput::default()
        },
        8,
    );
    let mut encoder = CountedEncoder::default();
    let mut map_error = |_| Error::other("encode error");
    let input = [1_u32];
    unsafe {
        output.advance(1);
    }

    let progress = output
        .transcode_step(&mut encoder, &mut map_error, &input, 1, 0)
        .expect("empty range is valid");
    assert_eq!(progress, TranscodeProgress::complete(0, 0));
    assert_eq!(encoder.calls, 0);
    assert!(output.inner().units.is_empty(), "pending units are not delivered");
    let error = output
        .transcode_step(&mut encoder, &mut map_error, &input, 2, 0)
        .expect_err("out-of-range empty range fails");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
}

#[test]
fn test_transcode_step_rejects_invalid_progress() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 4);
    let mut encoder = OverreadingProgressEncoder;
    let mut map_error = |_| Error::other("encode error");
    let error = output
        .transcode_step(&mut encoder, &mut map_error, &[1_u32], 0, 1)
        .expect_err("over-read is rejected");
    assert_eq!(error.kind(), ErrorKind::InvalidData);

    let mut encoder = NeedInputEncoder;
    let error = output
        .transcode_step(&mut encoder, &mut map_error, &[1_u32], 0, 1)
        .expect_err("encoder cannot request more input");
    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn test_transcode_step_returns_need_output_without_progress() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 1);
    let mut encoder = AtomicPairEncoder;
    let mut map_error = |_| Error::other("encode error");
    let input = [3_u32, 4];

    let progress = output
        .transcode_step(&mut encoder, &mut map_error, &input, 0, input.len())
        .expect("insufficient output is progress");
    assert_eq!(progress, TranscodeProgress::need_output(crate::nonzero(2), 0, 0));

    output.ensure_spare_capacity(2).expect("larger window can be requested");
    let progress = output
        .transcode_step(&mut encoder, &mut map_error, &input, 0, input.len())
        .expect("retry succeeds");
    assert_eq!(progress, TranscodeProgress::complete(2, 2));
}

#[derive(Debug, Default)]
struct AtomicPairEncoder;

impl Transcoder for AtomicPairEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(1)
    }
    fn reset(&mut self, output: &mut [u16], index: usize) -> Result<usize, Self::Error> {
        codec::TranscodeFailure::ensure_output_index(output.len(), index)?;
        Ok(0)
    }
    fn transcode(
        &mut self,
        input: &[u32],
        index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        let count = (input.len() - index).min(2);
        if output.len() - output_index < count {
            return Ok(TranscodeProgress::need_output(crate::nonzero(count), 0, 0));
        }
        for offset in 0..count {
            output[output_index + offset] = input[index + offset] as u16;
        }
        Ok(TranscodeProgress::complete(count, count))
    }
    fn finish(&mut self, output: &mut [u16], index: usize) -> Result<usize, Self::Error> {
        codec::TranscodeFailure::ensure_output_index(output.len(), index)?;
        Ok(0)
    }
}

impl TranscodeEncoder for AtomicPairEncoder {
    type EncodeError = PairEncodeError;
}

#[test]
fn test_transcode_step_does_not_call_encoder_on_prepare_error() {
    let mut output = TranscodeEncodeOutput::with_capacity(
        UnitOutput {
            fail_write: true,
            ..UnitOutput::default()
        },
        1,
    );
    let mut encoder = CountedEncoder::default();
    let mut map_error = |_| Error::other("encode error");
    unsafe {
        output.advance(1);
    }

    let error = output
        .transcode_step(&mut encoder, &mut map_error, &[1_u32], 0, 1)
        .expect_err("pending delivery fails");

    assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    assert_eq!(encoder.calls, 0);
}

#[derive(Debug, Eq, PartialEq, ThisError)]
#[error("bad boundary input")]
struct BoundaryDomainError;

#[derive(Debug, Default)]
struct BoundaryEncoder {
    encoded: Vec<u8>,
    resets: usize,
}

impl Transcoder for BoundaryEncoder {
    type Input = u8;
    type Output = u8;
    type Error = TranscodeEncodeError<BoundaryDomainError, u8>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn reset(&mut self, _output: &mut [u8], _output_index: usize) -> Result<usize, Self::Error> {
        self.encoded.clear();
        self.resets += 1;
        Ok(0)
    }

    fn transcode(
        &mut self,
        input: &[u8],
        input_index: usize,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        let mut read = 0;
        while input_index + read < input.len() {
            let value = input[input_index + read];
            if value == u8::MAX {
                return Err(TranscodeEncodeError::domain_main(
                    BoundaryDomainError,
                    input_index + read,
                ));
            }
            output[output_index + read] = value;
            self.encoded.push(value);
            read += 1;
        }
        Ok(TranscodeProgress::complete(read, read))
    }

    fn finish(&mut self, _output: &mut [u8], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

impl TranscodeEncoder for BoundaryEncoder {
    type EncodeError = BoundaryDomainError;
}

fn boundary_mapper(error: TranscodeEncodeError<BoundaryDomainError, u8>) -> Error {
    Error::other(error)
}

fn assert_boundary_error(error: &Error) {
    assert_eq!(ErrorKind::Other, error.kind());
    assert!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeEncodeError<BoundaryDomainError, u8>>())
            .and_then(TranscodeEncodeError::domain_ref)
            == Some(&BoundaryDomainError)
    );
}

#[test]
fn test_encode_error_commit_boundary_sync_batch() {
    let mut output = TranscodeEncodeOutput::with_capacity(Cursor::new(Vec::new()), 8);
    let mut encoder = BoundaryEncoder::default();
    let mut map_error = boundary_mapper;
    let (pending, index, _) = output.spare_raw_parts_mut();
    pending[index] = 0x11;
    unsafe {
        output.advance(1);
    }

    let error = output
        .transcode(&mut encoder, &mut map_error, &[0x22, u8::MAX], 0, 2)
        .expect_err("bad second value fails the encoder call");
    assert_boundary_error(&error);
    assert_eq!(&[0x22], encoder.encoded.as_slice());
    output.flush().expect("old committed pending unit flushes");
    assert_eq!(&[0x11], output.inner().get_ref().as_slice());
}

#[test]
fn test_encode_error_commit_boundary_sync_step_and_reset() {
    let mut output = TranscodeEncodeOutput::with_capacity(Cursor::new(Vec::new()), 8);
    let mut encoder = BoundaryEncoder::default();
    let mut map_error = boundary_mapper;
    let (pending, index, _) = output.spare_raw_parts_mut();
    pending[index] = 0x11;
    unsafe {
        output.advance(1);
    }

    let error = output
        .transcode_step(&mut encoder, &mut map_error, &[0x22, u8::MAX], 0, 2)
        .expect_err("bad second value fails the encoder call");
    assert_boundary_error(&error);
    assert_eq!(&[0x22], encoder.encoded.as_slice());
    output
        .reset(&mut encoder, &mut map_error)
        .expect("new stream reset succeeds");
    let progress = output
        .transcode_step(&mut encoder, &mut map_error, &[0x33], 0, 1)
        .expect("new stream value succeeds");
    assert_eq!(TranscodeProgress::complete(1, 1), progress);
    output.flush().expect("only committed units flush");
    assert_eq!(&[0x11, 0x33], output.inner().get_ref().as_slice());
}

#[test]
fn test_encode_error_commit_boundary_sink_failure_keeps_old_pending() {
    let mut output = TranscodeEncodeOutput::with_capacity(
        UnitOutput {
            fail_write: true,
            ..UnitOutput::default()
        },
        1,
    );
    let mut encoder = CountedEncoder::default();
    let mut map_error = |_| Error::other("encoder error");
    let (pending, index, _) = output.spare_raw_parts_mut();
    pending[index] = 0x11;
    unsafe {
        output.advance(1);
    }

    let error = output
        .transcode(&mut encoder, &mut map_error, &[1], 0, 1)
        .expect_err("delivery of the older pending unit fails");
    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert_eq!(0, encoder.calls);
    let (_inner, recovery) = output.into_parts();
    let BufferedOutputRecovery::Indeterminate(pending) = recovery else {
        panic!("non-interrupted sink write failure must retain pending units as indeterminate");
    };
    assert_eq!(&[0x11], pending.readable());
}

#[derive(Debug, Default)]
struct CountedEncoder {
    calls: usize,
}

impl Transcoder for CountedEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(1)
    }
    fn reset(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::Error> {
        codec::TranscodeFailure::ensure_output_index(output.len(), output_index)?;
        Ok(0)
    }
    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        self.calls += 1;
        let mut read = 0;
        while input_index + read < input.len() && output_index + read < output.len() {
            output[output_index + read] = input[input_index + read] as u16;
            read += 1;
        }
        if input_index + read < input.len() {
            Ok(TranscodeProgress::need_output(crate::nonzero(1), read, read))
        } else {
            Ok(TranscodeProgress::complete(read, read))
        }
    }
    fn finish(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::Error> {
        codec::TranscodeFailure::ensure_output_index(output.len(), output_index)?;
        Ok(0)
    }
}

impl TranscodeEncoder for CountedEncoder {
    type EncodeError = PairEncodeError;
}

#[derive(Debug, Default)]
struct HugeEncodeBoundCodec;

impl Codec for HugeEncodeBoundCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = usize::MAX;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], crate::nonzero(1)))
    }

    unsafe fn encode(
        &mut self,
        _value: &u8,
        _output: &mut [u8],
        _output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        unreachable!("allocation failure prevents encoding")
    }
}

fn domain<Value>(error: PairEncodeError) -> TranscodeEncodeError<PairEncodeError, Value> {
    TranscodeEncodeError::domain_main(error, 0)
}

#[derive(Debug, Default)]
struct CompleteEncodeLifecycleCodec {
    state: u8,
}

impl Codec for CompleteEncodeLifecycleCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairEncodeError;
    type EncodeError = PairEncodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_RESET_UNITS: usize = 1;
    const MAX_ENCODE_FINISH_UNITS: usize = 1;

    unsafe fn encode_reset(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::EncodeError> {
        assert_eq!(0, self.state, "encode reset must start each lifecycle");
        output[output_index] = 0xaaaa;
        self.state = 1;
        Ok(1)
    }

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((u32::from(input[input_index]), crate::nonzero(1)))
    }

    unsafe fn encode(
        &mut self,
        value: &u32,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        assert_eq!(1, self.state, "encode must run after reset");
        output[output_index] = *value as u16;
        self.state = 2;
        Ok(1)
    }

    unsafe fn encode_finish(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::EncodeError> {
        assert_eq!(2, self.state, "encode finish must run after encode");
        output[output_index] = 0xbbbb;
        self.state = 0;
        Ok(1)
    }
}

#[derive(Debug, Default)]
struct ResetWidthCodec {
    pre_reset_queries: Cell<usize>,
    reset: bool,
}

impl Codec for ResetWidthCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairEncodeError;
    type EncodeError = PairEncodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    fn encode_len(&self, _value: &u32) -> usize {
        if self.reset {
            2
        } else {
            self.pre_reset_queries.set(self.pre_reset_queries.get() + 1);
            1
        }
    }

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((u32::from(input[input_index]), crate::nonzero(1)))
    }

    unsafe fn encode(
        &mut self,
        value: &u32,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        assert!(self.reset, "encode must observe reset state");
        output[output_index] = *value as u16;
        output[output_index + 1] = (*value >> 16) as u16;
        Ok(2)
    }

    unsafe fn encode_reset(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::EncodeError> {
        self.reset = true;
        Ok(0)
    }

    unsafe fn encode_finish(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::EncodeError> {
        self.reset = false;
        Ok(0)
    }
}

macro_rules! noop_reset {
    ($output:ty) => {
        fn reset(
            &mut self,
            output: &mut [$output],
            output_index: usize,
        ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
            codec::TranscodeFailure::ensure_output_index(output.len(), output_index)?;
            Ok(0)
        }
    };
}

macro_rules! noop_finish {
    ($output:ty) => {
        fn finish(
            &mut self,
            output: &mut [$output],
            output_index: usize,
        ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
            codec::TranscodeFailure::ensure_output_index(output.len(), output_index)?;
            Ok(0)
        }
    };
}

#[derive(Debug, Default)]
struct PairEncoder;

impl Transcoder for PairEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        input_len.checked_mul(2).ok_or(CapacityError::OutputLengthOverflow)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        if output_index > output.len() {
            return Err(domain(PairEncodeError::BadOutputIndex));
        }
        let mut read = 0;
        let mut written = 0;
        while input_index + read < input.len() {
            if input[input_index + read] == u32::MAX {
                return Err(domain(PairEncodeError::BadInputIndex));
            }
            if output_index + written + 2 > output.len() {
                return Ok(TranscodeProgress::need_output(crate::nonzero(2), read, written));
            }
            let value = input[input_index + read];
            output[output_index + written] = (value >> 16) as u16;
            output[output_index + written + 1] = value as u16;
            read += 1;
            written += 2;
        }
        Ok(TranscodeProgress::complete(read, written))
    }

    fn finish(
        &mut self,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct ZeroOutputEncoder;

impl Transcoder for ZeroOutputEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Ok(TranscodeProgress::complete(input.len() - input_index, 0))
    }

    noop_finish!(u16);
}

impl TranscodeEncoder for ZeroOutputEncoder {
    type EncodeError = PairEncodeError;
}

#[derive(Debug, Default)]
struct FinishEncoder {
    finished: bool,
    fail_finish: bool,
    fail_after_finish_write: bool,
    transcode_calls: usize,
    max_finish_queries: Cell<usize>,
    fail_max_finish_output_len: bool,
}

#[derive(Debug, Default)]
struct ResetEncoder {
    reset_calls: usize,
}

impl Transcoder for ResetEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_reset_output_len(&self) -> Result<usize, CapacityError> {
        Ok(1)
    }

    fn reset(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::Error> {
        self.reset_calls += 1;
        output[output_index] = 0xaaaa;
        Ok(1)
    }

    fn transcode(
        &mut self,
        _input: &[u32],
        _input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

impl Transcoder for FinishEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        self.max_finish_queries.set(self.max_finish_queries.get() + 1);
        if self.fail_max_finish_output_len {
            Err(CapacityError::OutputLengthOverflow)
        } else {
            Ok(1)
        }
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        self.transcode_calls += 1;
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        if output_index > output.len() {
            return Err(domain(PairEncodeError::BadOutputIndex));
        }
        if input_index == input.len() {
            return Ok(TranscodeProgress::complete(0, 0));
        }
        if output_index == output.len() {
            return Ok(TranscodeProgress::need_output(crate::nonzero(1), 0, 0));
        }
        output[output_index] = input[input_index] as u16;
        Ok(TranscodeProgress::complete(1, 1))
    }

    fn finish(
        &mut self,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
        if self.fail_finish {
            return Err(domain(PairEncodeError::CapacityOverflow));
        }
        if self.finished {
            return Ok(0);
        }
        if output_index >= output.len() {
            return Err(domain(PairEncodeError::InsufficientOutput {
                output_index,
                required: 1,
                available: 0,
            }));
        }
        output[output_index] = 0xeeee;
        if self.fail_after_finish_write {
            return Err(domain(PairEncodeError::CapacityOverflow));
        }
        self.finished = true;
        Ok(1)
    }
}

#[derive(Debug, Default)]
struct NoIoUnitOutput;

impl Output for NoIoUnitOutput {
    type Item = u16;

    unsafe fn write_unchecked(
        &mut self,
        _input: &[u16],
        _index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        panic!("failed finish must not write to the wrapped output");
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        panic!("failed finish must not flush the wrapped output");
    }
}

#[derive(Debug, Default)]
struct TwoUnitFinishEncoder;

impl Transcoder for TwoUnitFinishEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(2)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
        output[output_index] = 0xaaaa;
        output[output_index + 1] = 0xbbbb;
        Ok(2)
    }
}

#[derive(Debug, Default)]
struct OverreportedFinishEncoder;

impl Transcoder for OverreportedFinishEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(1)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        Ok(TranscodeProgress::complete(input.len() - input_index, 0))
    }

    fn finish(
        &mut self,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
        output[output_index] = 0xaaaa;
        Ok(2)
    }
}

#[derive(Debug, Default)]
struct ZeroWidthFailingFinishEncoder;

impl Transcoder for ZeroWidthFailingFinishEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        if output_index > output.len() {
            return Err(domain(PairEncodeError::BadOutputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
        Err(domain(PairEncodeError::BadInputIndex))
    }
}

#[derive(Debug, Default)]
struct CapacityBoundEncoder;

impl Transcoder for CapacityBoundEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Err(CapacityError::OutputLengthOverflow)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    noop_finish!(u16);
}

#[derive(Clone, Copy, Debug)]
enum FinishFailure {
    InvalidIndex,
    InsufficientOutput,
}

#[derive(Debug)]
struct FailingFinishEncoder {
    failure: FinishFailure,
}

impl Transcoder for FailingFinishEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<usize, TranscodeEncodeError<PairEncodeError, u32>> {
        match self.failure {
            FinishFailure::InvalidIndex => Err(domain(PairEncodeError::InvalidOutputIndex { index: 4, len: 1 })),
            FinishFailure::InsufficientOutput => Err(domain(PairEncodeError::InsufficientOutput {
                output_index: 0,
                required: 2,
                available: 1,
            })),
        }
    }
}

#[derive(Debug, Default)]
struct NeedInputEncoder;

impl Transcoder for NeedInputEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::need_input(crate::nonzero(2), 0, 0))
    }

    noop_finish!(u16);
}

#[derive(Clone, Copy, Debug)]
enum HugeBoundPhase {
    Reset,
    NeedOutput,
    Finish,
}

#[derive(Debug)]
struct HugeBoundEncoder {
    phase: HugeBoundPhase,
}

impl Transcoder for HugeBoundEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(if matches!(self.phase, HugeBoundPhase::NeedOutput) {
            usize::MAX
        } else {
            input_len
        })
    }

    fn max_reset_output_len(&self) -> Result<usize, CapacityError> {
        Ok(match self.phase {
            HugeBoundPhase::Reset => usize::MAX,
            _ => 0,
        })
    }

    fn reset(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::Error> {
        unreachable!("huge reset bound prevents reset")
    }

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        if matches!(self.phase, HugeBoundPhase::NeedOutput) {
            output[output_index] = input[input_index] as u16;
            return Ok(TranscodeProgress::need_output(
                NonZeroUsize::new(usize::MAX).expect("non-zero maximum"),
                1,
                1,
            ));
        }
        Ok(TranscodeProgress::complete(1, 0))
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(match self.phase {
            HugeBoundPhase::Finish => usize::MAX,
            _ => 0,
        })
    }

    fn finish(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::Error> {
        unreachable!("huge finish bound prevents finish")
    }
}

impl TranscodeEncoder for HugeBoundEncoder {
    type EncodeError = PairEncodeError;
}

#[derive(Debug, Default)]
struct NeedOutputAfterReadEncoder;

impl Transcoder for NeedOutputAfterReadEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::need_output(crate::nonzero(1), 1, 0))
    }

    noop_finish!(u16);
}

#[derive(Debug, Default)]
struct NeedOutputAfterWriteEncoder;

impl Transcoder for NeedOutputAfterWriteEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index >= input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        output[output_index] = input[input_index] as u16;
        Ok(TranscodeProgress::need_output(crate::nonzero(1), 1, 1))
    }

    noop_finish!(u16);
}

#[derive(Debug, Default)]
struct NeedOutputAfterReadPastCapacityEncoder;

impl Transcoder for NeedOutputAfterReadPastCapacityEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index >= input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        output[output_index] = input[input_index] as u16;
        Ok(TranscodeProgress::need_output(crate::nonzero(2), 1, 1))
    }

    noop_finish!(u16);
}

#[derive(Debug, Default)]
struct PrefixBeforeReadEncoder {
    emitted_prefix: bool,
}

impl Transcoder for PrefixBeforeReadEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        input_len.checked_add(1).ok_or(CapacityError::OutputLengthOverflow)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        if output_index > output.len() {
            return Err(domain(PairEncodeError::BadOutputIndex));
        }
        if !self.emitted_prefix {
            if output_index == output.len() {
                return Ok(TranscodeProgress::need_output(crate::nonzero(1), 0, 0));
            }
            output[output_index] = 0xaaaa;
            self.emitted_prefix = true;
            return Ok(TranscodeProgress::need_output(crate::nonzero(1), 0, 1));
        }
        if input_index == input.len() {
            return Ok(TranscodeProgress::complete(0, 0));
        }
        if output_index == output.len() {
            return Ok(TranscodeProgress::need_output(crate::nonzero(1), 0, 0));
        }
        output[output_index] = input[input_index] as u16;
        Ok(TranscodeProgress::complete(1, 1))
    }

    noop_finish!(u16);
}

#[derive(Debug, Default)]
struct OverreadingProgressEncoder;

impl Transcoder for OverreadingProgressEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(input.len() + 1, 0))
    }

    noop_finish!(u16);
}

#[derive(Debug, Default)]
struct OverwritingProgressEncoder;

impl Transcoder for OverwritingProgressEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len + 1)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        let available = output.len() - output_index;
        Ok(TranscodeProgress::complete(0, available + 1))
    }

    noop_finish!(u16);
}

#[derive(Debug, Default)]
struct OverflowingNeedOutputEncoder;

impl Transcoder for OverflowingNeedOutputEncoder {
    type Input = u32;
    type Output = u16;
    type Error = TranscodeEncodeError<PairEncodeError, u32>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    noop_reset!(u16);

    fn transcode(
        &mut self,
        input: &[u32],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeEncodeError<PairEncodeError, u32>> {
        if input_index > input.len() {
            return Err(domain(PairEncodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::need_output(crate::nonzero(1), 0, 0))
    }

    noop_finish!(u16);
}

macro_rules! impl_pair_transcode_encoder {
    ($($encoder:ty),+ $(,)?) => {
        $(
            impl TranscodeEncoder for $encoder {
                type EncodeError = PairEncodeError;
            }
        )+
    };
}

impl_pair_transcode_encoder!(
    PairEncoder,
    FinishEncoder,
    TwoUnitFinishEncoder,
    OverreportedFinishEncoder,
    ZeroWidthFailingFinishEncoder,
    CapacityBoundEncoder,
    FailingFinishEncoder,
    NeedInputEncoder,
    NeedOutputAfterWriteEncoder,
    NeedOutputAfterReadPastCapacityEncoder,
    PrefixBeforeReadEncoder,
    OverreadingProgressEncoder,
    OverwritingProgressEncoder,
);

impl_pair_transcode_encoder!(NeedOutputAfterReadEncoder, OverflowingNeedOutputEncoder,);

#[derive(Debug)]
struct FixedCapacityOutput {
    units: Vec<u16>,
    flushed: bool,
    capacity: usize,
}

impl FixedCapacityOutput {
    fn new(capacity: usize) -> Self {
        Self {
            units: Vec::new(),
            flushed: false,
            capacity,
        }
    }
}

impl Output for FixedCapacityOutput {
    type Item = u16;

    unsafe fn write_unchecked(&mut self, input: &[u16], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        if self.units.len() + count > self.capacity {
            return Err(super::internal::transfer_error(Error::new(
                ErrorKind::InvalidInput,
                "fixed output capacity exceeded",
            )));
        }
        self.units.extend_from_slice(&input[index..index + count]);
        Ok(count)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        self.flushed = true;
        Ok(())
    }
}

#[test]
fn test_buffered_encode_output_reset_buffers_prefix_without_flushing() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 1);
    let mut encoder = ResetEncoder::default();
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    output
        .reset(&mut encoder, &mut mapper)
        .expect("reset should buffer its prefix");

    assert_eq!(1, encoder.reset_calls);
    assert!(output.inner().units.is_empty());
    output.flush().expect("flush should deliver the reset prefix");
    assert_eq!(&[0xaaaa], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_exposes_parts_and_debug() {
    let output = UnitOutput::default();
    let output = TranscodeEncodeOutput::with_capacity(output, 3);

    let debug = format!("{output:?}");
    assert!(debug.contains("TranscodeEncodeOutput"));
    assert!(output.inner().units.is_empty());

    let (inner, recovery) = output.into_parts();
    let BufferedOutputRecovery::Pending(pending) = recovery else {
        panic!("unexpected indeterminate recovery");
    };
    assert!(inner.units.is_empty());
    assert!(pending.is_empty());
}

#[test]
fn test_buffered_encode_output_exposes_raw_byte_write_and_seek_adapters() {
    let mut output = TranscodeEncodeOutput::new(Cursor::new(Vec::new()));
    let written = Write::write(&mut output, &[1, 2]).expect("raw unit write should succeed");
    assert_eq!(2, written);
    let written = Write::write(&mut output, &[3, 4]).expect("raw unit write should succeed");
    assert_eq!(2, written);
    assert_eq!(
        1,
        Write::write(&mut output, &[5]).expect("std::io::Write should delegate to raw unit writes")
    );
    Write::write_all(&mut output, &[6, 7]).expect("std::io::Write::write_all should delegate to raw units");
    Write::flush(&mut output).expect("std::io::Write::flush should drain");
    assert_eq!(&[1, 2, 3, 4, 5, 6, 7], output.inner().get_ref().as_slice(),);

    assert_eq!(
        1,
        Seek::seek(&mut output, SeekFrom::Start(1)).expect("std::io::Seek should flush then delegate")
    );
    Write::write_all(&mut output, &[8]).expect("write after seek should update the wrapped cursor");
    output.flush().expect("flush should drain after seek");
    assert_eq!(&[1, 8, 3, 4, 5, 6, 7], output.inner().get_ref().as_slice(),);
}

#[test]
fn test_buffered_encode_output_writes_one_codec_value() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 2);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::Success);

    output
        .write_encoded_with(&mut codec, &0x1234_5678, map_codec_error)
        .expect("one codec value should encode into the output buffer");
    output.flush().expect("encoded units should flush");

    assert_eq!(&[0x5678, 0x1234], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_returns_zero_for_zero_count() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let written =
        encode_with(&mut output, &mut encoder, &[0x0001_0002], 0, 0).expect("zero-count write should be a no-op");

    assert_eq!(0, written);
    assert!(output.inner().units.is_empty());
}

#[test]
fn test_buffered_encode_output_transcode_respects_input_range() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 4);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let written = output
        .transcode(&mut encoder, &mut mapper, &[0x0001_0002], 0, 1)
        .expect("checked encode should accept a valid input range");

    output.flush().expect("flush should drain encoded units");

    assert_eq!(1, written);
    assert_eq!(&[1, 2], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_transcode_accepts_nonzero_input_index() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 2);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let written = output
        .transcode(&mut encoder, &mut mapper, &[0, 0x0003_0004, 0], 1, 1)
        .expect("a valid nonzero source index should be encoded");
    output.flush().expect("flush should deliver encoded units");

    assert_eq!(1, written);
    assert_eq!(&[3, 4], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_accepts_zero_output_encoder() {
    let output = UnitOutput::default();
    let mut encoder = ZeroOutputEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 0);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    assert_eq!(1, output.transcode(&mut encoder, &mut mapper, &[7], 0, 1).unwrap());
    assert!(output.inner().units.is_empty());
}

#[test]
fn test_buffered_encode_output_transcode_rejects_invalid_input_range() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 4);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let error = output
        .transcode(&mut encoder, &mut mapper, &[0x0001_0002], 1, 1)
        .expect_err("invalid input range should be rejected before encoding");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert_eq!("encode input range exceeds source buffer", error.to_string(),);
}

#[test]
fn test_buffered_encode_output_encodes_and_flushes_units() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let written = encode_with(&mut output, &mut encoder, &[0x0001_0002, 0x0003_0004], 0, 2)
        .expect("encoding should accept both values");
    assert_eq!(2, written);

    output.flush().expect("flush should drain buffered units");

    assert_eq!(&[1, 2, 3, 4], output.inner().units.as_slice());
    assert!(output.inner().flushed);
}

#[test]
fn test_buffered_encode_output_delivers_before_accepting_next_full_batch() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 2);
    let (buffer, _, _) = output.spare_raw_parts_mut();
    let capacity = buffer.len();
    let written =
        encode_with(&mut output, &mut encoder, &[0x0001_0002], 0, 1).expect("first value should fill the unit buffer");
    assert_eq!(1, written);
    assert!(output.inner().units.is_empty());
    let written = encode_with(&mut output, &mut encoder, &[0x0003_0004], 0, 1)
        .expect("second value should flush the full buffer first");
    assert_eq!(1, written);
    assert_eq!(&[1, 2], output.inner().units.as_slice());
    for value in 2..1000 {
        encode_with(&mut output, &mut encoder, &[value], 0, 1).expect("each full batch should be accepted");
        let (buffer, _, _) = output.spare_raw_parts_mut();
        assert_eq!(capacity, buffer.len());
    }

    output.flush().expect("flush should drain buffered units");
    assert_eq!(2000, output.inner().units.len());
}

#[test]
fn test_buffered_encode_output_reports_delivery_error_before_consuming_next_batch() {
    let output = FixedCapacityOutput::new(0);
    let mut encoder = FinishEncoder::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let written = output
        .transcode(&mut encoder, &mut mapper, &[0x1234], 0, 1)
        .expect("first value should remain pending in the internal buffer");
    assert_eq!(1, written);
    assert_eq!(1, encoder.transcode_calls);
    assert_eq!(0, output.spare_capacity());

    let error = output
        .transcode(&mut encoder, &mut mapper, &[0x5678], 0, 1)
        .expect_err("the next batch must be rejected before consuming its source");
    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert!(error.to_string().contains("fixed output capacity exceeded"));
    assert_eq!(1, encoder.transcode_calls);
}

#[test]
fn test_buffered_encode_output_reserves_the_complete_operation_bound() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    assert_eq!(1, encode_with(&mut output, &mut encoder, &[0x0001_0002], 0, 1).unwrap());
}

#[test]
fn test_buffered_encode_output_reserves_and_consumes_a_batch_larger_than_capacity() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let input = [0x0001_0002, 0x0003_0004, 0x0005_0006];

    assert_eq!(
        3,
        encode_with(&mut output, &mut encoder, &input, 0, input.len()).unwrap()
    );
    assert!(output.inner().units.is_empty());
    let (buffer, initialized_len, capacity) = output.spare_raw_parts_mut();
    assert_eq!(6, initialized_len);
    assert!(buffer.len() >= 6);
    assert!(initialized_len + capacity >= 6);

    output.flush().unwrap();
    assert_eq!([1, 2, 3, 4, 5, 6], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_rejects_satisfied_need_output_after_consuming_input() {
    let output = UnitOutput::default();
    let mut encoder = NeedOutputAfterReadEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let error = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1)
        .expect_err("NeedOutput with available space violates progress");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("reported required"));
}

#[test]
fn test_buffered_encode_output_reports_transcoder_errors_as_io_errors() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let input = [u32::MAX];
    let error =
        encode_with(&mut output, &mut encoder, &input, 0, 1).expect_err("encoder error should be mapped to I/O error");

    assert_eq!(ErrorKind::InvalidData, error.kind());
}

#[test]
fn test_buffered_encode_output_rejects_need_input_status() {
    let output = UnitOutput::default();
    let mut encoder = NeedInputEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let error = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1)
        .expect_err("encoder NeedInput status should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("violated the TranscodeEncoder contract"));
}

#[test]
fn test_buffered_encode_output_rejects_overreported_read_progress() {
    let output = UnitOutput::default();
    let mut encoder = OverreadingProgressEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let error = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1)
        .expect_err("overreported input progress should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("consumed"));
    assert!(error.to_string().contains("only"));
}

#[test]
fn test_buffered_encode_output_rejects_overreported_write_progress() {
    let output = UnitOutput::default();
    let mut encoder = OverwritingProgressEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let error = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1)
        .expect_err("overreported output progress should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("wrote"));
    assert!(error.to_string().contains("output slots"));
}

#[test]
fn test_buffered_encode_output_rejects_satisfied_overflowing_need_output() {
    let output = UnitOutput::default();
    let mut encoder = OverflowingNeedOutputEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let error = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1)
        .expect_err("satisfied NeedOutput requirement should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("reported required"));
}

#[test]
fn test_buffered_encode_output_flush_does_not_finish_encoder() {
    let output = UnitOutput::default();
    let mut encoder = FinishEncoder::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let written = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1).expect("encoding should accept the value");
    assert_eq!(1, written);

    output.flush().expect("flush should only drain buffered units");
    assert_eq!(&[0x1234], output.inner().units.as_slice());

    finish_with(&mut output, &mut encoder).expect("finish should write encoder trailer");
    assert_eq!(&[0x1234, 0xeeee], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_finish_writes_and_flushes() {
    let output = UnitOutput::default();
    let mut encoder = FinishEncoder::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);

    assert_eq!(Ok(1), encoder.max_finish_output_len());
    finish_with(&mut output, &mut encoder).expect("finish should write trailer and flush");

    assert_eq!(&[0xeeee], output.inner().units.as_slice());
    assert!(output.inner().flushed);
    assert_eq!(Ok(1), encoder.max_finish_output_len());
    output.flush().expect("explicit flush should be harmless after finish");
    assert_eq!(&[0xeeee], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_finish_to_buffer_defers_delivery() {
    let output = UnitOutput {
        fail_write: true,
        ..UnitOutput::default()
    };
    let mut encoder = FinishEncoder::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 0);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    output
        .finish_to_buffer(&mut encoder, &mut mapper)
        .expect("finish should retain the encoder trailer");

    let (inner, recovery) = output.into_parts();
    let BufferedOutputRecovery::Pending(pending) = recovery else {
        panic!("finish_to_buffer must not attempt output I/O");
    };
    assert!(inner.units.is_empty());
    assert!(!inner.flushed);
    assert_eq!(&[0xeeee], pending.readable());
}

#[test]
fn test_finish_to_buffer_keeps_failed_trailer_uncommitted() {
    let mut output = TranscodeEncodeOutput::with_capacity(NoIoUnitOutput, 1);
    let mut encoder = FinishEncoder {
        fail_after_finish_write: true,
        ..FinishEncoder::default()
    };
    let mut map_error = |error: TranscodeEncodeError<PairEncodeError, u32>| {
        assert!(matches!(error.domain_ref(), Some(PairEncodeError::CapacityOverflow)));
        Error::other("trailer rejected")
    };

    let progress = output
        .transcode(&mut encoder, &mut map_error, &[0x1234], 0, 1)
        .expect("input should fill the output buffer");
    assert_eq!(progress, 1);
    assert_eq!(output.spare_capacity(), 0);

    let error = output
        .finish_to_buffer(&mut encoder, &mut map_error)
        .expect_err("the encoder should fail after writing its trailer");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!("trailer rejected", error.to_string());

    let (_, recovery) = output.into_parts();
    let BufferedOutputRecovery::Pending(pending) = recovery else {
        panic!("failed finish must retain pending output without I/O");
    };
    assert_eq!(&[0x1234], pending.readable());
}

#[test]
fn test_finish_keeps_pending_without_delivery_on_encoder_error() {
    let mut output = TranscodeEncodeOutput::with_capacity(NoIoUnitOutput, 1);
    let mut encoder = FinishEncoder {
        fail_after_finish_write: true,
        ..FinishEncoder::default()
    };
    let mut map_error = |error: TranscodeEncodeError<PairEncodeError, u32>| {
        assert!(matches!(error.domain_ref(), Some(PairEncodeError::CapacityOverflow)));
        Error::other("trailer rejected")
    };
    let written = output
        .transcode(&mut encoder, &mut map_error, &[0x1234], 0, 1)
        .expect("input should fill the output buffer");
    assert_eq!(written, 1);
    assert_eq!(output.spare_capacity(), 0);

    let error = output
        .finish(&mut encoder, &mut map_error)
        .expect_err("the encoder should fail after writing its trailer");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!("trailer rejected", error.to_string());

    let (_, recovery) = output.into_parts();
    let BufferedOutputRecovery::Pending(pending) = recovery else {
        panic!("failed finish must retain pending output without I/O");
    };
    assert_eq!(&[0x1234], pending.readable());
}

#[test]
fn test_finish_to_buffer_rejects_pending_bound_overflow() {
    let mut output = TranscodeEncodeOutput::with_capacity(NoIoUnitOutput, 1);
    let mut transcode_encoder = FinishEncoder::default();
    let mut map_error: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let progress = output
        .transcode(&mut transcode_encoder, &mut map_error, &[0x1234], 0, 1)
        .expect("input should fill the output buffer");
    assert_eq!(progress, 1);
    assert_eq!(output.spare_capacity(), 0);

    let mut finish_encoder = HugeBoundEncoder {
        phase: HugeBoundPhase::Finish,
    };
    let error = output
        .finish_to_buffer(&mut finish_encoder, &mut |_| {
            panic!("capacity overflow must bypass the mapper")
        })
        .expect_err("pending length plus finish bound must reject overflow");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(matches!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<CapacityError>()),
        Some(CapacityError::OutputLengthOverflow)
    ));

    let (_, recovery) = output.into_parts();
    let BufferedOutputRecovery::Pending(pending) = recovery else {
        panic!("overflow must retain pending output without I/O");
    };
    assert_eq!(&[0x1234], pending.readable());
}

#[test]
fn test_buffered_encode_output_finish_to_buffer_full_pending_defers_delivery() {
    let output = UnitOutput {
        fail_write: true,
        ..UnitOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let mut encoder = FinishEncoder::default();
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let written =
        encode_with(&mut output, &mut encoder, &[0x1234], 0, 1).expect("encoding should fill the output buffer");
    assert_eq!(written, 1);
    assert_eq!(output.spare_capacity(), 0);
    assert!(output.inner().units.is_empty());
    assert!(!output.inner().flushed);

    output
        .finish_to_buffer(&mut encoder, &mut mapper)
        .expect("finish should append its trailer without delivering pending units");

    let (inner, recovery) = output.into_parts();
    let BufferedOutputRecovery::Pending(pending) = recovery else {
        panic!("finish_to_buffer must preserve the full output buffer without delivery");
    };
    assert_eq!(&[0x1234, 0xeeee], pending.readable());
    assert!(inner.units.is_empty());
    assert!(!inner.flushed);
}

#[test]
fn test_finish_delivery_error_retries_flush_without_repeating_trailer() {
    let inner = FinishErrorOutput {
        fail_once: true,
        ..FinishErrorOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 3);
    let mut encoder = TrailerEncoder::default();
    let mut mapper = |_| Error::other("trailer encoder error");

    let error = output
        .finish(&mut encoder, &mut mapper)
        .expect_err("the first exact sink error should be returned");

    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!(
        1, encoder.finish_calls,
        "finish invokes the encoder once before delivery"
    );
    assert_eq!(
        &[0xeeee],
        output.inner().units.as_slice(),
        "the sink confirms only its prefix"
    );
    output.flush().expect("retry only the retained trailer suffix");
    assert_eq!(&[0xeeee, 0xbeef, 0xdead], output.inner().units.as_slice());
    assert_eq!(
        1, encoder.finish_calls,
        "flush must not invoke encoder finalization again"
    );
}

#[test]
fn test_finish_delegate_flush_error_retries_without_rewriting_trailer() {
    let inner = FinishFlushErrorOutput::default();
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 3);
    let mut encoder = TrailerEncoder::default();
    let mut mapper = |_| Error::other("trailer encoder error");

    let error = output
        .finish(&mut encoder, &mut mapper)
        .expect_err("the first downstream flush error should be returned");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("flush failure should retain its transfer diagnostics");
    assert!(matches!(transfer, qubit_io::TransferError::Flush { .. }));
    assert_eq!(TransferProgress::Exact(3), transfer.progress());
    let raw_error = transfer
        .raw_io_error()
        .expect("flush failure should retain its raw I/O diagnostic");
    assert_eq!(ErrorKind::BrokenPipe, raw_error.kind());
    assert_eq!("scripted finish flush error", raw_error.to_string());
    assert_eq!(&[0xeeee, 0xbeef, 0xdead], output.inner().units.as_slice());
    assert_eq!(1, output.inner().write_calls);
    assert_eq!(1, output.inner().flush_calls);
    assert_eq!(1, encoder.finish_calls);

    output
        .flush()
        .expect("retry should flush without rewriting the trailer");

    assert_eq!(&[0xeeee, 0xbeef, 0xdead], output.inner().units.as_slice());
    assert_eq!(1, output.inner().write_calls);
    assert_eq!(2, output.inner().flush_calls);
    assert_eq!(1, encoder.finish_calls);
}

#[derive(Debug, Default)]
struct FinishFlushErrorOutput {
    units: Vec<u16>,
    write_calls: usize,
    flush_calls: usize,
}

impl Output for FinishFlushErrorOutput {
    type Item = u16;

    unsafe fn write_unchecked(&mut self, input: &[u16], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        self.write_calls += 1;
        self.units.extend_from_slice(&input[index..index + count]);
        Ok(count)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        self.flush_calls += 1;
        if self.flush_calls == 1 {
            return Err(qubit_io::TransferError::from_io(
                Error::new(ErrorKind::BrokenPipe, "scripted finish flush error"),
                qubit_io::TransferProgress::Exact(0),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct FinishErrorOutput {
    units: Vec<u16>,
    fail_once: bool,
}

impl Output for FinishErrorOutput {
    type Item = u16;

    unsafe fn write_unchecked(&mut self, input: &[u16], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        if self.fail_once {
            self.fail_once = false;
            let delivered = count.min(1);
            self.units.extend_from_slice(&input[index..index + delivered]);
            return Err(qubit_io::TransferError::from_io(
                Error::other("scripted finish delivery error"),
                qubit_io::TransferProgress::Exact(delivered),
            ));
        }
        self.units.extend_from_slice(&input[index..index + count]);
        Ok(count)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Ok(())
    }
}

#[derive(Debug, Default)]
struct TrailerEncoder {
    finish_calls: usize,
}

impl Transcoder for TrailerEncoder {
    type Input = ();
    type Output = u16;
    type Error = TranscodeEncodeError<(), ()>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(3)
    }

    fn reset(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }

    fn transcode(
        &mut self,
        _input: &[()],
        input_index: usize,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Ok(TranscodeProgress::complete(input_index, 0))
    }

    fn finish(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::Error> {
        self.finish_calls += 1;
        output[output_index..output_index + 3].copy_from_slice(&[0xeeee, 0xbeef, 0xdead]);
        Ok(3)
    }
}

#[test]
fn test_finish_to_buffer_returns_error_for_indeterminate_output() {
    let output = UnitOutput {
        fail_write: true,
        ..UnitOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let (units, index, _) = output.spare_raw_parts_mut();
    units[index] = 0x11;
    // SAFETY: The spare unit above was initialized.
    unsafe { output.advance(1) };
    let latched_flush_error = output.flush().expect_err("sink fails");
    assert_eq!(ErrorKind::BrokenPipe, latched_flush_error.kind());
    let latched_transfer = latched_flush_error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("flush failure should retain transfer diagnostics");
    assert!(
        matches!(latched_transfer, qubit_io::TransferError::Io { cause, progress: TransferProgress::AtLeast(0) } if cause.kind() == ErrorKind::BrokenPipe)
    );
    let original_fault = latched_transfer
        .raw_io_error()
        .expect("flush failure should retain its raw I/O diagnostic");
    assert_eq!(ErrorKind::BrokenPipe, original_fault.kind());
    assert_eq!("output write failure", original_fault.to_string());

    let mut encoder = FinishEncoder {
        fail_max_finish_output_len: true,
        ..FinishEncoder::default()
    };
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;
    let result = catch_unwind(AssertUnwindSafe(|| output.finish_to_buffer(&mut encoder, &mut mapper)));
    let error = result
        .expect("indeterminate finish must return an error, not panic")
        .expect_err("must reject indeterminate recovery");
    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("recovery error should retain its transfer payload");
    assert!(matches!(transfer, qubit_io::TransferError::RecoveryRequired { .. }));
    assert_eq!(TransferProgress::Exact(0), transfer.progress());
    let cause = transfer
        .recovery_cause()
        .expect("latched failure should be the recovery cause");
    assert_eq!(latched_transfer.kind(), cause.kind());
    assert_eq!(latched_transfer.progress(), cause.progress());
    assert_eq!(ErrorKind::BrokenPipe, cause.kind());
    assert_eq!(TransferProgress::AtLeast(0), cause.progress());
    let original_fault = latched_transfer
        .raw_io_error()
        .expect("flush failure should retain its raw I/O diagnostic");
    let recovery_fault = cause
        .raw_io_error()
        .expect("recovery cause should retain its raw I/O diagnostic");
    assert_eq!(original_fault.kind(), recovery_fault.kind());
    assert_eq!(original_fault.to_string(), recovery_fault.to_string());
    assert_eq!(
        0,
        encoder.max_finish_queries.get(),
        "recovery check must precede capacity query"
    );
    assert!(!encoder.finished, "encoder.finish must not run");

    let (_inner, recovery) = output.into_parts();
    let BufferedOutputRecovery::Indeterminate(pending) = recovery else {
        panic!("failed sink output must remain indeterminate");
    };
    assert_eq!(&[0x11], pending.readable());
}

#[test]
fn test_finish_returns_error_for_indeterminate_output() {
    let output = UnitOutput {
        fail_write: true,
        ..UnitOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let (units, index, _) = output.spare_raw_parts_mut();
    units[index] = 0x11;
    // SAFETY: The spare unit above was initialized.
    unsafe { output.advance(1) };
    let latched_flush_error = output.flush().expect_err("sink fails");
    assert_eq!(ErrorKind::BrokenPipe, latched_flush_error.kind());
    let latched_transfer = latched_flush_error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("flush failure should retain transfer diagnostics");
    assert!(
        matches!(latched_transfer, qubit_io::TransferError::Io { cause, progress: TransferProgress::AtLeast(0) } if cause.kind() == ErrorKind::BrokenPipe)
    );
    let original_fault = latched_transfer
        .raw_io_error()
        .expect("flush failure should retain its raw I/O diagnostic");
    assert_eq!(ErrorKind::BrokenPipe, original_fault.kind());
    assert_eq!("output write failure", original_fault.to_string());

    let mut encoder = FinishEncoder {
        fail_max_finish_output_len: true,
        ..FinishEncoder::default()
    };
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;
    let result = catch_unwind(AssertUnwindSafe(|| output.finish(&mut encoder, &mut mapper)));
    let error = result
        .expect("indeterminate finish must return an error, not panic")
        .expect_err("must reject indeterminate recovery");
    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("recovery error should retain its transfer payload");
    assert!(matches!(transfer, qubit_io::TransferError::RecoveryRequired { .. }));
    assert_eq!(TransferProgress::Exact(0), transfer.progress());
    let cause = transfer
        .recovery_cause()
        .expect("latched failure should be the recovery cause");
    assert_eq!(latched_transfer.kind(), cause.kind());
    assert_eq!(latched_transfer.progress(), cause.progress());
    assert_eq!(ErrorKind::BrokenPipe, cause.kind());
    assert_eq!(TransferProgress::AtLeast(0), cause.progress());
    let original_fault = latched_transfer
        .raw_io_error()
        .expect("flush failure should retain its raw I/O diagnostic");
    let recovery_fault = cause
        .raw_io_error()
        .expect("recovery cause should retain its raw I/O diagnostic");
    assert_eq!(original_fault.kind(), recovery_fault.kind());
    assert_eq!(original_fault.to_string(), recovery_fault.to_string());
    assert_eq!(
        0,
        encoder.max_finish_queries.get(),
        "recovery check must precede capacity query"
    );
    assert!(!encoder.finished, "encoder.finish must not run");

    let (_inner, recovery) = output.into_parts();
    let BufferedOutputRecovery::Indeterminate(pending) = recovery else {
        panic!("failed sink output must remain indeterminate");
    };
    assert_eq!(&[0x11], pending.readable());
}

#[test]
#[should_panic(expected = "finish wrote beyond its bound")]
fn test_buffered_encode_output_finish_panics_when_encoder_overreports_bound() {
    let output = UnitOutput::default();
    let mut encoder = OverreportedFinishEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let _ = output.finish(&mut encoder, &mut mapper);
}

#[test]
fn test_buffered_encode_output_maps_finish_capacity_bound_error() {
    let output = UnitOutput::default();
    let mut encoder = CapacityBoundEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);

    let error =
        finish_with(&mut output, &mut encoder).expect_err("finish bound overflow should be mapped to I/O error");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("output length overflow"));
}

#[test]
fn test_buffered_encode_output_maps_finish_failure_variants() {
    let output = UnitOutput::default();
    let mut encoder = FinishEncoder {
        fail_finish: true,
        ..FinishEncoder::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);
    let error = finish_with(&mut output, &mut encoder).expect_err("finish capacity failure should be mapped to I/O");
    assert_eq!(ErrorKind::InvalidData, error.kind());

    for failure in [FinishFailure::InvalidIndex, FinishFailure::InsufficientOutput] {
        let output = UnitOutput::default();
        let mut encoder = FailingFinishEncoder { failure };
        let mut output = TranscodeEncodeOutput::with_capacity(output, 3);

        let error = finish_with(&mut output, &mut encoder).expect_err("finish failure should be mapped to I/O error");

        assert_eq!(ErrorKind::InvalidData, error.kind());
    }
}

#[test]
fn test_buffered_encode_output_finish_delegates_zero_width_finish() {
    let output = UnitOutput::default();
    let mut encoder = ZeroWidthFailingFinishEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 3);

    let error = finish_with(&mut output, &mut encoder).expect_err("zero-width finish errors should not be skipped");
    assert_eq!(ErrorKind::InvalidData, error.kind());
}

#[test]
fn test_buffered_encode_output_takes_encoder_per_call() {
    let output = UnitOutput::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 4);
    let mut first_encoder = PairEncoder;
    let mut second_encoder = PairEncoder;
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;
    let first = output
        .transcode(&mut first_encoder, &mut mapper, &[0x0001_0002], 0, 1)
        .expect("first encoder should write one value");
    let second = output
        .transcode(&mut second_encoder, &mut mapper, &[0x0003_0004], 0, 1)
        .expect("second encoder should reuse the same buffer");

    output.flush().expect("flush should drain buffered units");

    assert_eq!(1, first);
    assert_eq!(1, second);
    assert_eq!(&[1, 2, 3, 4], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_exposes_spare_buffer_api() {
    let output = UnitOutput::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 4);

    assert!(output.spare_capacity() >= 4);

    let (units, index, available) = output.spare_raw_parts_mut();
    assert!(available >= 4);
    units[index] = 0x00aa;
    units[index + 1] = 0x00bb;
    // SAFETY: Two initialized units were written inside the reserved spare
    // range.
    unsafe {
        output.advance(2);
    }
    output
        .ensure_spare_capacity(2)
        .expect("spare capacity should remain available");
    output.flush().expect("flush should drain spare units");
    assert_eq!(&[0x00aa, 0x00bb], output.inner().units.as_slice());
}

/// Verifies that an impossible spare-capacity request is mapped to I/O.
#[test]
fn test_buffered_encode_output_maps_spare_allocation_failure() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 1);

    let error = output
        .ensure_spare_capacity(usize::MAX)
        .expect_err("an impossible allocation should fail");

    assert_eq!(ErrorKind::OutOfMemory, error.kind());
}

#[test]
fn test_buffered_encode_output_transcode_flushes_when_spare_is_empty() {
    let output = UnitOutput::default();
    let mut encoder = PairEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 2);
    let first =
        encode_with(&mut output, &mut encoder, &[0x0001_0002], 0, 1).expect("first value should fill the spare buffer");
    assert_eq!(1, first);
    assert_eq!(0, output.spare_capacity());
    let second = encode_with(&mut output, &mut encoder, &[0x0003_0004], 0, 1)
        .expect("second value should flush before encoding");
    assert_eq!(1, second);
    output.flush().expect("flush should drain buffered units");
    assert_eq!(&[1, 2, 3, 4], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_rejects_satisfied_partial_need_output_progress() {
    let output = UnitOutput::default();
    let mut encoder = NeedOutputAfterWriteEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let error = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1)
        .expect_err("NeedOutput with already sufficient spare capacity is invalid progress");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("encoder output bound was insufficient"));
    assert_eq!(
        0,
        output.spare_raw_parts_mut().1,
        "rejected output must remain uncommitted"
    );
    assert!(output.inner().units.is_empty());
}

#[test]
fn test_buffered_encode_output_rejects_post_read_need_output_beyond_bound() {
    let output = UnitOutput::default();
    let mut encoder = NeedOutputAfterReadPastCapacityEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 2);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;
    let (pending, index, _) = output.spare_raw_parts_mut();
    pending[index] = 0x7777;
    // SAFETY: The earlier pending unit was initialized in the spare window.
    unsafe { output.advance(1) };

    let error = output
        .transcode(&mut encoder, &mut mapper, &[0x1234], 0, 1)
        .expect_err("NeedOutput beyond the complete output bound must be rejected");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("encoder output bound was insufficient"));
    let (_, recovery) = output.into_parts();
    let BufferedOutputRecovery::Pending(pending) = recovery else {
        panic!("rejected batch should leave determinate output");
    };
    assert_eq!(
        &[0x7777],
        pending.readable(),
        "older output remains pending while rejected units stay uncommitted"
    );
}

#[test]
fn test_buffered_encode_output_retries_after_need_output_without_reading() {
    let output = UnitOutput::default();
    let mut encoder = PrefixBeforeReadEncoder::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let error = encode_with(&mut output, &mut encoder, &[0x1234], 0, 1)
        .expect_err("NeedOutput while the reserved batch bound has enough space is invalid");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("reported required"));
    assert!(output.inner().units.is_empty());

    output
        .flush()
        .expect("flush should remain harmless without committed units");
    assert!(output.inner().units.is_empty());
}

#[test]
fn test_buffered_encode_output_finish_reports_spare_capacity_error() {
    let output = FixedCapacityOutput::new(0);
    let mut encoder = FinishEncoder::default();
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    let error = output
        .finish(&mut encoder, &mut mapper)
        .expect_err("finish should report spare-capacity errors");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
}

#[test]
fn test_buffered_encode_output_finish_grows_for_required_spare_capacity() {
    let output = UnitOutput::default();
    let mut encoder = TwoUnitFinishEncoder;
    let mut output = TranscodeEncodeOutput::with_capacity(output, 1);
    let mut mapper: fn(TranscodeEncodeError<PairEncodeError, u32>) -> Error = map_error;

    output
        .finish(&mut encoder, &mut mapper)
        .expect("finish should grow and reserve its full bound before writing");

    assert_eq!(2, output.inner().units.len());
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScriptedEncodeMode {
    Success,
    Reject,
    EncodeError,
    FinishError,
    ExactLenExceedsBound,
}

#[derive(Debug)]
struct ScriptedEncodeCodec {
    mode: ScriptedEncodeMode,
}

impl ScriptedEncodeCodec {
    fn new(mode: ScriptedEncodeMode) -> Self {
        Self { mode }
    }
}

impl Codec for ScriptedEncodeCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairEncodeError;
    type EncodeError = PairEncodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_RESET_UNITS: usize = 1;
    const MAX_ENCODE_FINISH_UNITS: usize = 1;

    fn can_encode_value(&self, _value: &u32) -> bool {
        self.mode != ScriptedEncodeMode::Reject
    }

    fn encode_len(&self, _value: &u32) -> usize {
        match self.mode {
            ScriptedEncodeMode::ExactLenExceedsBound => 4,
            _ => 2,
        }
    }

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((u32::from(input[input_index]), crate::nonzero(1)))
    }

    unsafe fn encode(
        &mut self,
        value: &u32,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        if self.mode == ScriptedEncodeMode::EncodeError {
            return Err(PairEncodeError::BadOutputIndex);
        }
        output[output_index] = *value as u16;
        output[output_index + 1] = (*value >> 16) as u16;
        Ok(2)
    }

    unsafe fn encode_reset(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::EncodeError> {
        Ok(0)
    }

    unsafe fn encode_finish(&mut self, _output: &mut [u16], _output_index: usize) -> Result<usize, Self::EncodeError> {
        if self.mode == ScriptedEncodeMode::FinishError {
            return Err(PairEncodeError::BadInputIndex);
        }
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct ZeroWriteOutput;

impl Output for ZeroWriteOutput {
    type Item = u8;

    unsafe fn write_unchecked(
        &mut self,
        _input: &[u8],
        _index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        Ok(0)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Ok(())
    }
}

#[test]
fn test_buffered_encode_output_write_encoded_grows_persistent_buffer() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 0);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::Success);

    output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .expect("large value should grow the persistent buffer");
    output.flush().expect("encoded units should flush");

    assert_eq!(&[0x0002, 0x0001], output.inner().units.as_slice());
    assert!(output.spare_capacity() >= 2);
}

#[test]
fn test_buffered_encode_output_maps_codec_bound_allocation_failure() {
    let mut output = TranscodeEncodeOutput::with_capacity(Vec::<u8>::new(), 1);
    let mut codec = HugeEncodeBoundCodec;
    let error = output
        .write_encoded_with(&mut codec, &1, |_| Error::other("codec error"))
        .expect_err("an impossible codec bound must fail allocation");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());
}

#[test]
fn test_buffered_encode_output_maps_lifecycle_allocation_failures() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 1);
    let mut reset_encoder = HugeBoundEncoder {
        phase: HugeBoundPhase::Reset,
    };
    let error = output
        .reset(&mut reset_encoder, &mut map_error)
        .expect_err("reset allocation failure must be mapped");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());

    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 1);
    let mut transcode_encoder = HugeBoundEncoder {
        phase: HugeBoundPhase::NeedOutput,
    };
    let error = output
        .transcode(&mut transcode_encoder, &mut map_error, &[1], 0, 1)
        .expect_err("required output allocation failure must be mapped");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());

    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 1);
    let mut finish_encoder = HugeBoundEncoder {
        phase: HugeBoundPhase::Finish,
    };
    let error = output
        .finish(&mut finish_encoder, &mut map_error)
        .expect_err("finish allocation failure must be mapped");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());
}

#[test]
fn test_buffered_encode_output_write_encoded_runs_complete_lifecycle() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 3);
    let mut codec = CompleteEncodeLifecycleCodec::default();

    output
        .write_encoded_with(&mut codec, &0x1234, map_codec_error)
        .expect("first value should complete its encode lifecycle");
    output
        .write_encoded_with(&mut codec, &0x5678, map_codec_error)
        .expect("second value should start a fresh encode lifecycle");
    output.flush().expect("encoded units should flush");

    assert_eq!(
        &[0xaaaa, 0x1234, 0xbbbb, 0xaaaa, 0x5678, 0xbbbb],
        output.inner().units.as_slice(),
    );
}

/// Verifies that buffered complete encoding sizes values after codec reset.
#[test]
fn test_write_encoded_with_queries_width_after_reset() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 2);
    let mut codec = ResetWidthCodec::default();

    output
        .write_encoded_with(&mut codec, &0x1234_5678, map_codec_error)
        .expect("reset-state width should fit the reserved codec bound");
    output.flush().expect("encoded units should flush");

    assert_eq!(&[0x5678, 0x1234], output.inner().units.as_slice());
    assert_eq!(0, codec.pre_reset_queries.get());
}

#[test]
fn test_buffered_encode_output_write_encoded_maps_domain_error() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 4);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::EncodeError);

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .expect_err("domain encode failure should be mapped");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad output index", error.to_string());
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LifecycleErrorPhase {
    Reset,
    Main,
    Finish,
}

#[derive(Debug, Eq, PartialEq, ThisError)]
#[error("marker error {0}")]
struct MarkerError(u8);

#[derive(Debug)]
struct FailingLifecycleCodec {
    phase: Option<LifecycleErrorPhase>,
    reset_calls: usize,
    main_calls: usize,
    finish_calls: usize,
}

impl FailingLifecycleCodec {
    fn new(phase: Option<LifecycleErrorPhase>) -> Self {
        Self {
            phase,
            reset_calls: 0,
            main_calls: 0,
            finish_calls: 0,
        }
    }
}

impl Codec for FailingLifecycleCodec {
    type Value = u16;
    type Unit = u16;
    type DecodeError = MarkerError;
    type EncodeError = MarkerError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_RESET_UNITS: usize = 1;
    const MAX_ENCODE_FINISH_UNITS: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u16, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], crate::nonzero(1)))
    }

    unsafe fn encode_reset(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::EncodeError> {
        self.reset_calls += 1;
        if self.phase == Some(LifecycleErrorPhase::Reset) {
            return Err(MarkerError(7));
        }
        output[output_index] = 0xa001;
        Ok(1)
    }

    unsafe fn encode(
        &mut self,
        value: &u16,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        self.main_calls += 1;
        if self.phase == Some(LifecycleErrorPhase::Main) {
            output[output_index] = 0xa002;
            return Err(MarkerError(7));
        }
        output[output_index] = *value;
        Ok(1)
    }

    unsafe fn encode_finish(&mut self, output: &mut [u16], output_index: usize) -> Result<usize, Self::EncodeError> {
        self.finish_calls += 1;
        if self.phase == Some(LifecycleErrorPhase::Finish) {
            output[output_index] = 0xa003;
            return Err(MarkerError(7));
        }
        output[output_index] = 0xa004;
        Ok(1)
    }
}

#[test]
fn test_write_encoded_error_preserves_phase_and_mapped_source() {
    for phase in [
        LifecycleErrorPhase::Reset,
        LifecycleErrorPhase::Main,
        LifecycleErrorPhase::Finish,
    ] {
        let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 16);
        let mut codec = FailingLifecycleCodec::new(Some(phase));
        let mut mapper_calls = 0;
        let error = output
            .write_encoded_with(&mut codec, &0x1234, |_| {
                mapper_calls += 1;
                Error::new(ErrorKind::PermissionDenied, MarkerError(7))
            })
            .expect_err("configured lifecycle phase must fail");

        assert_eq!(1, mapper_calls);
        assert_eq!(ErrorKind::PermissionDenied, error.kind());
        let context = error
            .get_ref()
            .and_then(|value| value.downcast_ref::<TranscodeDomainError<Error>>())
            .expect("codec phase must survive I/O mapping");
        assert_eq!(
            Some(&MarkerError(7)),
            context
                .source()
                .get_ref()
                .and_then(|value| value.downcast_ref::<MarkerError>()),
        );
        match (phase, context) {
            (LifecycleErrorPhase::Reset, TranscodeDomainError::Reset { .. }) => {
                assert_eq!((1, 0, 0), (codec.reset_calls, codec.main_calls, codec.finish_calls));
            }
            (
                LifecycleErrorPhase::Main,
                TranscodeDomainError::Main {
                    input_index,
                    input_consumed,
                    ..
                },
            ) => {
                assert_eq!(0, *input_index);
                assert_eq!(None, *input_consumed);
                assert_eq!((1, 1, 0), (codec.reset_calls, codec.main_calls, codec.finish_calls));
            }
            (LifecycleErrorPhase::Finish, TranscodeDomainError::Finish { .. }) => {
                assert_eq!((1, 1, 1), (codec.reset_calls, codec.main_calls, codec.finish_calls));
            }
            _ => panic!("reported lifecycle phase must match the failing hook"),
        }
    }
}

#[test]
fn test_write_encoded_error_retains_mapped_os_error() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 8);
    let mut codec = FailingLifecycleCodec::new(Some(LifecycleErrorPhase::Main));
    let error = output
        .write_encoded_with(&mut codec, &0x1234, |_| Error::from_raw_os_error(13))
        .expect_err("main encode must fail");
    assert_eq!(Error::from_raw_os_error(13).kind(), error.kind());
    assert_eq!(None, error.raw_os_error());
    let context = error
        .get_ref()
        .and_then(|value| value.downcast_ref::<TranscodeDomainError<Error>>())
        .expect("phase wrapper must retain mapped OS error");
    assert_eq!(Some(13), context.source().raw_os_error());
}

#[test]
fn test_write_encoded_failure_does_not_commit_current_spare() {
    let expected_old = [0xa001, 0x1234, 0xa004];
    for phase in [
        LifecycleErrorPhase::Reset,
        LifecycleErrorPhase::Main,
        LifecycleErrorPhase::Finish,
    ] {
        let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 16);
        let mut success_codec = FailingLifecycleCodec::new(None);
        output
            .write_encoded_with(&mut success_codec, &0x1234, |_| Error::other("unused"))
            .expect("old value buffers successfully");
        let mut failing_codec = FailingLifecycleCodec::new(Some(phase));
        let error = output
            .write_encoded_with(&mut failing_codec, &0x5678, |_| Error::other("codec failure"))
            .expect_err("current value must fail");
        assert_eq!(ErrorKind::Other, error.kind());
        output.flush().expect("only prior pending output should flush");
        assert_eq!(expected_old, output.inner().units.as_slice());
    }
}

#[test]
fn test_write_encoded_failure_keeps_previously_delivered_prefix() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 4);
    let mut success_codec = FailingLifecycleCodec::new(None);
    output
        .write_encoded_with(&mut success_codec, &0x1234, |_| Error::other("unused"))
        .expect("old value buffers successfully");
    let mut failing_codec = FailingLifecycleCodec::new(Some(LifecycleErrorPhase::Finish));
    let error = output
        .write_encoded_with(&mut failing_codec, &0x5678, |_| Error::other("codec failure"))
        .expect_err("finish must fail after old prefix delivery");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!(&[0xa001, 0x1234, 0xa004], output.inner().units.as_slice());
    assert_eq!(4, output.spare_capacity());
    output.flush().expect("no uncommitted current output remains");
    assert_eq!(&[0xa001, 0x1234, 0xa004], output.inner().units.as_slice());
}

#[test]
fn test_buffered_encode_output_write_encoded_reports_unencodable() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 4);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::Reject);

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .expect_err("unencodable values should be rejected");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert_eq!("codec cannot encode value", error.to_string());
}

#[test]
fn test_buffered_encode_output_write_all_reports_write_zero() {
    let mut output = TranscodeEncodeOutput::with_capacity(ZeroWriteOutput, 0);

    let error = Write::write_all(&mut output, &[1, 2, 3]).expect_err("zero-length writes should surface WriteZero");

    assert_eq!(ErrorKind::WriteZero, error.kind());
}

#[test]
fn test_write_all_preserves_aggregate_progress_before_write_zero() {
    let inner = ScriptedByteOutput::new([Ok(1), Ok(0)]);
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);

    let error = Write::write_all(&mut output, b"abc").expect_err("zero progress after a short write must fail");

    assert_eq!(ErrorKind::WriteZero, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("structured WriteZero should remain available");
    assert_eq!(qubit_io::TransferProgress::Exact(1), transfer.progress());
    assert_eq!(b"a", output.inner().received.as_slice());
    assert_eq!(2, output.inner().calls);
}

#[test]
fn test_raw_write_returns_available_prefix_and_empty_write_is_noop() {
    let mut output = TranscodeEncodeOutput::with_capacity(Cursor::new(Vec::new()), 1);
    assert_eq!(1, Write::write(&mut output, &[1, 2, 3]).unwrap());
    assert_eq!(0, Write::write(&mut output, &[]).unwrap());
    assert_eq!(0, output.spare_capacity());
    output.flush().unwrap();
    assert_eq!(&[1], output.inner().get_ref().as_slice());

    let mut zero_capacity = TranscodeEncodeOutput::with_capacity(Cursor::new(Vec::new()), 0);
    assert_eq!(1, Write::write(&mut zero_capacity, &[4, 5]).unwrap());
    let (buffer, index, _) = zero_capacity.spare_raw_parts_mut();
    assert!(!buffer.is_empty());
    assert_eq!(1, index);
}

#[derive(Debug)]
struct ScriptedByteOutput {
    steps: VecDeque<Result<usize, ErrorKind>>,
    received: Vec<u8>,
    calls: usize,
}

impl ScriptedByteOutput {
    fn new(steps: impl IntoIterator<Item = Result<usize, ErrorKind>>) -> Self {
        Self {
            steps: steps.into_iter().collect(),
            received: Vec::new(),
            calls: 0,
        }
    }
}

impl Output for ScriptedByteOutput {
    type Item = u8;

    unsafe fn write_unchecked(&mut self, input: &[u8], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        self.calls += 1;
        let result = self.steps.pop_front().unwrap_or(Ok(count));
        let written = match result {
            Ok(written) => written,
            Err(kind) => {
                let error = Error::new(kind, "scripted byte output error");
                let progress = if kind == ErrorKind::Interrupted {
                    qubit_io::TransferProgress::Exact(0)
                } else {
                    qubit_io::TransferProgress::AtLeast(0)
                };
                return Err(qubit_io::TransferError::from_io(error, progress));
            }
        };
        assert!(written <= count);
        self.received.extend_from_slice(&input[index..index + written]);
        Ok(written)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Ok(())
    }
}

#[test]
fn test_buffered_encode_output_write_all_retries_interrupted_direct_write() {
    let inner = ScriptedByteOutput::new([Err(ErrorKind::Interrupted), Ok(3)]);
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);

    Write::write_all(&mut output, b"abc").expect("interrupted direct write should be retried");

    assert_eq!(b"abc", output.inner().received.as_slice());
    assert_eq!(2, output.inner().calls);
}

const SOURCE_CALL_LIMIT: usize = 256;

#[derive(Debug)]
struct SelfLoopWriteSource {
    calls: Arc<AtomicUsize>,
}

impl Display for SelfLoopWriteSource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str("self-loop write source")
    }
}

impl StdError for SelfLoopWriteSource {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        let calls = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(calls <= SOURCE_CALL_LIMIT, "source traversal must stay bounded");
        Some(self)
    }
}

#[derive(Debug)]
struct FiniteWriteSource(Option<Box<dyn StdError + Send + Sync>>);

impl Display for FiniteWriteSource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str("finite write source chain")
    }
}

impl StdError for FiniteWriteSource {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.as_deref().map(|source| source as &(dyn StdError + 'static))
    }
}

fn interrupted_write_transfer(node_count: usize) -> qubit_io::TransferError {
    let mut source: Option<Box<dyn StdError + Send + Sync>> = None;
    for _ in 0..node_count {
        source = Some(Box::new(FiniteWriteSource(source)));
    }
    qubit_io::TransferError::from_io(
        Error::new(ErrorKind::Interrupted, source.expect("chain has at least one node")),
        qubit_io::TransferProgress::Exact(0),
    )
}

#[derive(Debug)]
struct OneShotErrorByteOutput {
    error: Option<qubit_io::TransferError>,
    received: Vec<u8>,
    calls: usize,
}

impl Output for OneShotErrorByteOutput {
    type Item = u8;

    unsafe fn write_unchecked(&mut self, input: &[u8], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        self.calls += 1;
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        self.received.extend_from_slice(&input[index..index + count]);
        Ok(count)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Ok(())
    }
}

#[test]
fn test_write_all_bounds_cyclic_interrupted_source_chain() {
    let source_calls = Arc::new(AtomicUsize::new(0));
    let transfer = qubit_io::TransferError::from_io(
        Error::new(
            ErrorKind::Interrupted,
            SelfLoopWriteSource {
                calls: Arc::clone(&source_calls),
            },
        ),
        qubit_io::TransferProgress::Exact(0),
    );
    let inner = OneShotErrorByteOutput {
        error: Some(transfer),
        received: Vec::new(),
        calls: 0,
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);

    let error = Write::write_all(&mut output, b"x").expect_err("cyclic cause must not be retried");
    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
        .expect("original structured transfer error should remain directly available");
    assert!(matches!(
        transfer,
        qubit_io::TransferError::Io { cause, progress: qubit_io::TransferProgress::Exact(0) }
            if cause.kind() == ErrorKind::Interrupted
    ));
    let inner = output.inner();
    assert_eq!(1, inner.calls);
    assert!(inner.received.is_empty());
    assert!(source_calls.load(Ordering::SeqCst) < SOURCE_CALL_LIMIT);
}

#[test]
fn test_write_all_retries_exact_scan_boundary_and_rejects_one_more_node() {
    for node_count in [64, 65] {
        let inner = OneShotErrorByteOutput {
            error: Some(interrupted_write_transfer(node_count)),
            received: Vec::new(),
            calls: 0,
        };
        let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);
        let result = Write::write_all(&mut output, b"x");
        if node_count == 64 {
            result.expect("a chain ending at the dependency budget is retryable");
            assert_eq!(b"x", output.inner().received.as_slice());
            assert_eq!(2, output.inner().calls);
        } else {
            let error = result.expect_err("a chain beyond the budget is conservatively rejected");
            assert_eq!(ErrorKind::Other, error.kind());
            let transfer = error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
                .expect("original structured transfer error should remain directly available");
            assert!(matches!(
                transfer,
                qubit_io::TransferError::Io { cause, progress: qubit_io::TransferProgress::Exact(0) }
                    if cause.kind() == ErrorKind::Interrupted
            ));
            assert_eq!(1, output.inner().calls);
            assert!(output.inner().received.is_empty());
        }
    }
}

#[test]
fn test_buffered_encode_output_write_all_retries_interrupted_after_short_write() {
    let inner = ScriptedByteOutput::new([Ok(1), Err(ErrorKind::Interrupted), Ok(2)]);
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);

    Write::write_all(&mut output, b"abc").expect("short write followed by interruption should complete");

    assert_eq!(b"abc", output.inner().received.as_slice());
    assert_eq!(3, output.inner().calls);
}

#[derive(Debug)]
struct InterruptedProgressByteOutput {
    progress: qubit_io::TransferProgress,
    recovery_required: bool,
    bytes: Vec<u8>,
    calls: usize,
}

impl Output for InterruptedProgressByteOutput {
    type Item = u8;

    unsafe fn write_unchecked(
        &mut self,
        _input: &[u8],
        _index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        self.calls += 1;
        let cause = Arc::new(qubit_io::TransferError::from_io(
            Error::from(ErrorKind::Interrupted),
            self.progress,
        ));
        Err(if self.recovery_required {
            qubit_io::TransferError::recovery_required(cause)
        } else {
            Arc::try_unwrap(cause).expect("the direct error has one owner")
        })
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Ok(())
    }
}

#[test]
fn test_write_all_does_not_retry_interrupted_errors_with_progress_or_recovery() {
    for (progress, recovery_required) in [
        (qubit_io::TransferProgress::AtLeast(0), false),
        (qubit_io::TransferProgress::AtLeast(0), true),
    ] {
        let inner = InterruptedProgressByteOutput {
            progress,
            recovery_required,
            bytes: Vec::new(),
            calls: 0,
        };
        let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);
        let error = Write::write_all(&mut output, b"x").expect_err("dangerous interruption must be returned");
        assert_eq!(ErrorKind::Other, error.kind());
        let transfer = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
            .expect("structured interrupted failure must remain available");
        assert_eq!(ErrorKind::Interrupted, transfer.kind());
        let original = transfer.recovery_cause().unwrap_or(transfer);
        assert_eq!(progress, original.progress());
        assert_eq!(recovery_required, transfer.recovery_cause().is_some());
        assert_eq!(1, output.inner().calls, "unsafe interruption must not be replayed");
        if !recovery_required {
            let next_error = Write::write(&mut output, b"y")
                .expect_err("indeterminate output must require recovery on the next write");
            assert_eq!(ErrorKind::Other, next_error.kind());
            let next_transfer = next_error
                .get_ref()
                .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
                .expect("structured recovery requirement should remain available");
            assert_eq!(ErrorKind::Interrupted, next_transfer.kind());
            let cause = next_transfer
                .recovery_cause()
                .expect("the original interrupted failure should explain recovery");
            assert_eq!(ErrorKind::Interrupted, cause.kind());
            assert_eq!(progress, cause.progress());
            assert_eq!(1, output.inner().calls, "recovery check must not reach the sink");
        }
        assert!(output.inner().bytes.is_empty());
    }
}

#[test]
fn test_write_all_old_pending_interruption_is_drain_with_zero_current_progress() {
    let inner = InterruptedProgressByteOutput {
        progress: qubit_io::TransferProgress::AtLeast(0),
        recovery_required: false,
        bytes: Vec::new(),
        calls: 0,
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);
    assert_eq!(1, Write::write(&mut output, b"o").unwrap());

    let error = Write::write_all(&mut output, b"n").expect_err("old pending delivery must fail first");

    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("structured old-delivery failure should remain available");
    assert!(matches!(transfer, qubit_io::TransferError::Drain { .. }));
    assert_eq!(qubit_io::TransferProgress::Exact(0), transfer.progress());
    assert_eq!(Some(ErrorKind::Interrupted), transfer.raw_io_error().map(Error::kind));
    let qubit_io::TransferError::Drain { cause, .. } = transfer else {
        unreachable!("the outer error was checked as a drain");
    };
    assert_eq!(qubit_io::TransferProgress::AtLeast(0), cause.progress());
    assert!(output.inner().bytes.is_empty());
    assert_eq!(
        1,
        output.inner().calls,
        "only the old pending delivery reached the sink"
    );
}

#[test]
fn test_buffered_encode_output_write_all_preserves_prefix_on_error_after_short_write() {
    let inner = ScriptedByteOutput::new([Ok(1), Err(ErrorKind::Other)]);
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);

    let error = Write::write_all(&mut output, b"abc").expect_err("non-interrupted error should be returned");

    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("structured aggregate progress should remain available");
    assert_eq!(qubit_io::TransferProgress::AtLeast(1), transfer.progress());
    assert_eq!(b"a", output.inner().received.as_slice());
    assert_eq!(2, output.inner().calls);
}

#[test]
fn test_raw_write_does_not_accept_input_until_older_pending_is_recovered() {
    let mut output = TranscodeEncodeOutput::with_capacity(
        ExactPartialErrorOutput {
            fail_once: true,
            fail_kind: Some(ErrorKind::Interrupted),
            ..ExactPartialErrorOutput::default()
        },
        1,
    );
    output.ensure_spare_capacity(3).unwrap();
    assert_eq!(3, Write::write(&mut output, b"old").unwrap());

    let error = Write::write(&mut output, b"new").expect_err("old pending delivery fails first");
    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .unwrap()
        .downcast_ref::<qubit_io::TransferError>()
        .unwrap();
    assert_eq!(qubit_io::TransferProgress::Exact(2), transfer.progress());
    assert_eq!(b"ol", output.inner().bytes.as_slice());
    assert_eq!(1, output.inner().calls);

    Write::write_all(&mut output, b"new").expect("retry reconciles old suffix before accepting current input");
    output.flush().unwrap();
    assert_eq!(b"oldnew", output.inner().bytes.as_slice());
}

#[test]
fn test_trait_flush_does_not_expose_interrupted_for_partial_pending_delivery() {
    let inner = ExactPartialErrorOutput {
        fail_once: true,
        fail_kind: Some(ErrorKind::Interrupted),
        fail_progress: Some(qubit_io::TransferProgress::AtLeast(0)),
        ..ExactPartialErrorOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 4);
    assert_eq!(4, Write::write(&mut output, b"data").unwrap());

    let error = Write::flush(&mut output).expect_err("partial interrupted drain must not be retryable");

    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("structured drain error should remain available");
    assert_eq!(ErrorKind::Interrupted, transfer.kind());
    assert_eq!(qubit_io::TransferProgress::AtLeast(0), transfer.progress());
    assert_eq!(1, output.inner().calls);
    assert_eq!(b"da", output.inner().bytes.as_slice());
}

#[test]
fn test_sync_mirror_flush_requires_recovery() {
    let mut output = TranscodeEncodeOutput::with_capacity(
        ExactPartialErrorOutput {
            mirror_once: true,
            ..ExactPartialErrorOutput::default()
        },
        4,
    );
    assert_eq!(4, Write::write(&mut output, b"data").unwrap());
    assert_eq!(0, output.inner().calls, "buffered write must not reach the sink");

    let error = Write::flush(&mut output).expect_err("mixed mirror progress must require recovery");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("structured mirror error should remain available");
    let mirror = match transfer {
        qubit_io::TransferError::Drain { cause, .. } => cause.as_ref(),
        other => other,
    };
    assert_eq!(qubit_io::TransferProgress::Exact(2), mirror.progress());
    assert_eq!(Some(qubit_io::TransferProgress::AtLeast(0)), mirror.mirrored_progress());
    let branch = mirror.branch_error().expect("mirror branch error");
    assert_eq!(ErrorKind::InvalidData, branch.kind());
    assert_eq!(qubit_io::TransferProgress::AtLeast(0), branch.progress());
    assert_eq!(
        "unique mirrored branch diagnostic",
        branch.raw_io_error().unwrap().to_string()
    );
    assert_eq!(b"da", output.inner().bytes.as_slice());
    assert_eq!(1, output.inner().calls);
    assert_eq!(0, output.inner().flushes);

    assert_eq!(
        ErrorKind::InvalidData,
        Write::write(&mut output, b"x")
            .expect_err("latched indeterminate output must reject new bytes")
            .kind()
    );
    assert_eq!(b"da", output.inner().bytes.as_slice());
    assert_eq!(1, output.inner().calls);
    assert_eq!(0, output.inner().flushes);

    let (inner, recovery) = output.into_parts();
    let BufferedOutputRecovery::Indeterminate(pending) = recovery else {
        panic!("mixed mirror progress must preserve indeterminate pending output");
    };
    assert_eq!(b"ta", pending.readable());
    assert_eq!(b"da", inner.bytes.as_slice());
    assert_eq!(1, inner.calls, "decomposition must not retry sink delivery");
    assert_eq!(0, inner.flushes, "decomposition must not flush the sink");
}

#[test]
fn test_raw_write_does_not_replay_indeterminate_old_pending_or_accept_new_input() {
    let mut output = TranscodeEncodeOutput::with_capacity(
        ExactPartialErrorOutput {
            fail_once: true,
            fail_progress: Some(qubit_io::TransferProgress::AtLeast(2)),
            ..ExactPartialErrorOutput::default()
        },
        1,
    );
    output.ensure_spare_capacity(3).unwrap();
    assert_eq!(3, Write::write(&mut output, b"old").unwrap());

    assert_eq!(
        ErrorKind::Other,
        Write::write(&mut output, b"new")
            .expect_err("old pending delivery becomes indeterminate")
            .kind(),
    );
    assert_eq!(b"ol", output.inner().bytes.as_slice());
    assert_eq!(
        ErrorKind::Other,
        Write::write(&mut output, b"new")
            .expect_err("indeterminate output must block writes")
            .kind(),
    );
    assert_eq!(
        b"ol",
        output.inner().bytes.as_slice(),
        "indeterminate prefix must not be replayed"
    );

    let (_, recovery) = output.into_parts();
    let BufferedOutputRecovery::Indeterminate(pending) = recovery else {
        panic!("sink error must retain indeterminate pending output");
    };
    assert_eq!(b"d", pending.readable());
}

#[derive(Debug, Default)]
struct ExactPartialErrorOutput {
    bytes: Vec<u8>,
    fail_once: bool,
    mirror_once: bool,
    fail_kind: Option<ErrorKind>,
    fail_progress: Option<qubit_io::TransferProgress>,
    calls: usize,
    flushes: usize,
}

impl Output for ExactPartialErrorOutput {
    type Item = u8;

    unsafe fn write_unchecked(&mut self, input: &[u8], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        self.calls += 1;
        if self.mirror_once {
            self.mirror_once = false;
            let delivered = count.min(2);
            self.bytes.extend_from_slice(&input[index..index + delivered]);
            return Err(qubit_io::TransferError::mirror(
                None,
                Some(qubit_io::TransferError::from_io(
                    Error::new(ErrorKind::InvalidData, "unique mirrored branch diagnostic"),
                    qubit_io::TransferProgress::AtLeast(0),
                )),
                qubit_io::TransferProgress::Exact(delivered),
                qubit_io::TransferProgress::AtLeast(0),
            )
            .expect("mirror must contain a failure"));
        }
        if self.fail_once {
            self.fail_once = false;
            let delivered = count.min(2);
            self.bytes.extend_from_slice(&input[index..index + delivered]);
            return Err(qubit_io::TransferError::from_io(
                Error::new(self.fail_kind.unwrap_or(ErrorKind::Other), "partial sink failure"),
                self.fail_progress
                    .unwrap_or(qubit_io::TransferProgress::Exact(delivered)),
            ));
        }
        self.bytes.extend_from_slice(&input[index..index + count]);
        Ok(count)
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn test_raw_write_error_preserves_structured_source_and_exact_partial_suffix() {
    let mut output = TranscodeEncodeOutput::with_capacity(
        ExactPartialErrorOutput {
            fail_once: true,
            ..ExactPartialErrorOutput::default()
        },
        8,
    );
    Write::write(&mut output, b"abcd").expect("raw bytes should be buffered");

    let error = output
        .flush()
        .expect_err("the first sink call reports a partial failure");
    assert_eq!(ErrorKind::Other, error.kind());
    let transfer = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<qubit_io::TransferError>())
        .expect("std::io::Error should retain TransferError as its source");
    assert_eq!(qubit_io::TransferProgress::Exact(2), transfer.progress());
    assert_eq!(Some(ErrorKind::Other), transfer.raw_io_error().map(Error::kind));
    assert_eq!(b"ab", output.inner().bytes.as_slice());
    output
        .flush()
        .expect("only the confirmed undelivered suffix should be retried");
    assert_eq!(b"abcd", output.inner().bytes.as_slice());
    assert_eq!(2, output.inner().calls);
}

#[test]
fn test_buffered_encode_output_write_all_empty_input_does_not_call_output() {
    let inner = ScriptedByteOutput::new([]);
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 1);

    Write::write_all(&mut output, &[]).expect("empty input should succeed");

    assert_eq!(0, output.inner().calls);
    assert!(output.inner().received.is_empty());
}

#[derive(Debug, Default)]
struct OverflowEncodeBoundCodec;

impl Codec for OverflowEncodeBoundCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairEncodeError;
    type EncodeError = PairEncodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_RESET_UNITS: usize = usize::MAX;
    const MAX_ENCODE_FINISH_UNITS: usize = usize::MAX;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((u32::from(input[input_index]), crate::nonzero(1)))
    }

    unsafe fn encode(
        &mut self,
        _value: &u32,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        Ok(2)
    }
}

#[derive(Debug)]
struct BrokenPipeByteOutput;

impl Output for BrokenPipeByteOutput {
    type Item = u8;

    unsafe fn write_unchecked(
        &mut self,
        _input: &[u8],
        _index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        Err(super::internal::transfer_error(Error::new(
            ErrorKind::BrokenPipe,
            "byte output failure",
        )))
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Err(super::internal::transfer_error(Error::new(
            ErrorKind::BrokenPipe,
            "byte output flush failure",
        )))
    }
}

#[test]
fn test_buffered_encode_output_write_encoded_reports_output_bound_overflow() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 4);
    let mut codec = OverflowEncodeBoundCodec;

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .expect_err("encode bound overflow should be mapped to invalid input");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert_eq!("codec output bound overflow", error.to_string());
}

#[test]
#[should_panic(expected = "Codec::encode_len exceeded Codec::MAX_ENCODE_UNITS_PER_VALUE")]
fn test_buffered_encode_output_write_encoded_rejects_width_beyond_bound() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 4);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::ExactLenExceedsBound);

    let _ = output.write_encoded_with(&mut codec, &0x0001_0002, panic_codec_error);
}

#[test]
#[should_panic(expected = "Codec::encode_len exceeded Codec::MAX_ENCODE_UNITS_PER_VALUE")]
fn test_buffered_encode_output_write_encoded_rejects_width_beyond_bound_via_scratch() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 0);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::ExactLenExceedsBound);

    let _ = output.write_encoded_with(&mut codec, &0x0001_0002, panic_codec_error);
}

#[test]
fn test_buffered_encode_output_write_encoded_propagates_non_capacity_spare_errors() {
    let inner = UnitOutput {
        fail_write: true,
        fail_flush: true,
        ..UnitOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 0);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::Success);

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .and_then(|()| output.flush())
        .expect_err("buffer flush errors should propagate");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_encode_output_write_encoded_scratch_propagates_flush_errors() {
    let inner = UnitOutput {
        fail_flush: true,
        ..UnitOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 0);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::Success);

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .and_then(|()| output.flush())
        .expect_err("persistent-buffer flush should propagate flush failures");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_encode_output_write_encoded_scratch_propagates_write_errors() {
    let inner = UnitOutput {
        fail_write: true,
        ..UnitOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 0);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::Success);

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .and_then(|()| output.flush())
        .expect_err("persistent-buffer flush should propagate write failures");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_encode_output_write_encoded_maps_domain_error_via_scratch() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 0);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::EncodeError);

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .expect_err("scratch encode should map domain failures");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad output index", error.to_string());
}

#[test]
fn test_buffered_encode_output_write_encoded_maps_finish_error_via_scratch() {
    let mut output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 0);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::FinishError);

    let error = output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .expect_err("scratch encode should map finish failures");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec finish error: bad input index", error.to_string());
}

#[test]
fn test_buffered_encode_output_write_all_propagates_write_errors() {
    let mut output = TranscodeEncodeOutput::with_capacity(BrokenPipeByteOutput, 1);

    let error = Write::write_all(&mut output, &[1, 2]).expect_err("write_all should propagate output write errors");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_encode_output_write_encoded_reports_delivery_error_before_encoding() {
    let inner = UnitOutput {
        fail_write: true,
        fail_flush: true,
        ..UnitOutput::default()
    };
    let mut output = TranscodeEncodeOutput::with_capacity(inner, 4);
    let mut codec = ScriptedEncodeCodec::new(ScriptedEncodeMode::Success);

    output
        .write_encoded_with(&mut codec, &0x0001_0002, map_codec_error)
        .expect("first value should leave less than one complete bound");
    assert_eq!(2, output.spare_capacity());

    let error = output
        .write_encoded_with(&mut codec, &0x0003_0004, map_codec_error)
        .expect_err("the next value must report a delivery error before encoding");
    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_encode_output_debug_shows_wrapped_output() {
    let output = TranscodeEncodeOutput::with_capacity(UnitOutput::default(), 2);
    let debug = format!("{output:?}");

    assert!(debug.contains("TranscodeEncodeOutput"));
    assert!(debug.contains("output"));
}

#[derive(Default)]
struct PanicOutput {
    bytes: Vec<u8>,
}

impl Output for PanicOutput {
    type Item = u8;

    unsafe fn write_unchecked(&mut self, input: &[u8], index: usize, count: usize) -> qubit_io::TransferResult<usize> {
        let committed = count.min(1);
        self.bytes.extend_from_slice(&input[index..index + committed]);
        panic!("scripted output panic after committing a prefix");
    }

    fn flush(&mut self) -> qubit_io::TransferResult<()> {
        Ok(())
    }
}

#[test]
fn test_into_parts_preserves_indeterminate_after_inner_write_panics() {
    let mut output = TranscodeEncodeOutput::new(PanicOutput::default());
    Write::write_all(&mut output, b"buffered").expect("bytes should be buffered");
    let result = catch_unwind(AssertUnwindSafe(|| Write::flush(&mut output)));
    assert!(result.is_err());

    let (inner, recovery) = output.into_parts();
    assert_eq!(b"b", inner.bytes.as_slice());
    assert!(matches!(recovery, BufferedOutputRecovery::Indeterminate(_)));
}
