// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================

use core::fmt::Display;
use core::fmt::Formatter;
use core::fmt::Result as FmtResult;
use core::num::NonZeroUsize;
use std::collections::VecDeque;
use std::error::Error as StdError;
use std::io::Cursor;
use std::io::Error;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Result as IoResult;
use std::io::Seek;
use std::io::SeekFrom;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use qubit_codec as codec;
use qubit_codec::CapacityError;
use qubit_codec::Codec;
use qubit_codec::CodecTranscodeDecoder;
use qubit_codec::DecodeFailure;
use qubit_codec::TranscodeDecodeError;
use qubit_codec::TranscodeDecodeInput;
use qubit_codec::TranscodeDomainError;
use qubit_codec::TranscodeProgress;
use qubit_codec::Transcoder;
use qubit_io as io_crate;
use qubit_io::Input;

#[test]
fn test_try_with_capacity_allocates_decode_buffer() {
    let input =
        TranscodeDecodeInput::try_with_capacity(Cursor::new(vec![1_u8]), 1).expect("decode buffer should allocate");

    assert!(input.capacity() >= 1);
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
enum PairDecodeError {
    #[error("bad input index")]
    BadInputIndex,
    #[error("bad output index")]
    BadOutputIndex,
    #[error("invalid output index {index} for output length {len}")]
    InvalidOutputIndex { index: usize, len: usize },
    #[error("insufficient output at index {output_index}: required {required}, available {available}")]
    InsufficientOutput {
        output_index: usize,
        required: usize,
        available: usize,
    },
    #[error("capacity overflow")]
    CapacityOverflow,
}

fn domain(error: PairDecodeError) -> TranscodeDecodeError<PairDecodeError> {
    TranscodeDecodeError::domain_main(error, 0)
}

#[derive(Debug, Default)]
struct EofRetryDecoder {
    eof_seen: bool,
    calls: Vec<&'static str>,
}

impl Transcoder for EofRetryDecoder {
    type Input = u8;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, len: usize) -> Result<usize, CapacityError> {
        len.checked_mul(2).ok_or(CapacityError::OutputLengthOverflow)
    }

    fn reset(&mut self, _output: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        self.eof_seen = false;
        self.calls.clear();
        Ok(0)
    }

    fn transcode(
        &mut self,
        input: &[u8],
        index: usize,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        self.calls.push("ordinary");
        if self.eof_seen {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        if input[index..] == [7, 8] {
            output[output_index..output_index + 2].copy_from_slice(&[7, 8]);
            return Ok(TranscodeProgress::complete(2, 2));
        }
        if input[index..] == [8] {
            output[output_index] = 8;
            return Ok(TranscodeProgress::complete(1, 1));
        }
        assert_eq!(&input[index..], &[7]);
        Ok(TranscodeProgress::need_input(crate::nonzero(2), 0, 0))
    }

    fn transcode_eof(
        &mut self,
        input: &[u8],
        index: usize,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        self.calls.push("eof");
        self.eof_seen = true;
        if index == input.len() {
            return Ok(TranscodeProgress::complete(0, 0));
        }
        assert_eq!(&input[index..], &[7]);
        if output.len() - output_index < 2 {
            return Ok(TranscodeProgress::need_output(crate::nonzero(2), 0, 0));
        }
        output[output_index..output_index + 2].copy_from_slice(&[7, 8]);
        Ok(TranscodeProgress::complete(1, 2))
    }

    fn finish(&mut self, _output: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[test]
fn test_eof_tail_explicit_steps_support_retry() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    decoder.reset(&mut [], 0).expect("reset decoder");
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert!(input.fill_until(1).expect("buffer the final unit"));
    assert_eq!(
        Some(TranscodeProgress::need_input(crate::nonzero(2), 0, 0)),
        input
            .transcode_step(&mut decoder, &mut mapper, &mut output, 1, 1)
            .unwrap(),
    );
    assert!(!input.fill_until(2).expect("establish EOF"));
    assert_eq!(
        TranscodeProgress::need_output(crate::nonzero(2), 0, 0),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 1, 1)
            .unwrap(),
    );
    assert_eq!(input.unread(), &[7]);
    assert_eq!(
        TranscodeProgress::complete(1, 2),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 1, 2)
            .unwrap(),
    );
    assert_eq!(output, [99, 7, 8, 99]);
    assert_eq!(input.unread_len(), 0);
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof"]);
    assert_eq!(decoder.finish(&mut [], 0).unwrap(), 0);
}

#[test]
fn test_eof_tail_batch_retries_eof_without_ordinary_decode() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    decoder.reset(&mut [], 0).expect("reset decoder");
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 1).unwrap(),
        0,
    );
    assert_eq!(input.unread(), &[7]);
    assert_eq!(output, [99; 4]);
    assert_eq!(
        input
            .transcode(&mut decoder, &mut mapper, &mut output, 1, 2)
            .expect("batch must resume EOF after output backpressure"),
        2,
    );
    assert_eq!(output, [99, 7, 8, 99]);
    assert_eq!(input.unread_len(), 0);
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof"]);
    assert_eq!(decoder.finish(&mut [], 0).unwrap(), 0);
}

fn start_eof_backpressure<I>(input: &mut TranscodeDecodeInput<I>, decoder: &mut EofRetryDecoder)
where
    I: Input<Item = u8>,
{
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    decoder.reset(&mut [], 0).expect("reset decoder");
    assert_eq!(input.transcode(decoder, &mut mapper, &mut output, 1, 1).unwrap(), 0);
    assert_eq!(input.unread(), &[7]);
}

#[test]
fn test_eof_tail_repeated_output_backpressure() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 1).unwrap(),
        0
    );
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 1).unwrap(),
        0
    );
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap(),
        2
    );
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof", "eof", "eof"]);
    assert_eq!(input.unread_len(), 0);
    assert_eq!(output, [99, 7, 8, 99]);
}

#[test]
fn test_eof_tail_zero_count_preserves_retry() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 0).unwrap(),
        0
    );
    assert_eq!(decoder.calls, ["ordinary", "eof"]);
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap(),
        2
    );
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof"]);
}

#[test]
fn test_eof_tail_invalid_range_preserves_retry() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    let error = input
        .transcode(&mut decoder, &mut mapper, &mut output, 4, 1)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(decoder.calls, ["ordinary", "eof"]);
    assert_eq!(output, [99; 4]);
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap(),
        2
    );
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof"]);
}

#[test]
fn test_eof_retry_state_consume_zero_preserves_and_positive_clears() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    let reads_before = input.inner().position();
    input.consume(0);
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        2,
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap()
    );
    assert_eq!([99, 7, 8, 99], output);
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof"]);
    assert_eq!(reads_before, input.inner().position());

    let source = CountedChunkedByteInput {
        events: VecDeque::from([Some(vec![7]), None, Some(vec![8])]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 2);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    let reads_before = input.inner().calls;
    input.consume(1);
    decoder
        .reset(&mut [], 0)
        .expect("reset decoder after consuming buffered tail");
    let mut output = [99_u32; 4];
    assert_eq!(
        1,
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap()
    );
    assert_eq!([99, 8, 99, 99], output);
    assert_eq!(decoder.calls, ["ordinary", "eof"]);
    assert_eq!(reads_before + 2, input.inner().calls);
}

#[test]
fn test_eof_retry_state_transcode_step_clears_boundary() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut first_decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut first_decoder);

    let mut decoder = EofRetryDecoder::default();
    let mut mapper = map_error;
    let progress = input
        .transcode_step(&mut decoder, &mut mapper, &mut [0_u32; 1], 0, 1)
        .expect("ordinary step should succeed");
    assert_eq!(Some(TranscodeProgress::need_input(crate::nonzero(2), 0, 0)), progress);
    let mut output = [99_u32; 2];
    assert_eq!(
        2,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    assert_eq!([7, 8], output);
    assert_eq!(decoder.calls, ["ordinary", "ordinary", "eof"]);
}

#[derive(Debug, Default)]
struct FailingEofDecoder;

impl Transcoder for FailingEofDecoder {
    type Input = u8;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, len: usize) -> Result<usize, CapacityError> {
        Ok(len)
    }

    fn reset(&mut self, _output: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }

    fn transcode(
        &mut self,
        _input: &[u8],
        _index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn transcode_eof(
        &mut self,
        _input: &[u8],
        _index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Err(domain(PairDecodeError::BadInputIndex))
    }

    fn finish(&mut self, _output: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[test]
fn test_eof_retry_state_eof_error_clears_boundary() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);

    let error = input
        .transcode_eof_step(&mut FailingEofDecoder, &mut map_error, &mut [0_u32; 1], 0, 1)
        .expect_err("configured EOF decoder should fail");
    assert_eq!(ErrorKind::InvalidData, error.kind());

    let mut decoder = EofRetryDecoder::default();
    let mut output = [99_u32; 4];
    assert_eq!(
        2,
        input
            .transcode(&mut decoder, &mut map_error, &mut output, 1, 2)
            .expect("batch should resume with ordinary decoding after EOF error")
    );
    assert_eq!([99, 7, 8, 99], output);
    assert_eq!(["ordinary", "eof"], decoder.calls.as_slice());
}

#[test]
fn test_clear_eof_retry_allows_switching_decoders() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut old_decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut old_decoder);

    input.clear_eof_retry();
    let mut new_decoder = EofRetryDecoder::default();
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        2,
        input
            .transcode(&mut new_decoder, &mut mapper, &mut output, 1, 2)
            .unwrap()
    );
    assert_eq!([99, 7, 8, 99], output);
    assert_eq!(["ordinary", "eof"], new_decoder.calls.as_slice());
}

#[test]
fn test_eof_tail_successful_seek_starts_new_window() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    assert_eq!(input.seek(SeekFrom::Start(0)).unwrap(), 0);
    decoder.reset(&mut [], 0).expect("reset decoder for new window");
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap(),
        2
    );
    assert_eq!(decoder.calls, ["ordinary", "eof"]);
}

#[test]
fn test_eof_tail_failed_seek_requires_position_recovery() {
    let mut input = TranscodeDecodeInput::with_capacity(FailingSeekWithData(Cursor::new(vec![7_u8])), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    assert_eq!(
        ErrorKind::BrokenPipe,
        input.seek(SeekFrom::Start(0)).unwrap_err().kind()
    );
    assert!(input.unread().is_empty());
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        ErrorKind::InvalidData,
        input
            .transcode(&mut decoder, &mut mapper, &mut output, 1, 2)
            .unwrap_err()
            .kind()
    );
    assert_eq!(decoder.calls, ["ordinary", "eof"]);
}

#[test]
fn test_eof_tail_failed_position_query_requires_position_recovery() {
    let mut input = TranscodeDecodeInput::with_capacity(FailingSeekWithData(Cursor::new(vec![7_u8])), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    assert_eq!(input.unread(), &[7]);
    assert_eq!(
        Seek::stream_position(&mut input).unwrap_err().kind(),
        ErrorKind::BrokenPipe
    );
    assert!(input.unread().is_empty());

    let mut output = [99_u32; 4];
    let error = input
        .transcode(&mut decoder, &mut map_error, &mut output, 1, 2)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(decoder.calls, ["ordinary", "eof"]);
    assert_eq!(output, [99; 4]);
}

#[test]
fn test_eof_tail_refill_without_new_units_preserves_retry() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    assert!(!input.fill_until(2).unwrap());
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap(),
        2
    );
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof"]);
}

#[test]
fn test_eof_tail_explicit_refill_starts_new_window() {
    let source = ChunkedByteInput(VecDeque::from([Some(vec![7_u8]), None, Some(vec![8_u8])]));
    let mut input = TranscodeDecodeInput::with_capacity(source, 2);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    assert!(input.fill_until(2).unwrap());
    assert_eq!(input.unread(), &[7, 8]);
    decoder.reset(&mut [], 0).expect("reset decoder for new window");
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap(),
        2
    );
    assert_eq!(output, [7, 8, 99, 99]);
    assert_eq!(input.unread_len(), 0);
    assert_eq!(decoder.calls, ["ordinary"]);
}

#[test]
fn test_eof_tail_raw_mode_switch_leaves_batch_context() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    let mut raw = [0_u8; 1];
    assert_eq!(Read::read(&mut input, &mut raw).unwrap(), 1);
    assert_eq!(raw, [7]);
    decoder.reset(&mut [], 0).expect("reset decoder for new mode");
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap(),
        0
    );
    assert_eq!(decoder.calls, ["eof"]);
}

#[test]
fn test_eof_tail_single_value_preflight_preserves_retry() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);
    let mut codec = UnsupportedSingleValueCodec;
    let error = input.read_decoded_with(&mut codec, map_codec_error).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert_eq!(input.unread(), &[7]);
    let mut mapper = map_error;
    let mut output = [99_u32; 4];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 1, 2).unwrap(),
        2
    );
    assert_eq!(decoder.calls, ["ordinary", "eof", "eof"]);
}

#[test]
fn test_eof_tail_successful_single_value_read_exits_batch_context() {
    let source = ChunkedByteInput(VecDeque::from([Some(vec![7_u8]), None, Some(vec![8_u8])]));
    let mut input = TranscodeDecodeInput::with_capacity(source, 2);
    let mut decoder = EofRetryDecoder::default();
    start_eof_backpressure(&mut input, &mut decoder);

    let mut codec = SingleByteCodec;
    assert_eq!(input.read_decoded_with(&mut codec, map_codec_error).unwrap(), 7);
    assert_eq!(input.unread_len(), 0);

    decoder.reset(&mut [], 0).expect("reset decoder for new window");
    let mut mapper = map_error;
    let mut output = [99_u32; 2];
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap(),
        1
    );
    assert_eq!(output, [8, 99]);
    assert_eq!(decoder.calls, ["ordinary", "eof"]);
}

struct SingleByteCodec;

impl Codec for SingleByteCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<PairDecodeError>> {
        Ok((input[index], NonZeroUsize::MIN))
    }

    unsafe fn encode(&mut self, value: &u8, output: &mut [u8], index: usize) -> Result<usize, PairDecodeError> {
        output[index] = *value;
        Ok(1)
    }
}

struct UnsupportedSingleValueCodec;

impl Codec for UnsupportedSingleValueCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_RESET_VALUES: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<PairDecodeError>> {
        Ok((input[index], NonZeroUsize::MIN))
    }

    unsafe fn encode(&mut self, value: &u8, output: &mut [u8], index: usize) -> Result<usize, PairDecodeError> {
        output[index] = *value;
        Ok(1)
    }
}

#[derive(Debug, Default)]
struct FailedDecodeProgress {
    calls: usize,
    invalid_progress: bool,
}

impl Transcoder for FailedDecodeProgress {
    type Input = u8;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn reset(&mut self, _output: &mut [u32], _output_index: usize) -> Result<usize, Self::Error> {
        self.calls = 0;
        Ok(0)
    }

    fn transcode(
        &mut self,
        _input: &[u8],
        _input_index: usize,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        self.calls += 1;
        output[output_index] = 42;
        if self.invalid_progress {
            Ok(TranscodeProgress::complete(2, 1))
        } else {
            Err(domain(PairDecodeError::BadInputIndex))
        }
    }

    fn finish(&mut self, _output: &mut [u32], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[test]
fn test_decode_step_error_preserves_unread_without_rolling_back_decoder_or_output() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    assert!(input.fill_until(1).expect("buffer the input before decoding"));
    let mut decoder = FailedDecodeProgress::default();
    let mut reset_output = [];
    decoder.reset(&mut reset_output, 0).expect("reset decoder");
    let mut mapped_errors = 0;
    let mut mapper = |error| {
        mapped_errors += 1;
        Error::new(ErrorKind::InvalidData, error)
    };
    let mut output = [u32::MAX];

    let error = input
        .transcode_step(&mut decoder, &mut mapper, &mut output, 0, 1)
        .expect_err("domain error should be returned");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(1, mapped_errors);
    assert_eq!(1, decoder.calls);
    assert_eq!([42], output);
    assert_eq!([7], input.unread());
}

#[test]
fn test_decode_step_invalid_progress_preserves_unread_after_output_write() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![7_u8]), 1);
    assert!(input.fill_until(1).expect("buffer the input before decoding"));
    let mut decoder = FailedDecodeProgress {
        invalid_progress: true,
        ..FailedDecodeProgress::default()
    };
    let mut reset_output = [];
    decoder.reset(&mut reset_output, 0).expect("reset decoder");
    let mut mapper = map_error;
    let mut output = [u32::MAX];

    let error = input
        .transcode_step(&mut decoder, &mut mapper, &mut output, 0, 1)
        .expect_err("over-read progress should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(1, decoder.calls);
    assert_eq!([42], output);
    assert_eq!([7], input.unread());
}

#[derive(Debug, Default)]
struct FixedPairCodec;

impl Codec for FixedPairCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        let available = input.len().saturating_sub(input_index);
        if available < 2 {
            return Err(DecodeFailure::incomplete(crate::nonzero(2)));
        }
        let high = input[input_index] as u32;
        let low = input[input_index + 1] as u32;
        Ok(((high << 16) | low, crate::nonzero(2)))
    }

    unsafe fn encode(
        &mut self,
        value: &u32,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = (value >> 16) as u16;
        output[output_index + 1] = *value as u16;
        Ok(2)
    }
}

#[derive(Debug, Default)]
struct EofTailDecoder;

impl Transcoder for EofTailDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn reset(&mut self, _output: &mut [u32], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }

    fn transcode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Ok(TranscodeProgress::need_input(crate::nonzero(2), 0, 0))
    }

    fn transcode_eof(
        &mut self,
        input: &[u16],
        input_index: usize,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        if input_index == input.len() {
            return Ok(TranscodeProgress::complete(0, 0));
        }
        output[output_index] = u32::from(input[input_index]);
        Ok(TranscodeProgress::complete(1, 1))
    }

    fn finish(&mut self, _output: &mut [u32], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct EofNeedInputDecoder {
    eof_read: usize,
}

impl Transcoder for EofNeedInputDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, len: usize) -> Result<usize, CapacityError> {
        Ok(len)
    }

    fn reset(&mut self, _out: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }

    fn transcode(
        &mut self,
        input: &[u16],
        index: usize,
        _out: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Ok(TranscodeProgress::need_input(
            crate::nonzero(input.len() - index + 1),
            0,
            0,
        ))
    }

    fn transcode_eof(
        &mut self,
        input: &[u16],
        index: usize,
        _out: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        let remaining = input.len() - index - self.eof_read;
        Ok(TranscodeProgress::need_input(
            crate::nonzero(remaining + 1),
            self.eof_read,
            0,
        ))
    }

    fn finish(&mut self, _out: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct EmptyEofDecoder {
    retained: Option<u8>,
    eof_calls: usize,
    emitted: bool,
    empty_value: Option<u8>,
}

impl Transcoder for EmptyEofDecoder {
    type Input = u8;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        input_len.checked_add(2).ok_or(CapacityError::OutputLengthOverflow)
    }

    fn reset(&mut self, _output: &mut [u32], _output_index: usize) -> Result<usize, Self::Error> {
        self.retained = None;
        self.eof_calls = 0;
        self.emitted = false;
        Ok(0)
    }

    fn transcode(
        &mut self,
        input: &[u8],
        input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        let consumed = input.len() - input_index;
        if consumed > 0 {
            self.retained = Some(input[input_index + consumed - 1]);
        }
        Ok(TranscodeProgress::complete(consumed, 0))
    }

    fn transcode_eof(
        &mut self,
        _input: &[u8],
        _input_index: usize,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        self.eof_calls += 1;
        if self.emitted {
            return Ok(TranscodeProgress::complete(0, 0));
        }
        if output.len() - output_index < 2 {
            return Ok(TranscodeProgress::need_output(crate::nonzero(2), 0, 0));
        }
        let value = self.retained.take().or(self.empty_value).unwrap_or(42);
        let value = u32::from(value);
        output[output_index] = value;
        output[output_index + 1] = value + 1;
        self.emitted = true;
        Ok(TranscodeProgress::complete(0, 2))
    }

    fn finish(&mut self, _output: &mut [u32], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct ContextualIncompleteReadCodec;

impl Codec for ContextualIncompleteReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::incomplete_with_source(
            PairDecodeError::BadInputIndex,
            crate::nonzero(2),
        ))
    }

    unsafe fn encode(
        &mut self,
        _value: &u32,
        _output: &mut [u16],
        _output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        Ok(1)
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum DecodeLifecycleMode {
    #[default]
    Normal,
    ResetError,
    MainError,
    FinishError,
    ResetOverreport,
    FinishOverreport,
}

#[derive(Debug, Default)]
struct DecodeLifecycleCodec {
    state: u8,
    mode: DecodeLifecycleMode,
}

impl Codec for DecodeLifecycleCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_RESET_VALUES: usize = 1;
    const MAX_DECODE_FINISH_VALUES: usize = 1;

    unsafe fn decode_reset(&mut self, output: &mut [u32], output_index: usize) -> Result<usize, Self::DecodeError> {
        if matches!(self.mode, DecodeLifecycleMode::ResetError) {
            return Err(PairDecodeError::BadOutputIndex);
        }
        assert_eq!(0, self.state, "decode reset must start each lifecycle");
        output[output_index] = 0xaaaa;
        self.state = 1;
        if matches!(self.mode, DecodeLifecycleMode::ResetOverreport) {
            return Ok(2);
        }
        Ok(1)
    }

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        assert_eq!(1, self.state, "decode must run after reset");
        self.state = 2;
        if matches!(self.mode, DecodeLifecycleMode::MainError) {
            return Err(DecodeFailure::invalid_unknown(PairDecodeError::BadInputIndex));
        }
        Ok((u32::from(input[input_index]), crate::nonzero(1)))
    }

    unsafe fn decode_finish(&mut self, output: &mut [u32], output_index: usize) -> Result<usize, Self::DecodeError> {
        if matches!(self.mode, DecodeLifecycleMode::FinishError) {
            return Err(PairDecodeError::BadInputIndex);
        }
        assert_eq!(2, self.state, "decode finish must run after decode");
        output[output_index] = 0xbbbb;
        self.state = 0;
        if matches!(self.mode, DecodeLifecycleMode::FinishOverreport) {
            return Ok(2);
        }
        Ok(1)
    }

    unsafe fn encode(
        &mut self,
        value: &u32,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = *value as u16;
        Ok(1)
    }
}

#[derive(Debug, Eq, PartialEq)]
struct NonDefaultValue(u16);

#[derive(Debug, Default)]
struct NonDefaultValueCodec;

impl Codec for NonDefaultValueCodec {
    type Value = NonDefaultValue;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(Self::Value, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((NonDefaultValue(input[input_index]), crate::nonzero(1)))
    }

    unsafe fn encode(
        &mut self,
        value: &Self::Value,
        output: &mut [u16],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = value.0;
        Ok(1)
    }
}

macro_rules! noop_reset {
    ($output:ty) => {
        fn reset(
            &mut self,
            output: &mut [$output],
            output_index: usize,
        ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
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
        ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
            codec::TranscodeFailure::ensure_output_index(output.len(), output_index)?;
            Ok(0)
        }
    };
}

#[derive(Debug, Default)]
struct PairDecoder;

#[test]
fn test_transcode_decode_input_exposes_unread_window() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![1_u16, 2, 3]]), 3);

    assert!(input.fill_until(2).expect("fill should succeed"));
    assert_eq!(&[1, 2, 3], input.unread());

    input.consume(2);
    assert_eq!(&[3], input.unread());
}

#[test]
#[should_panic(expected = "cannot consume beyond buffered input")]
fn test_transcode_decode_input_consume_panics_beyond_unread_window() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![1_u16]]), 1);

    assert!(input.fill_until(1).expect("fill should succeed"));
    input.consume(2);
}

impl Transcoder for PairDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len / 2)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        if output_index > output.len() {
            return Err(domain(PairDecodeError::BadOutputIndex));
        }
        let mut read = 0;
        let mut written = 0;
        while input_index + read + 1 < input.len() {
            if output_index + written == output.len() {
                return Ok(TranscodeProgress::need_output(crate::nonzero(1), read, written));
            }
            let high = input[input_index + read] as u32;
            let low = input[input_index + read + 1] as u32;
            output[output_index + written] = (high << 16) | low;
            read += 2;
            written += 1;
        }
        let available = input.len() - (input_index + read);
        if available == 0 {
            Ok(TranscodeProgress::complete(read, written))
        } else {
            Ok(TranscodeProgress::need_input(crate::nonzero(2), read, written))
        }
    }

    fn finish(
        &mut self,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct NoProgressCompleteDecoder;

impl Transcoder for NoProgressCompleteDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        Ok(TranscodeProgress::complete(0, 0))
    }

    noop_finish!(u32);
}

#[test]
fn test_transcode_decode_input_rejects_complete_without_progress() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![1_u16]]), 2);
    let mut decoder = NoProgressCompleteDecoder;
    let mut output = [0_u32; 1];

    let error = input
        .transcode(&mut decoder, &mut transcode_error_to_io, &mut output, 0, 1)
        .expect_err("non-progressing Complete must be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(
        "transcoder reported Complete after consuming 0 of 1 available input units",
        error.to_string(),
    );
}

#[derive(Debug, Default)]
struct FinishDecoder {
    finished: bool,
}

#[derive(Debug, Default)]
struct ResetDecoder {
    reset_calls: usize,
}

impl Transcoder for ResetDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, input_len: usize) -> Result<usize, CapacityError> {
        Ok(input_len)
    }

    fn max_reset_output_len(&self) -> Result<usize, CapacityError> {
        Ok(1)
    }

    fn reset(&mut self, output: &mut [u32], output_index: usize) -> Result<usize, Self::Error> {
        self.reset_calls += 1;
        output[output_index] = 0xaaaa;
        Ok(1)
    }

    fn transcode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(&mut self, _output: &mut [u32], _output_index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct OverreportingFinishDecoder;

impl Transcoder for OverreportingFinishDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(1)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
        Ok(2)
    }
}

impl Transcoder for FinishDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(1)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        if output_index > 0 {
            return Err(domain(PairDecodeError::BadOutputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
        if self.finished {
            return Ok(0);
        }
        if output_index >= output.len() {
            return Err(domain(PairDecodeError::InsufficientOutput {
                output_index,
                required: 1,
                available: 0,
            }));
        }
        output[output_index] = 0xfeed_beef;
        self.finished = true;
        Ok(1)
    }
}

#[derive(Debug, Default)]
struct ZeroWidthFailingFinishDecoder;

impl Transcoder for ZeroWidthFailingFinishDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        if output_index > 0 {
            return Err(domain(PairDecodeError::BadOutputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
        Err(domain(PairDecodeError::BadInputIndex))
    }
}

#[derive(Debug)]
struct ChunkedInput {
    chunks: VecDeque<Vec<u16>>,
    reads: usize,
    fail_after_reads: Option<usize>,
}

impl ChunkedInput {
    fn new(chunks: Vec<Vec<u16>>) -> Self {
        Self {
            chunks: VecDeque::from(chunks),
            reads: 0,
            fail_after_reads: None,
        }
    }

    /// Creates chunked input that fails before the configured read number.
    fn failing_after(chunks: Vec<Vec<u16>>, reads: usize) -> Self {
        Self {
            chunks: VecDeque::from(chunks),
            reads: 0,
            fail_after_reads: Some(reads),
        }
    }
}

impl Input for ChunkedInput {
    type Item = u16;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u16],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        if self.fail_after_reads == Some(self.reads) {
            return Err(super::internal::transfer_error(Error::new(
                ErrorKind::BrokenPipe,
                "input failure",
            )));
        }
        self.reads += 1;
        let Some(chunk) = self.chunks.pop_front() else {
            return Ok(0);
        };
        let read = count.min(chunk.len());
        output[index..index + read].copy_from_slice(&chunk[..read]);
        if read < chunk.len() {
            self.chunks.push_front(chunk[read..].to_vec());
        }
        Ok(read)
    }
}

#[derive(Debug, Default)]
struct TwoUnitFinishDecoder;

impl Transcoder for TwoUnitFinishDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(2)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        output: &mut [u32],
        output_index: usize,
    ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
        codec::TranscodeFailure::ensure_output_capacity(output.len(), output_index, 2)?;
        output[output_index] = 0xaaaa;
        output[output_index + 1] = 0xbbbb;
        Ok(2)
    }
}

#[derive(Debug, Default)]
struct CapacityBoundDecoder;

impl Transcoder for CapacityBoundDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Err(CapacityError::OutputLengthOverflow)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    noop_finish!(u32);
}

#[derive(Debug, Default)]
struct FailingTranscodeDecoder;

impl Transcoder for FailingTranscodeDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        Err(domain(PairDecodeError::BadInputIndex))
    }

    noop_finish!(u32);
}

#[derive(Debug, Default)]
struct OverreadingProgressDecoder;

impl Transcoder for OverreadingProgressDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(input.len() + 1, 0))
    }

    noop_finish!(u32);
}

#[derive(Debug, Default)]
struct OverwritingProgressDecoder;

impl Transcoder for OverwritingProgressDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(2)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(0, output_index + 2))
    }

    noop_finish!(u32);
}

#[derive(Debug, Default)]
struct OverflowingNeedInputDecoder;

impl Transcoder for OverflowingNeedInputDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::need_input(crate::nonzero(1), 0, 0))
    }

    noop_finish!(u32);
}

#[derive(Clone, Copy, Debug)]
enum FinishFailure {
    Capacity,
    InvalidIndex,
}

#[derive(Debug)]
struct FailingFinishDecoder {
    failure: FinishFailure,
}

impl Transcoder for FailingFinishDecoder {
    type Input = u16;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, _input_len: usize) -> Result<usize, CapacityError> {
        Ok(0)
    }

    fn max_finish_output_len(&self) -> Result<usize, CapacityError> {
        Ok(0)
    }

    noop_reset!(u32);

    fn transcode(
        &mut self,
        input: &[u16],
        input_index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, TranscodeDecodeError<PairDecodeError>> {
        if input_index > input.len() {
            return Err(domain(PairDecodeError::BadInputIndex));
        }
        Ok(TranscodeProgress::complete(0, 0))
    }

    fn finish(
        &mut self,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<usize, TranscodeDecodeError<PairDecodeError>> {
        match self.failure {
            FinishFailure::Capacity => Err(domain(PairDecodeError::CapacityOverflow)),
            FinishFailure::InvalidIndex => Err(domain(PairDecodeError::InvalidOutputIndex { index: 4, len: 1 })),
        }
    }
}

#[derive(Debug)]
struct FailingInput;

impl Input for FailingInput {
    type Item = u16;

    unsafe fn read_unchecked(
        &mut self,
        _output: &mut [u16],
        _index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        Err(super::internal::transfer_error(Error::new(
            ErrorKind::BrokenPipe,
            "input failure",
        )))
    }
}

#[derive(Debug)]
struct FailingSeekInput;

#[derive(Debug)]
struct CountedSeekInput {
    inner: Cursor<Vec<u8>>,
    reads: usize,
}

impl Input for CountedSeekInput {
    type Item = u8;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u8],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        self.reads += 1;
        Read::read(&mut self.inner, &mut output[index..index + count]).map_err(super::internal::transfer_error)
    }
}

impl io_crate::Seekable for CountedSeekInput {
    type Unit = u8;

    fn seek_to(&mut self, position: SeekFrom) -> std::result::Result<u64, qubit_io::SeekError> {
        Seek::seek(&mut self.inner, position).map_err(|error| qubit_io::SeekError::primary(error, None, None))
    }
}

impl Input for FailingSeekInput {
    type Item = u8;

    unsafe fn read_unchecked(
        &mut self,
        _output: &mut [u8],
        _index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        Ok(0)
    }
}

impl io_crate::Seekable for FailingSeekInput {
    type Unit = u8;

    fn seek_to(&mut self, _position: SeekFrom) -> std::result::Result<u64, qubit_io::SeekError> {
        Err(qubit_io::SeekError::primary(
            Error::new(ErrorKind::BrokenPipe, "seek failure"),
            None,
            None,
        ))
    }
}

#[derive(Debug)]
struct FailingSeekWithData(Cursor<Vec<u8>>);

impl Input for FailingSeekWithData {
    type Item = u8;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u8],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        Read::read(&mut self.0, &mut output[index..index + count]).map_err(super::internal::transfer_error)
    }
}

#[derive(Debug)]
struct ChunkedByteInput(VecDeque<Option<Vec<u8>>>);

impl Input for ChunkedByteInput {
    type Item = u8;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u8],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        let Some(Some(chunk)) = self.0.pop_front() else {
            return Ok(0);
        };
        let copied = count.min(chunk.len());
        output[index..index + copied].copy_from_slice(&chunk[..copied]);
        Ok(copied)
    }
}

#[derive(Debug)]
struct CountedChunkedByteInput {
    events: VecDeque<Option<Vec<u8>>>,
    calls: usize,
}

impl Input for CountedChunkedByteInput {
    type Item = u8;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u8],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        self.calls += 1;
        let Some(Some(chunk)) = self.events.pop_front() else {
            return Ok(0);
        };
        let copied = count.min(chunk.len());
        output[index..index + copied].copy_from_slice(&chunk[..copied]);
        if copied < chunk.len() {
            self.events.push_front(Some(chunk[copied..].to_vec()));
        }
        Ok(copied)
    }
}

impl io_crate::Seekable for FailingSeekWithData {
    type Unit = u8;

    fn seek_to(&mut self, _position: SeekFrom) -> std::result::Result<u64, qubit_io::SeekError> {
        Err(qubit_io::SeekError::primary(
            Error::new(ErrorKind::BrokenPipe, "seek failure"),
            None,
            None,
        ))
    }
}

#[derive(Debug)]
struct ErrorAfterFirstReadInput {
    first_read: bool,
}

impl Default for ErrorAfterFirstReadInput {
    fn default() -> Self {
        Self { first_read: true }
    }
}

impl Input for ErrorAfterFirstReadInput {
    type Item = u16;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u16],
        index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        if self.first_read {
            self.first_read = false;
            output[index] = 0x0001;
            Ok(1)
        } else {
            Err(super::internal::transfer_error(Error::new(
                ErrorKind::BrokenPipe,
                "refill failure",
            )))
        }
    }
}

#[must_use]
fn map_error(error: TranscodeDecodeError<PairDecodeError>) -> Error {
    Error::new(ErrorKind::InvalidData, format!("{error:?}"))
}

#[must_use]
fn transcode_error_to_io(error: TranscodeDecodeError<PairDecodeError>) -> Error {
    map_error(error)
}

#[must_use]
fn map_codec_error(error: PairDecodeError) -> Error {
    Error::new(ErrorKind::InvalidData, error)
}

struct HugeLifecycleCodec<const RESET: usize, const FINISH: usize>;

impl<const RESET: usize, const FINISH: usize> Codec for HugeLifecycleCodec<RESET, FINISH> {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_RESET_VALUES: usize = RESET;
    const MAX_DECODE_FINISH_VALUES: usize = FINISH;

    unsafe fn decode_reset(&mut self, _: &mut [u32], _: usize) -> Result<usize, PairDecodeError> {
        panic!("reset must not run before allocation succeeds");
    }

    unsafe fn decode(&mut self, _: &[u16], _: usize) -> Result<(u32, NonZeroUsize), DecodeFailure<PairDecodeError>> {
        panic!("decode must not run before allocation succeeds");
    }

    unsafe fn decode_finish(&mut self, _: &mut [u32], _: usize) -> Result<usize, PairDecodeError> {
        panic!("finish must not run before allocation succeeds");
    }

    unsafe fn encode(&mut self, _: &u32, _: &mut [u16], _: usize) -> Result<usize, PairDecodeError> {
        panic!("encode is outside this test");
    }
}

fn assert_lifecycle_allocation_error<const RESET: usize, const FINISH: usize>() {
    let source = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut codec = HugeLifecycleCodec::<RESET, FINISH>;
    let error = input
        .read_decoded_lifecycle_with(&mut codec, map_codec_error)
        .expect_err("oversized lifecycle storage must return an error");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());
    assert_eq!(0, input.inner().reads);
    assert!(input.unread().is_empty());
}

#[test]
fn test_lifecycle_allocation_reset_overflow() {
    assert_lifecycle_allocation_error::<{ usize::MAX }, 0>();
}

#[test]
fn test_lifecycle_allocation_finish_overflow() {
    assert_lifecycle_allocation_error::<0, { usize::MAX }>();
}

#[derive(Debug, Default)]
struct HugeMinimumCodec;

impl Codec for HugeMinimumCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = ();
    type EncodeError = ();

    const MIN_UNITS_PER_VALUE: usize = usize::MAX;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = usize::MAX;
    const MAX_DECODE_UNITS_PER_VALUE: usize = usize::MAX;

    unsafe fn decode(
        &mut self,
        _input: &[u8],
        _input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        unreachable!("the minimum-width reserve must fail first");
    }

    unsafe fn encode(
        &mut self,
        _value: &u8,
        _output: &mut [u8],
        _output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        unreachable!("decode-only coverage fixture");
    }
}

#[derive(Debug, Default)]
struct HugeIncompleteCodec;

impl Codec for HugeIncompleteCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = ();
    type EncodeError = ();

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = usize::MAX;
    const MAX_DECODE_UNITS_PER_VALUE: usize = usize::MAX;

    unsafe fn decode(
        &mut self,
        _input: &[u8],
        _input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::incomplete(
            NonZeroUsize::new(usize::MAX).expect("usize::MAX is non-zero"),
        ))
    }

    unsafe fn encode(
        &mut self,
        _value: &u8,
        _output: &mut [u8],
        _output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        unreachable!("decode-only coverage fixture");
    }
}

fn decode_with<I, D>(
    input: &mut TranscodeDecodeInput<I>,
    decoder: &mut D,
    output: &mut [u32],
    output_index: usize,
    count: usize,
) -> IoResult<usize>
where
    I: Input<Item = u16>,
    D: Transcoder<Input = u16, Output = u32, Error = TranscodeDecodeError<PairDecodeError>>,
{
    let mut mapper: fn(TranscodeDecodeError<PairDecodeError>) -> Error = map_error;
    input.transcode(decoder, &mut mapper, output, output_index, count)
}

fn finish_with<I, D>(
    input: &mut TranscodeDecodeInput<I>,
    decoder: &mut D,
    output: &mut [u32],
    output_index: usize,
    count: usize,
) -> IoResult<usize>
where
    I: Input<Item = u16>,
    D: Transcoder<Input = u16, Output = u32, Error = TranscodeDecodeError<PairDecodeError>>,
{
    let mut mapper: fn(TranscodeDecodeError<PairDecodeError>) -> Error = map_error;
    input.finish(decoder, &mut mapper, output, output_index, count)
}

#[test]
fn test_buffered_decode_input_reset_writes_prefix_without_consuming_input() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut decoder = ResetDecoder::default();
    let mut mapper: fn(TranscodeDecodeError<PairDecodeError>) -> Error = map_error;
    let mut output = [0_u32; 1];

    let written = input
        .reset(&mut decoder, &mut mapper, &mut output, 0, 1)
        .expect("reset should write its prefix");

    assert_eq!(1, written);
    assert_eq!(1, decoder.reset_calls);
    assert_eq!([0xaaaa], output);
    assert_eq!(0, input.inner().reads);
}

#[test]
fn test_buffered_decode_input_exposes_parts_and_debug() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let input = TranscodeDecodeInput::with_capacity(input, 3);

    let debug = format!("{input:?}");
    assert!(debug.contains("TranscodeDecodeInput"));
    assert_eq!(1, input.inner().chunks.len());

    let (inner, unread) = input.into_parts();
    assert_eq!(1, inner.chunks.len());
    assert!(unread.is_empty());
}

#[test]
fn test_buffered_decode_input_exposes_raw_byte_read_and_seek_adapters() {
    let mut input = TranscodeDecodeInput::new(Cursor::new(vec![1, 2, 3, 4, 5]));
    let mut first = [0_u8; 1];
    let read = Read::read(&mut input, &mut first).expect("raw unit read should succeed");
    assert_eq!(1, read);
    assert_eq!([1], first);

    let mut middle = [0_u8; 4];
    let read = Read::read(&mut input, &mut middle[1..3]).expect("raw unit read should succeed");
    assert_eq!(2, read);
    assert_eq!([0, 2, 3, 0], middle);

    let mut next = [0_u8; 1];
    assert_eq!(
        1,
        Read::read(&mut input, &mut next).expect("std::io::Read should delegate to raw unit reads")
    );
    assert_eq!([4], next);

    assert_eq!(
        0,
        Seek::seek(&mut input, SeekFrom::Start(0)).expect("std::io::Seek should delegate to the buffered input")
    );
    let mut after_seek = [0_u8; 1];
    let read = Read::read(&mut input, &mut after_seek).expect("seek should discard buffered bytes");
    assert_eq!(1, read);
    assert_eq!([1], after_seek);
}

#[derive(Debug)]
struct ScriptedReadInput {
    events: VecDeque<ScriptedReadEvent>,
    calls: usize,
}

#[derive(Debug)]
enum ScriptedReadEvent {
    Bytes(Vec<u8>),
    Failure(ErrorKind, qubit_io::TransferProgress),
    TransferFailure(qubit_io::TransferError),
    NestedRecoveryRequired,
    RecoveryRequired,
    WrappedFailure,
    Eof,
}

impl Input for ScriptedReadInput {
    type Item = u8;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u8],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        self.calls += 1;
        match self.events.pop_front().expect("scripted read event") {
            ScriptedReadEvent::Bytes(bytes) => {
                let copied = count.min(bytes.len());
                output[index..index + copied].copy_from_slice(&bytes[..copied]);
                if copied < bytes.len() {
                    self.events
                        .push_front(ScriptedReadEvent::Bytes(bytes[copied..].to_vec()));
                }
                Ok(copied)
            }
            ScriptedReadEvent::Failure(kind, progress) => {
                let confirmed = match progress {
                    qubit_io::TransferProgress::Exact(count) | qubit_io::TransferProgress::AtLeast(count) => count,
                };
                output[index..index + confirmed].fill(0x5A);
                Err(qubit_io::TransferError::from_io(
                    Error::new(kind, "scripted read failure"),
                    progress,
                ))
            }
            ScriptedReadEvent::TransferFailure(error) => Err(error),
            ScriptedReadEvent::NestedRecoveryRequired => {
                let first = qubit_io::TransferError::from_io(
                    Error::from(ErrorKind::BrokenPipe),
                    qubit_io::TransferProgress::AtLeast(0),
                );
                let recovery = qubit_io::TransferError::recovery_required(Arc::new(first));
                Err(qubit_io::TransferError::from_io(
                    Error::new(ErrorKind::Interrupted, recovery),
                    qubit_io::TransferProgress::Exact(0),
                ))
            }
            ScriptedReadEvent::RecoveryRequired => Err(qubit_io::TransferError::recovery_required(Arc::new(
                qubit_io::TransferError::from_io(
                    Error::from(ErrorKind::BrokenPipe),
                    qubit_io::TransferProgress::AtLeast(0),
                ),
            ))),
            ScriptedReadEvent::WrappedFailure => Err(qubit_io::TransferError::drain(
                qubit_io::TransferError::from_io(
                    Error::new(ErrorKind::Interrupted, "wrapped scripted read failure"),
                    qubit_io::TransferProgress::Exact(0),
                ),
                qubit_io::TransferProgress::Exact(0),
            )),
            ScriptedReadEvent::Eof => Ok(0),
        }
    }
}

const SOURCE_CALL_LIMIT: usize = 256;

#[derive(Debug)]
struct SelfLoopSource {
    calls: Arc<AtomicUsize>,
}

impl Display for SelfLoopSource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str("self-loop source")
    }
}

impl StdError for SelfLoopSource {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        let calls = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        assert!(calls <= SOURCE_CALL_LIMIT, "source traversal must stay bounded");
        Some(self)
    }
}

#[derive(Debug)]
struct ChainSource(Option<Box<dyn StdError + Send + Sync>>);

impl Display for ChainSource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str("finite source chain")
    }
}

impl StdError for ChainSource {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.as_deref().map(|source| source as &(dyn StdError + 'static))
    }
}

fn interrupted_transfer_with_chain(node_count: usize) -> qubit_io::TransferError {
    let mut source: Option<Box<dyn StdError + Send + Sync>> = None;
    for _ in 0..node_count {
        source = Some(Box::new(ChainSource(source)));
    }
    qubit_io::TransferError::from_io(
        Error::new(ErrorKind::Interrupted, source.expect("chain has at least one node")),
        qubit_io::TransferProgress::Exact(0),
    )
}

fn broken_pipe_transfer_with_chain(node_count: usize) -> qubit_io::TransferError {
    let mut source: Option<Box<dyn StdError + Send + Sync>> = None;
    for _ in 0..node_count {
        source = Some(Box::new(ChainSource(source)));
    }
    qubit_io::TransferError::from_io(
        Error::new(ErrorKind::BrokenPipe, source.expect("chain has at least one node")),
        qubit_io::TransferProgress::Exact(0),
    )
}

#[test]
fn test_std_read_bounds_cyclic_interrupted_source_chain() {
    let source_calls = Arc::new(AtomicUsize::new(0));
    let error = qubit_io::TransferError::from_io(
        Error::new(
            ErrorKind::Interrupted,
            SelfLoopSource {
                calls: Arc::clone(&source_calls),
            },
        ),
        qubit_io::TransferProgress::Exact(0),
    );
    let source = ScriptedReadInput {
        events: VecDeque::from([ScriptedReadEvent::TransferFailure(error)]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 1];

    let error = Read::read(&mut input, &mut target).expect_err("cyclic cause must not be retried");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!([0xA5], target);
    let transfer = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
        .expect("original structured transfer error should remain directly available");
    assert!(matches!(
        transfer,
        qubit_io::TransferError::Io { cause, progress: qubit_io::TransferProgress::Exact(0) }
            if cause.kind() == ErrorKind::Interrupted
    ));
    assert_eq!(1, input.into_parts().0.calls);
    assert!(source_calls.load(Ordering::SeqCst) < SOURCE_CALL_LIMIT);
}

#[test]
fn test_std_read_retries_exact_scan_boundary_and_rejects_one_more_node() {
    for node_count in [64, 65] {
        let source = ScriptedReadInput {
            events: VecDeque::from([
                ScriptedReadEvent::TransferFailure(interrupted_transfer_with_chain(node_count)),
                ScriptedReadEvent::Bytes(vec![9]),
            ]),
            calls: 0,
        };
        let mut input = TranscodeDecodeInput::with_capacity(source, 1);
        let mut target = [0xA5; 1];
        let result = Read::read(&mut input, &mut target);
        if node_count == 64 {
            assert_eq!(1, result.expect("a chain ending at the dependency budget is retryable"));
            assert_eq!([9], target);
            assert_eq!(2, input.into_parts().0.calls);
        } else {
            let error = result.expect_err("a chain beyond the budget is conservatively rejected");
            assert_eq!(ErrorKind::Other, error.kind());
            assert_eq!([0xA5], target);
            let transfer = error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
                .expect("original structured transfer error should remain directly available");
            assert!(matches!(
                transfer,
                qubit_io::TransferError::Io { cause, progress: qubit_io::TransferProgress::Exact(0) }
                    if cause.kind() == ErrorKind::Interrupted
            ));
            assert_eq!(1, input.into_parts().0.calls);
        }
    }
}

#[test]
fn test_std_read_preserves_or_reopens_complete_eof_at_source_scan_boundary() {
    for (node_count, expected_reads, expected_eof_calls) in [(64, 2, 1), (65, 3, 2)] {
        let source = ScriptedReadInput {
            events: VecDeque::from([
                ScriptedReadEvent::Eof,
                ScriptedReadEvent::TransferFailure(broken_pipe_transfer_with_chain(node_count)),
                ScriptedReadEvent::Eof,
            ]),
            calls: 0,
        };
        let mut input = TranscodeDecodeInput::with_capacity(source, 2);
        let mut decoder = EmptyEofDecoder {
            empty_value: Some(64),
            ..EmptyEofDecoder::default()
        };
        let mut mapper = map_error;
        let mut output = [0_u32; 2];

        assert_eq!(
            2,
            input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
        );
        assert_eq!([64, 65], output);
        assert_eq!(1, input.inner().calls);
        assert_eq!(1, decoder.eof_calls);

        let mut target = [0xA5; 1];
        let error = Read::read(&mut input, &mut target).expect_err("the scripted source failure must be returned");
        assert_eq!(ErrorKind::BrokenPipe, error.kind());
        assert_eq!([0xA5], target);
        let transfer = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
            .expect("original structured transfer error should remain directly available");
        assert!(matches!(
            transfer,
            qubit_io::TransferError::Io { cause, progress: qubit_io::TransferProgress::Exact(0) }
                if cause.kind() == ErrorKind::BrokenPipe
        ));
        assert_eq!(
            0,
            input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
        );
        assert_eq!([64, 65], output);
        assert_eq!(expected_reads, input.inner().calls, "source chain length {node_count}");
        assert_eq!(expected_eof_calls, decoder.eof_calls);
    }
}

#[test]
fn test_std_read_reopens_completed_eof_for_uninspectable_source_chain() {
    let source_calls = Arc::new(AtomicUsize::new(0));
    let cyclic = qubit_io::TransferError::from_io(
        Error::new(
            ErrorKind::Interrupted,
            SelfLoopSource {
                calls: Arc::clone(&source_calls),
            },
        ),
        qubit_io::TransferProgress::Exact(0),
    );
    let source = ScriptedReadInput {
        events: VecDeque::from([
            ScriptedReadEvent::Eof,
            ScriptedReadEvent::TransferFailure(cyclic),
            ScriptedReadEvent::Eof,
        ]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut output = [0_u32; 2];

    assert_eq!(
        2,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    let mut target = [0xA5; 1];
    let error = Read::read(&mut input, &mut target).expect_err("cyclic interruption must not be retried");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!([0xA5], target);

    assert_eq!(
        0,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    assert_eq!(3, input.inner().calls, "the reopened EOF window must refill again");
    assert_eq!(2, decoder.eof_calls, "the reopened window must dispatch EOF again");
    assert!(source_calls.load(Ordering::SeqCst) < SOURCE_CALL_LIMIT);
}

#[test]
fn test_std_read_keeps_progress_prefix_buffered_when_fill_fails() {
    let source = ScriptedReadInput {
        events: VecDeque::from([
            ScriptedReadEvent::Failure(ErrorKind::Interrupted, qubit_io::TransferProgress::Exact(1)),
            ScriptedReadEvent::Eof,
        ]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 2];

    let error = Read::read(&mut input, &mut target).expect_err("progress-carrying interruption must fail");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!([0xA5; 2], target);
    assert_eq!(&[0x5A], input.unread());

    let read = Read::read(&mut input, &mut target).expect("buffered prefix should be delivered");
    assert_eq!(1, read);
    assert_eq!([0x5A, 0xA5], target);
    assert!(input.unread().is_empty());
    assert_eq!(1, input.into_parts().0.calls);
}

#[test]
fn test_std_read_returns_cached_short_prefix_before_next_source_failure() {
    let source = ScriptedReadInput {
        events: VecDeque::from([
            ScriptedReadEvent::Failure(ErrorKind::Interrupted, qubit_io::TransferProgress::Exact(1)),
            ScriptedReadEvent::Failure(ErrorKind::BrokenPipe, qubit_io::TransferProgress::Exact(0)),
        ]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 2];

    let error = Read::read(&mut input, &mut target).expect_err("partial source failure should be reported");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!([0xA5; 2], target);
    assert_eq!(&[0x5A], input.unread());
    assert_eq!(1, input.inner().calls);

    target.fill(0xA5);
    assert_eq!(1, Read::read(&mut input, &mut target).unwrap());
    assert_eq!([0x5A, 0xA5], target);
    assert_eq!(1, input.inner().calls);

    let error = Read::read(&mut input, &mut target).expect_err("the next source event should remain pending");
    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert_eq!(2, input.into_parts().0.calls);
}

#[test]
fn test_std_read_exact_reads_across_short_buffer_windows() {
    let source = ScriptedReadInput {
        events: VecDeque::from([ScriptedReadEvent::Bytes(vec![7]), ScriptedReadEvent::Bytes(vec![8])]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 2];

    Read::read_exact(&mut input, &mut target).expect("read_exact should drive multiple short reads");
    assert_eq!([7, 8], target);
    assert_eq!(2, input.into_parts().0.calls);
}

#[test]
fn test_std_read_large_target_returns_short_buffered_read() {
    let source = ScriptedReadInput {
        events: VecDeque::from([ScriptedReadEvent::Bytes(vec![7, 8, 9])]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 8];

    assert_eq!(1, Read::read(&mut input, &mut target).unwrap());
    assert_eq!([7, 0xA5, 0xA5, 0xA5, 0xA5, 0xA5, 0xA5, 0xA5], target);
    assert_eq!(1, input.into_parts().0.calls);
}

#[test]
fn test_std_read_exact_does_not_retry_progress_carrying_interruption() {
    let source = ScriptedReadInput {
        events: VecDeque::from([ScriptedReadEvent::Failure(
            ErrorKind::Interrupted,
            qubit_io::TransferProgress::Exact(1),
        )]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 2];

    let error = Read::read_exact(&mut input, &mut target).expect_err("read_exact must not retry unsafe interruption");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!([0xA5; 2], target);
    assert_eq!(1, input.into_parts().0.calls);
}

#[test]
fn test_std_read_empty_and_zero_capacity_requests() {
    let source = ScriptedReadInput {
        events: VecDeque::from([ScriptedReadEvent::Eof, ScriptedReadEvent::Bytes(vec![7])]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 0);
    assert_eq!(0, Read::read(&mut input, &mut []).expect("empty request should return"));
    let mut target = [0xA5; 1];
    assert_eq!(
        0,
        Read::read(&mut input, &mut target).expect("EOF should not trigger a second read")
    );
    assert_eq!([0xA5], target);
    assert_eq!(
        1,
        Read::read(&mut input, &mut target).expect("zero-capacity input should grow")
    );
    assert_eq!([7], target);
    assert_eq!(2, input.into_parts().0.calls);
}

#[test]
fn test_std_read_retries_direct_zero_progress_interruption() {
    let source = ScriptedReadInput {
        events: VecDeque::from([
            ScriptedReadEvent::Failure(ErrorKind::Interrupted, qubit_io::TransferProgress::Exact(0)),
            ScriptedReadEvent::Bytes(vec![9]),
        ]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 1];

    assert_eq!(
        1,
        Read::read(&mut input, &mut target).expect("safe zero-progress interruption is retryable")
    );
    assert_eq!([9], target);
    assert_eq!(2, input.into_parts().0.calls);
}

#[test]
fn test_std_read_does_not_retry_nested_recovery_interruption() {
    let source = ScriptedReadInput {
        events: VecDeque::from([ScriptedReadEvent::NestedRecoveryRequired]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 1];

    let error = Read::read(&mut input, &mut target).expect_err("recovery interruption must not be retried");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!([0xA5], target);
    let outer = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
        .expect("outer I/O error should preserve the transfer error");
    assert!(matches!(
        outer,
        qubit_io::TransferError::Io { cause, progress: qubit_io::TransferProgress::Exact(0) }
            if cause.kind() == ErrorKind::Interrupted
                && cause.get_ref().is_some_and(|inner| {
                    inner.downcast_ref::<qubit_io::TransferError>().is_some_and(|nested| {
                        matches!(nested, qubit_io::TransferError::RecoveryRequired { .. })
                    })
                })
    ));
    assert_eq!(1, input.into_parts().0.calls);
}

#[test]
fn test_std_read_maps_wrapped_zero_progress_interruption_to_other() {
    let source = ScriptedReadInput {
        events: VecDeque::from([ScriptedReadEvent::WrappedFailure]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut target = [0xA5; 1];

    let error = Read::read(&mut input, &mut target).expect_err("wrapped interruption must not be retried");
    assert_eq!(ErrorKind::Other, error.kind());
    assert_eq!([0xA5], target);
    let cause = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
        .expect("outer error should retain the structured transfer failure");
    assert!(matches!(
        cause,
        qubit_io::TransferError::Drain {
            cause,
            progress: qubit_io::TransferProgress::Exact(0),
        } if matches!(cause.as_ref(), qubit_io::TransferError::Io {
            progress: qubit_io::TransferProgress::Exact(0),
            ..
        })
    ));
    assert_eq!(1, input.into_parts().0.calls);
}

#[test]
fn test_raw_read_unknown_position_reopens_completed_eof_phase() {
    let source = ScriptedReadInput {
        events: VecDeque::from([
            ScriptedReadEvent::Eof,
            ScriptedReadEvent::Failure(ErrorKind::BrokenPipe, qubit_io::TransferProgress::AtLeast(0)),
            ScriptedReadEvent::Eof,
        ]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut output = [0_u32; 2];

    assert_eq!(
        2,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    let mut raw = [0_u8; 1];
    // SAFETY: The one-byte output slice is a valid destination range.
    let error = unsafe { input.read_unchecked(&mut raw, 0, 1) }.expect_err("unknown-position read should fail");
    assert_eq!(ErrorKind::BrokenPipe, error.kind());

    let error = input
        .transcode(&mut decoder, &mut mapper, &mut output, 0, 2)
        .expect_err("unknown position must trigger the buffered input recovery check");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(1, decoder.eof_calls);
}

#[test]
fn test_stream_position_preserves_completed_eof_window() {
    let source = CountedSeekInput {
        inner: Cursor::new(vec![]),
        reads: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut output = [0xAAAA; 2];

    assert!(!input.fill_until(1).unwrap());
    assert_eq!(
        2,
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 2)
            .unwrap()
            .written()
    );
    let before_reads = input.inner().reads;
    let before_eof_calls = decoder.eof_calls;
    let before_output = output;
    assert_eq!(0, Seek::stream_position(&mut input).unwrap());
    assert_eq!(
        0,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );

    assert_eq!(before_output, output);
    assert_eq!(before_eof_calls, decoder.eof_calls);
    assert_eq!(before_reads, input.inner().reads);
}

#[test]
fn test_stream_position_preserves_pending_eof_retry() {
    let source = CountedSeekInput {
        inner: Cursor::new(vec![7]),
        reads: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut short_output = [0xAAAA; 1];

    assert!(input.fill_until(1).unwrap());
    assert_eq!(
        0,
        input
            .transcode_step(&mut decoder, &mut mapper, &mut short_output, 0, 1)
            .unwrap()
            .expect("buffered byte should produce a decode step")
            .written()
    );
    assert!(!input.fill_until(1).unwrap());
    let progress = input
        .transcode_eof_step(&mut decoder, &mut mapper, &mut short_output, 0, 1)
        .unwrap();
    assert!(matches!(progress.status(), codec::TranscodeStatus::NeedOutput { required } if required.get() == 2));
    assert_eq!([0xAAAA], short_output);
    let before_reads = input.inner().reads;
    assert!(input.unread().is_empty());
    assert_eq!(1, decoder.eof_calls);
    assert_eq!(1, Seek::stream_position(&mut input).unwrap());

    let mut output = [0xAAAA; 2];
    assert_eq!(
        2,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    assert_eq!([7, 8], output);
    assert_eq!(2, decoder.eof_calls);
    assert_eq!(before_reads, input.inner().reads);
}

#[derive(Debug)]
struct MoveThenPanicSeekInput {
    inner: Cursor<Vec<u8>>,
    reads: usize,
}

impl Input for MoveThenPanicSeekInput {
    type Item = u8;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u8],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        self.reads += 1;
        Read::read(&mut self.inner, &mut output[index..index + count]).map_err(super::internal::transfer_error)
    }
}

impl io_crate::Seekable for MoveThenPanicSeekInput {
    type Unit = u8;

    fn seek_to(&mut self, position: SeekFrom) -> std::result::Result<u64, qubit_io::SeekError> {
        let moved =
            Seek::seek(&mut self.inner, position).map_err(|error| qubit_io::SeekError::primary(error, None, None))?;
        panic!("seek moved to {moved} before panicking");
    }
}

#[test]
fn test_moving_seek_unwind_reopens_completed_eof_before_batch_refill() {
    let source = MoveThenPanicSeekInput {
        inner: Cursor::new(vec![7]),
        reads: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut initial_decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut initial_output = [99_u32; 2];
    assert_eq!(
        2,
        input
            .transcode(&mut initial_decoder, &mut mapper, &mut initial_output, 0, 2)
            .expect("initial batch should consume input and complete EOF")
    );
    assert_eq!([7, 8], initial_output);
    assert!(input.unread().is_empty());
    assert_eq!(1, input.inner().inner.position());
    let reads_before_seek = input.inner().reads;

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = input.seek(SeekFrom::Start(0));
    }));
    assert!(panic.is_err());
    assert_eq!(0, input.inner().inner.position());

    let mut decoder = EmptyEofDecoder::default();
    let mut output = [99_u32; 2];
    assert_eq!(
        2,
        input
            .transcode(&mut decoder, &mut mapper, &mut output, 0, 2)
            .expect("batch should refill the position changed before seek panicked")
    );
    assert!(input.inner().reads > reads_before_seek);
    assert_eq!(1, decoder.eof_calls);
    assert_eq!([7, 8], output);
}

#[derive(Debug, Default)]
struct EmptyRetryEofDecoder {
    eof_calls: usize,
}

impl Transcoder for EmptyRetryEofDecoder {
    type Input = u8;
    type Output = u32;
    type Error = TranscodeDecodeError<PairDecodeError>;

    fn max_transcode_output_len(&self, len: usize) -> Result<usize, CapacityError> {
        Ok(len)
    }

    fn reset(&mut self, _output: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }

    fn transcode(
        &mut self,
        input: &[u8],
        index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        assert_eq!(index, input.len());
        Ok(TranscodeProgress::need_input(crate::nonzero(1), 0, 0))
    }

    fn transcode_eof(
        &mut self,
        _input: &[u8],
        _index: usize,
        _output: &mut [u32],
        _output_index: usize,
    ) -> Result<TranscodeProgress, Self::Error> {
        self.eof_calls += 1;
        Ok(TranscodeProgress::need_output(crate::nonzero(2), 0, 0))
    }

    fn finish(&mut self, _output: &mut [u32], _index: usize) -> Result<usize, Self::Error> {
        Ok(0)
    }
}

#[derive(Clone, Copy)]
enum RefillObservation {
    Immediate,
    RawRead,
    StandardRead,
}

fn assert_at_least_zero_refill_reopens_eof_phase(retry_pending: bool, observation: RefillObservation) {
    let source = ScriptedReadInput {
        events: VecDeque::from([
            ScriptedReadEvent::Eof,
            ScriptedReadEvent::Failure(ErrorKind::BrokenPipe, qubit_io::TransferProgress::AtLeast(0)),
        ]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut output = [0_u32; 1];
    let mut mapper = map_error;
    let mut retry_decoder = EmptyRetryEofDecoder::default();
    let mut complete_decoder = EmptyEofDecoder::default();
    if retry_pending {
        assert_eq!(
            0,
            input
                .transcode(&mut retry_decoder, &mut mapper, &mut output, 0, 1)
                .unwrap()
        );
    } else {
        let mut complete_output = [0_u32; 2];
        assert_eq!(
            2,
            input
                .transcode(&mut complete_decoder, &mut mapper, &mut complete_output, 0, 2)
                .unwrap()
        );
    }

    let error = input
        .fill_until(1)
        .expect_err("uncertain zero-count refill should fail");
    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert!(input.unread().is_empty());

    let eof_calls_before_batch = if retry_pending {
        retry_decoder.eof_calls
    } else {
        complete_decoder.eof_calls
    };
    let mut sentinel = [0xAAAA_u32; 1];
    let error = if retry_pending {
        let error = match observation {
            RefillObservation::Immediate => input
                .transcode(&mut retry_decoder, &mut mapper, &mut sentinel, 0, 1)
                .unwrap_err(),
            RefillObservation::RawRead | RefillObservation::StandardRead => {
                let mut raw = [0_u8; 1];
                let read_error = if matches!(observation, RefillObservation::StandardRead) {
                    Read::read(&mut input, &mut raw).expect_err("standard read must check position recovery")
                } else {
                    // SAFETY: The one-byte output slice is a valid destination
                    // range.
                    unsafe { input.read_unchecked(&mut raw, 0, 1) }.expect_err("raw read must check position recovery")
                };
                assert_eq!(ErrorKind::InvalidData, read_error.kind());
                input
                    .transcode(&mut retry_decoder, &mut mapper, &mut sentinel, 0, 1)
                    .unwrap_err()
            }
        };
        assert_eq!(eof_calls_before_batch, retry_decoder.eof_calls);
        error
    } else {
        let error = match observation {
            RefillObservation::Immediate => input
                .transcode(&mut complete_decoder, &mut mapper, &mut sentinel, 0, 1)
                .unwrap_err(),
            RefillObservation::RawRead | RefillObservation::StandardRead => {
                let mut raw = [0_u8; 1];
                let read_error = if matches!(observation, RefillObservation::StandardRead) {
                    Read::read(&mut input, &mut raw).expect_err("standard read must check position recovery")
                } else {
                    // SAFETY: The one-byte output slice is a valid destination
                    // range.
                    unsafe { input.read_unchecked(&mut raw, 0, 1) }.expect_err("raw read must check position recovery")
                };
                assert_eq!(ErrorKind::InvalidData, read_error.kind());
                input
                    .transcode(&mut complete_decoder, &mut mapper, &mut sentinel, 0, 1)
                    .unwrap_err()
            }
        };
        assert_eq!(eof_calls_before_batch, complete_decoder.eof_calls);
        error
    };
    assert_eq!(ErrorKind::InvalidData, error.kind());
    let recovery = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
        .expect("batch error should retain its transfer error");
    assert!(matches!(
        recovery,
        qubit_io::TransferError::Io {
            cause,
            progress: qubit_io::TransferProgress::Exact(0),
        } if cause.kind() == ErrorKind::InvalidData
            && cause.get_ref().is_some_and(|payload| {
                matches!(payload.downcast_ref::<qubit_io::TransferError>(),
                    Some(qubit_io::TransferError::RecoveryRequired { .. }))
            })
    ));
    assert_eq!([0xAAAA], sentinel);
    assert_eq!(2, input.inner().calls);
}

#[test]
fn test_at_least_zero_refill_reopens_complete_eof_before_raw_read_and_batch() {
    assert_at_least_zero_refill_reopens_eof_phase(false, RefillObservation::RawRead);
}

#[test]
fn test_at_least_zero_refill_reopens_complete_eof_before_standard_read_and_batch() {
    assert_at_least_zero_refill_reopens_eof_phase(false, RefillObservation::StandardRead);
}

#[test]
fn test_at_least_zero_refill_reopens_retry_eof_before_raw_read_and_batch() {
    assert_at_least_zero_refill_reopens_eof_phase(true, RefillObservation::RawRead);
}

#[test]
fn test_at_least_zero_refill_reopens_retry_eof_before_standard_read_and_batch() {
    assert_at_least_zero_refill_reopens_eof_phase(true, RefillObservation::StandardRead);
}

#[test]
fn test_at_least_zero_refill_reopens_complete_eof_before_immediate_batch() {
    assert_at_least_zero_refill_reopens_eof_phase(false, RefillObservation::Immediate);
}

#[test]
fn test_at_least_zero_refill_reopens_retry_eof_before_immediate_batch() {
    assert_at_least_zero_refill_reopens_eof_phase(true, RefillObservation::Immediate);
}

#[derive(Clone, Copy)]
enum NestedFailurePath {
    Refill,
    RawRead,
    StandardRead,
}

fn assert_nested_recovery_reopens_eof_phase(retry_pending: bool, path: NestedFailurePath) {
    let source = ScriptedReadInput {
        events: VecDeque::from([
            ScriptedReadEvent::Eof,
            ScriptedReadEvent::NestedRecoveryRequired,
            ScriptedReadEvent::RecoveryRequired,
        ]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut mapper = map_error;
    let mut output = [0_u32; 2];
    let mut decoder = EmptyRetryEofDecoder::default();
    if retry_pending {
        assert_eq!(
            0,
            input.transcode(&mut decoder, &mut mapper, &mut output, 0, 1).unwrap()
        );
    } else {
        let mut complete_decoder = EmptyEofDecoder::default();
        assert_eq!(
            2,
            input
                .transcode(&mut complete_decoder, &mut mapper, &mut output, 0, 2)
                .unwrap()
        );
        decoder.eof_calls = complete_decoder.eof_calls;
    }
    let eof_calls = decoder.eof_calls;

    let first_error = match path {
        NestedFailurePath::Refill => input.fill_until(1).unwrap_err(),
        NestedFailurePath::RawRead => {
            let mut raw = [0_u8; 1];
            // SAFETY: The one-byte output slice is a valid destination range.
            unsafe { input.read_unchecked(&mut raw, 0, 1) }.unwrap_err()
        }
        NestedFailurePath::StandardRead => {
            let mut raw = [0xA5_u8; 1];
            Read::read(&mut input, &mut raw).unwrap_err()
        }
    };
    assert_eq!(
        if matches!(path, NestedFailurePath::StandardRead) {
            ErrorKind::Other
        } else {
            ErrorKind::Interrupted
        },
        first_error.kind()
    );
    if matches!(path, NestedFailurePath::StandardRead) {
        assert_eq!(2, input.inner().calls);
    }
    let first_transfer = first_error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
        .expect("first I/O error should retain the transfer failure");
    assert!(matches!(
        first_transfer,
        qubit_io::TransferError::Io { cause, progress: qubit_io::TransferProgress::Exact(0) }
            if cause.get_ref().is_some_and(|inner| {
                inner.downcast_ref::<qubit_io::TransferError>().is_some_and(|error| {
                    matches!(error, qubit_io::TransferError::RecoveryRequired { .. })
                })
            })
    ));

    let batch_error = input
        .transcode(&mut decoder, &mut mapper, &mut output, 0, 1)
        .expect_err("batch must expose the pending position recovery error");
    let recovery = batch_error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<qubit_io::TransferError>())
        .expect("batch error should retain the structured transfer failure");
    assert!(matches!(recovery, qubit_io::TransferError::RecoveryRequired { .. }));
    assert_eq!(eof_calls, decoder.eof_calls);
    assert_eq!(3, input.inner().calls);
}

#[test]
fn test_nested_recovery_reopens_complete_eof_before_refill_raw_read_and_batch() {
    for path in [
        NestedFailurePath::Refill,
        NestedFailurePath::RawRead,
        NestedFailurePath::StandardRead,
    ] {
        assert_nested_recovery_reopens_eof_phase(false, path);
    }
}

#[test]
fn test_nested_recovery_reopens_retry_eof_before_refill_raw_read_and_batch() {
    for path in [
        NestedFailurePath::Refill,
        NestedFailurePath::RawRead,
        NestedFailurePath::StandardRead,
    ] {
        assert_nested_recovery_reopens_eof_phase(true, path);
    }
}

#[test]
fn test_exact_zero_io_error_preserves_eof_phase() {
    for retry_pending in [false, true] {
        let source = ScriptedReadInput {
            events: VecDeque::from([
                ScriptedReadEvent::Eof,
                ScriptedReadEvent::Failure(ErrorKind::BrokenPipe, qubit_io::TransferProgress::Exact(0)),
                ScriptedReadEvent::Eof,
            ]),
            calls: 0,
        };
        let mut input = TranscodeDecodeInput::with_capacity(source, 1);
        let mut mapper = map_error;
        let mut output = [0_u32; 2];
        let mut decoder = EmptyRetryEofDecoder::default();
        if retry_pending {
            assert_eq!(
                0,
                input.transcode(&mut decoder, &mut mapper, &mut output, 0, 1).unwrap()
            );
        } else {
            let mut complete_decoder = EmptyEofDecoder::default();
            assert_eq!(
                2,
                input
                    .transcode(&mut complete_decoder, &mut mapper, &mut output, 0, 2)
                    .unwrap()
            );
            decoder.eof_calls = complete_decoder.eof_calls;
        }
        let error = input
            .fill_until(1)
            .expect_err("ordinary exact-zero I/O failure must be reported");
        assert_eq!(ErrorKind::BrokenPipe, error.kind());
        let reads_after_error = input.inner().calls;
        let eof_calls_after_error = decoder.eof_calls;
        output.fill(0xAAAA);
        assert_eq!(
            0,
            input.transcode(&mut decoder, &mut mapper, &mut output, 0, 1).unwrap()
        );
        assert_eq!([0xAAAA; 2], output);
        assert_eq!(reads_after_error, input.inner().calls);
        assert_eq!(eof_calls_after_error + usize::from(retry_pending), decoder.eof_calls);
    }
}

#[test]
fn test_buffered_decode_input_reads_one_codec_value() {
    let input = ChunkedInput::new(vec![vec![0x1234], vec![0x5678, 0x9abc]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = FixedPairCodec;

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("one codec value should decode across refills");

    assert_eq!(0x1234_5678, value);
    assert!(input.unread().is_empty());
    assert!(
        input.fill_until(1).expect("tail refill should succeed"),
        "tail unit should remain readable after one value"
    );
    assert_eq!(&[0x9abc], input.unread());
}

#[test]
fn test_buffered_decode_input_strict_decode_accepts_non_default_values() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = NonDefaultValueCodec;

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("strict decoding should not require default values");

    assert_eq!(NonDefaultValue(0x1234), value);
}

#[test]
fn test_buffered_decode_input_owned_decode_runs_complete_lifecycle() {
    let input = ChunkedInput::new(vec![vec![0x1234, 0x5678]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = DecodeLifecycleCodec::default();

    let first = input
        .read_decoded_lifecycle_with(&mut codec, map_codec_error)
        .expect("first value should complete its decode lifecycle");
    let second = input
        .read_decoded_lifecycle_with(&mut codec, map_codec_error)
        .expect("second value should start a fresh decode lifecycle");

    assert_eq!(&0x1234, first.value());
    assert_eq!(&0x5678, second.value());
}

#[test]
fn test_buffered_decode_input_rejects_lifecycle_output_before_reading() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = DecodeLifecycleCodec::default();

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("strict decoding must reject lifecycle output");

    assert_eq!(ErrorKind::Unsupported, error.kind());
    assert_eq!(0, input.inner().reads);
    assert_eq!(0, codec.state);

    let output = input
        .read_decoded_lifecycle_with(&mut codec, map_codec_error)
        .expect("lifecycle decoding should remain retryable");
    assert_eq!(&0x1234, output.value());
}

#[test]
fn test_buffered_decode_input_preserves_owned_decode_lifecycle_output() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = DecodeLifecycleCodec::default();

    let output = input
        .read_decoded_lifecycle_with(&mut codec, map_codec_error)
        .expect("complete lifecycle output should be preserved");

    assert_eq!(&[0xaaaa], output.reset());
    assert_eq!(&0x1234, output.value());
    assert_eq!(&[0xbbbb], output.finish());
    assert_eq!((vec![0xaaaa], 0x1234, vec![0xbbbb]), output.into_parts(),);
}

#[test]
fn test_buffered_decode_input_owned_lifecycle_uses_input_scratch() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 0);
    let mut codec = DecodeLifecycleCodec::default();

    let output = input
        .read_decoded_lifecycle_with(&mut codec, map_codec_error)
        .expect("scratch decode should complete its lifecycle");

    assert_eq!(&0x1234, output.value());
}

#[test]
fn test_buffered_decode_input_writes_decode_lifecycle_output_to_separate_scratch() {
    let input = ChunkedInput::new(vec![vec![0x1234, 0x5678]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = DecodeLifecycleCodec::default();
    let mut reset_output = [0_u32; 1];
    let mut finish_output = [0_u32; 1];

    let first = input
        .read_decoded_lifecycle_with_scratch(&mut codec, &mut reset_output, &mut finish_output, map_codec_error)
        .expect("first value should use caller-provided lifecycle storage");
    let second = input
        .read_decoded_lifecycle_with_scratch(&mut codec, &mut reset_output, &mut finish_output, map_codec_error)
        .expect("second value should reuse caller-provided lifecycle storage");

    assert_eq!((0x1234, 1, 1), first.into_parts());
    assert_eq!((0x5678, 1, 1), second.into_parts());
    assert_eq!([0xaaaa], reset_output);
    assert_eq!([0xbbbb], finish_output);
}

#[test]
fn test_buffered_decode_input_lifecycle_rejects_short_reset_storage() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = DecodeLifecycleCodec::default();
    let mut reset_output = [];
    let mut finish_output = [0_u32; 1];
    let mut mapper_calls = 0;

    let error = input
        .read_decoded_lifecycle_with_scratch(&mut codec, &mut reset_output, &mut finish_output, |_| {
            mapper_calls += 1;
            Error::other("unexpected mapper call")
        })
        .expect_err("short reset output must be rejected");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert_eq!(
        "decode reset output is shorter than the codec reset bound",
        error.to_string(),
    );
    assert_eq!(0, input.inner().reads);
    assert_eq!(0, codec.state);
    assert_eq!(0, mapper_calls);
    assert!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
            .is_none()
    );
}

#[test]
fn test_buffered_decode_input_lifecycle_rejects_short_finish_storage() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = DecodeLifecycleCodec::default();
    let mut reset_output = [0_u32; 1];
    let mut finish_output = [];
    let mut mapper_calls = 0;

    let error = input
        .read_decoded_lifecycle_with_scratch(&mut codec, &mut reset_output, &mut finish_output, |_| {
            mapper_calls += 1;
            Error::other("unexpected mapper call")
        })
        .expect_err("short finish output must be rejected");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert_eq!(
        "decode finish output is shorter than the codec finish bound",
        error.to_string(),
    );
    assert_eq!(0, input.inner().reads);
    assert_eq!(0, codec.state);
    assert_eq!(0, mapper_calls);
    assert!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
            .is_none()
    );
}

#[test]
fn test_buffered_decode_input_lifecycle_scratch_accepts_non_default_values() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = NonDefaultValueCodec;
    let mut reset_output = [];
    let mut finish_output = [];

    let progress = input
        .read_decoded_lifecycle_with_scratch(&mut codec, &mut reset_output, &mut finish_output, map_codec_error)
        .expect("stateless codecs should not require default values");

    assert_eq!(&NonDefaultValue(0x1234), progress.value());
}

#[test]
fn test_buffered_decode_input_lifecycle_maps_lifecycle_errors() {
    for (mode, expected) in [
        (DecodeLifecycleMode::ResetError, "bad output index"),
        (DecodeLifecycleMode::FinishError, "bad input index"),
    ] {
        let input = ChunkedInput::new(vec![vec![0x1234]]);
        let mut input = TranscodeDecodeInput::with_capacity(input, 1);
        let mut codec = DecodeLifecycleCodec { state: 0, mode };

        let error = input
            .read_decoded_lifecycle_with(&mut codec, map_codec_error)
            .expect_err("configured lifecycle stage should fail");

        assert_eq!(ErrorKind::InvalidData, error.kind());
        let context = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
            .expect("codec failure should retain its lifecycle phase");
        assert_eq!(expected, context.source().to_string());
        assert_eq!(None, context.input_index());
    }
}

#[test]
fn test_buffered_decode_input_lifecycle_preserves_mapped_error_once() {
    for (mode, expected_phase, expected_source) in [
        (DecodeLifecycleMode::ResetError, 0, PairDecodeError::BadOutputIndex),
        (DecodeLifecycleMode::MainError, 1, PairDecodeError::BadInputIndex),
        (DecodeLifecycleMode::FinishError, 2, PairDecodeError::BadInputIndex),
    ] {
        let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![0x1234]]), 1);
        assert!(input.fill_until(1).expect("buffer input"));
        let mut codec = DecodeLifecycleCodec { state: 0, mode };
        let mut mapper_calls = 0;
        let error = input
            .read_decoded_lifecycle_with(&mut codec, |source| {
                mapper_calls += 1;
                Error::new(ErrorKind::PermissionDenied, source)
            })
            .expect_err("configured lifecycle stage should fail");

        assert_eq!(1, mapper_calls);
        assert_eq!(ErrorKind::PermissionDenied, error.kind());
        let context = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
            .expect("codec failure should retain its lifecycle phase");
        assert_eq!(ErrorKind::PermissionDenied, context.source().kind());
        assert_eq!(
            Some(&expected_source),
            context
                .source()
                .get_ref()
                .and_then(|source| source.downcast_ref::<PairDecodeError>()),
        );
        match (expected_phase, context) {
            (0, TranscodeDomainError::Reset { .. }) => assert_eq!(0, codec.state),
            (
                1,
                TranscodeDomainError::Main {
                    input_index: 0,
                    input_consumed: None,
                    ..
                },
            ) => {
                assert_eq!(2, codec.state);
            }
            (2, TranscodeDomainError::Finish { .. }) => assert_eq!(2, codec.state),
            _ => panic!("reported lifecycle phase must match the failing codec operation"),
        }
    }
}

#[test]
fn test_buffered_decode_input_lifecycle_preserves_mapped_os_error() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![0x1234]]), 1);
    assert!(input.fill_until(1).expect("buffer input"));
    let mut codec = DecodeLifecycleCodec {
        state: 0,
        mode: DecodeLifecycleMode::MainError,
    };
    let error = input
        .read_decoded_lifecycle_with(&mut codec, |_| Error::from_raw_os_error(5))
        .expect_err("configured main decode should fail");

    assert_eq!(Error::from_raw_os_error(5).kind(), error.kind());
    assert_eq!(None, error.raw_os_error());
    let context = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
        .expect("codec failure should retain its lifecycle phase");
    assert!(matches!(context, TranscodeDomainError::Main { input_index: 0, .. }));
    assert_eq!(Some(5), context.source().raw_os_error());
}

#[test]
fn test_read_decoded_finish_error_consumes_main_value() {
    for scratch in [false, true] {
        let source = ChunkedInput::new(vec![vec![0x1234, 0x5678]]);
        let mut input = TranscodeDecodeInput::with_capacity(source, 2);
        assert!(input.fill_until(2).expect("buffer both values"));
        let mut codec = DecodeLifecycleCodec {
            state: 0,
            mode: DecodeLifecycleMode::FinishError,
        };
        let mut reset = [u32::MAX];
        let mut finish = [u32::MAX];
        let error = if scratch {
            input
                .read_decoded_lifecycle_with_scratch(&mut codec, &mut reset, &mut finish, map_codec_error)
                .expect_err("finish should fail after main decode")
        } else {
            input
                .read_decoded_lifecycle_with(&mut codec, map_codec_error)
                .expect_err("finish should fail after main decode")
        };
        assert_eq!(ErrorKind::InvalidData, error.kind());
        let context = error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
            .expect("finish failure should retain its lifecycle phase");
        assert!(matches!(context, TranscodeDomainError::Finish { .. }));
        assert_eq!("bad input index", context.source().to_string());
        assert_eq!(None, context.input_index());
        assert_eq!(&[0x5678], input.unread());
        assert_eq!(2, codec.state);
        if scratch {
            assert_eq!([0xaaaa], reset);
            assert_eq!([u32::MAX], finish);
        }
        let mut fresh_codec = DecodeLifecycleCodec::default();
        let next = input
            .read_decoded_lifecycle_with(&mut fresh_codec, map_codec_error)
            .expect("a fresh codec should decode the next source value");
        assert_eq!(&0x5678, next.value());
        assert!(input.unread().is_empty());
    }
}

#[test]
fn test_read_decoded_main_error_retains_phase_and_window_index() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![0x1234]]), 1);
    assert!(input.fill_until(1).expect("buffer input"));
    let mut codec = DecodeLifecycleCodec {
        state: 0,
        mode: DecodeLifecycleMode::MainError,
    };
    let error = input
        .read_decoded_lifecycle_with(&mut codec, map_codec_error)
        .expect_err("configured main decode should fail");
    let context = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
        .expect("main decode failure should retain its phase");
    assert!(matches!(context, TranscodeDomainError::Main { .. }));
    assert_eq!(Some(0), context.input_index());
    assert_eq!("bad input index", context.source().to_string());
    assert_eq!(2, codec.state);
}

#[test]
#[should_panic(expected = "Codec::decode_reset wrote beyond its reset bound")]
fn test_buffered_decode_input_read_decoded_panics_on_reset_overreport() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = DecodeLifecycleCodec {
        state: 0,
        mode: DecodeLifecycleMode::ResetOverreport,
    };

    let _ = input.read_decoded_lifecycle_with(&mut codec, map_codec_error);
}

#[test]
#[should_panic(expected = "Codec::decode_finish wrote beyond its finish bound")]
fn test_buffered_decode_input_read_decoded_panics_on_finish_overreport() {
    let input = ChunkedInput::new(vec![vec![0x1234]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = DecodeLifecycleCodec {
        state: 0,
        mode: DecodeLifecycleMode::FinishOverreport,
    };

    let _ = input.read_decoded_lifecycle_with(&mut codec, map_codec_error);
}

#[test]
fn test_buffered_decode_input_returns_zero_for_zero_count() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    let read = decode_with(&mut input, &mut decoder, &mut output, 0, 0).expect("zero-count read should be a no-op");

    assert_eq!(0, read);
    assert_eq!([0], output);
}

#[test]
fn test_buffered_decode_input_transcode_respects_output_range() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut mapper: fn(TranscodeDecodeError<PairDecodeError>) -> Error = map_error;
    let mut output = [0_u32; 1];

    let read = input
        .transcode(&mut decoder, &mut mapper, &mut output, 0, 1)
        .expect("checked decode should accept a valid output range");

    assert_eq!(1, read);
    assert_eq!([0x0001_0002], output);
}

#[test]
fn test_buffered_decode_input_transcode_rejects_invalid_output_range() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut mapper: fn(TranscodeDecodeError<PairDecodeError>) -> Error = map_error;
    let mut output = [0_u32; 1];

    let error = input
        .transcode(&mut decoder, &mut mapper, &mut output, 1, 1)
        .expect_err("invalid output range should be rejected before decoding");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert_eq!("decoded output range exceeds destination buffer", error.to_string(),);
}

#[test]
fn test_buffered_decode_input_decodes_across_refills() {
    let input = ChunkedInput::new(vec![vec![0x0001], vec![0x0002, 0x0003, 0x0004]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 2];
    let read = decode_with(&mut input, &mut decoder, &mut output, 0, 2).expect("decode input should produce values");

    assert_eq!(2, read);
    assert_eq!([0x0001_0002, 0x0003_0004], output);
}

#[test]
fn test_buffered_decode_input_returns_partial_at_clean_eof_before_finish() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 2];
    let read = decode_with(&mut input, &mut decoder, &mut output, 0, 2)
        .expect("complete value should be returned before final EOF");

    assert_eq!(1, read);
    assert_eq!(0x0001_0002, output[0]);
}

#[test]
fn test_buffered_decode_input_stops_when_output_is_full() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003, 0x0004]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    let mut output = [0_u32; 1];
    let read = decode_with(&mut input, &mut decoder, &mut output, 0, 1).expect("full output should stop decoding");

    assert_eq!(1, read);
    assert_eq!([0x0001_0002], output);
}

#[test]
fn test_full_output_pair_decoder_preserves_tail_without_refilling() -> IoResult<()> {
    let source = ChunkedInput::failing_after(vec![vec![1, 2, 3]], 1);
    let mut input = TranscodeDecodeInput::with_capacity(source, 3);
    let mut decoder = PairDecoder;
    let mut output = [0_u32; 3];
    let written = decode_with(&mut input, &mut decoder, &mut output, 1, 1)?;

    assert_eq!(1, written, "the requested value is complete");
    assert_eq!([0, 0x0001_0002, 0], output);
    assert_eq!(&[3], input.unread(), "the next prefix remains buffered");
    let (source, unread) = input.into_parts();
    assert_eq!(1, source.reads, "no second read is needed");
    assert_eq!(&[3], unread.readable());
    Ok(())
}

#[test]
fn test_full_output_codec_decoder_preserves_tail_without_refilling() -> IoResult<()> {
    let source = ChunkedInput::failing_after(vec![vec![1, 2, 3]], 1);
    let mut input = TranscodeDecodeInput::with_capacity(source, 3);
    let mut decoder = CodecTranscodeDecoder::new(FixedPairCodec);
    decoder.reset(&mut [], 0).expect("initialize decoder");
    let mut output = [0_u32; 3];
    let mut mapper = map_error;
    let written = input.transcode(&mut decoder, &mut mapper, &mut output, 1, 1)?;

    assert_eq!(1, written, "the requested value is complete");
    assert_eq!([0, 0x0001_0002, 0], output);
    assert_eq!(&[3], input.unread(), "the next prefix remains buffered");
    let (source, unread) = input.into_parts();
    assert_eq!(1, source.reads, "no second read is needed");
    assert_eq!(&[3], unread.readable());
    Ok(())
}

#[test]
fn test_buffered_decode_input_reports_initial_refill_errors() {
    let input = FailingInput;
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    let error =
        decode_with(&mut input, &mut decoder, &mut output, 0, 1).expect_err("input refill error should be returned");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_decode_input_reports_transcoder_errors() {
    let input = ChunkedInput::new(vec![vec![0x0001]]);
    let mut decoder = FailingTranscodeDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    let error = decode_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("decoder error should be mapped to I/O error");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("BadInputIndex"));
}

#[test]
fn test_buffered_decode_input_rejects_overreported_read_progress() {
    let input = ChunkedInput::new(vec![vec![0x0001]]);
    let mut decoder = OverreadingProgressDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    let error = decode_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("overreported input progress should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("consumed"));
    assert!(error.to_string().contains("only"));
}

#[test]
fn test_buffered_decode_input_rejects_overreported_write_progress() {
    let input = ChunkedInput::new(vec![vec![0x0001]]);
    let mut decoder = OverwritingProgressDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    let error = decode_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("overreported output progress should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("wrote"));
    assert!(error.to_string().contains("output slots"));
}

#[test]
fn test_buffered_decode_input_rejects_overflowing_need_input() {
    let input = ChunkedInput::new(vec![vec![0x0001]]);
    let mut decoder = OverflowingNeedInputDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    let error = decode_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("satisfied NeedInput requirement should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("reported required"));
}

#[test]
fn test_buffered_decode_input_reports_refill_errors_after_need_input() {
    let input = ErrorAfterFirstReadInput::default();
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    let error = decode_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("NeedInput refill error should be returned");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_decode_input_reports_incomplete_eof_after_partial_output() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 2];
    let error = decode_with(&mut input, &mut decoder, &mut output, 0, 2)
        .expect_err("incomplete EOF tail should be reported by the decoder");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(0x0001_0002, output[0]);
    assert_eq!(1, input.unread_len());
}

#[test]
fn test_buffered_decode_input_consumes_incomplete_tail() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 2];
    let _ = decode_with(&mut input, &mut decoder, &mut output, 0, 2)
        .expect_err("incomplete EOF tail should stay buffered after rejection");
    assert_eq!(1, input.unread_len());

    input.consume(1);
    assert_eq!(0, input.unread_len());
    let available = input.unread_len();
    input.consume(available);
    assert_eq!(0, available);
}

#[test]
fn test_buffered_decode_input_consume_available_discards_tail() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003]]);
    let mut decoder = PairDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 2];
    let _ = decode_with(&mut input, &mut decoder, &mut output, 0, 2)
        .expect_err("incomplete EOF tail should stay buffered after rejection");

    let available = input.unread_len();
    input.consume(available);
    assert_eq!(1, available);
    assert_eq!(0, input.unread_len());
}

#[test]
fn test_buffered_decode_input_reports_insufficient_finish_output() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = TwoUnitFinishDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];

    let error = finish_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("one-shot finish should require the full finish bound");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("insufficient output"));
}

#[test]
fn test_buffered_decode_input_rejects_finish_count_below_finish_bound() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = TwoUnitFinishDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 2];

    let error =
        finish_with(&mut input, &mut decoder, &mut output, 0, 1).expect_err("count must cap the finish output range");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("insufficient output"));
    assert_eq!([0, 0], output);
}

#[test]
fn test_buffered_decode_input_finish_rejects_invalid_output_range() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = FinishDecoder::default();
    let input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut mapper: fn(TranscodeDecodeError<PairDecodeError>) -> Error = map_error;
    let mut output = [0_u32; 1];

    let error = input
        .finish(&mut decoder, &mut mapper, &mut output, 1, 1)
        .expect_err("invalid finish output range should be rejected");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
    assert_eq!("finish output range exceeds destination buffer", error.to_string(),);
}

#[test]
#[should_panic(expected = "finish wrote beyond its bound")]
fn test_buffered_decode_input_finish_panics_when_decoder_overreports_bound() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = OverreportingFinishDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut output = [0_u32; 1];

    let _ = finish_with(&mut input, &mut decoder, &mut output, 0, 1);
}

#[test]
fn test_buffered_decode_input_maps_finish_capacity_bound_error() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = CapacityBoundDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];

    let error = finish_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("finish bound overflow should be mapped to I/O error");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("output length overflow"));
}

#[test]
fn test_buffered_decode_input_maps_finish_failure_variants() {
    for failure in [FinishFailure::Capacity, FinishFailure::InvalidIndex] {
        let input = ChunkedInput::new(Vec::new());
        let mut decoder = FailingFinishDecoder { failure };
        let mut input = TranscodeDecodeInput::with_capacity(input, 3);
        let mut output = [0_u32; 1];

        let error = finish_with(&mut input, &mut decoder, &mut output, 0, 1)
            .expect_err("finish failure should be mapped to I/O error");

        assert_eq!(ErrorKind::InvalidData, error.kind());
    }
}

#[test]
fn test_buffered_decode_input_finishes_decoder_at_clean_eof() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = FinishDecoder::default();
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];
    assert_eq!(Ok(1), decoder.max_finish_output_len());
    let read =
        decode_with(&mut input, &mut decoder, &mut output, 0, 1).expect("clean EOF should report no decoded values");
    assert_eq!(0, read);

    let read = finish_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect("caller-owned decoder should finish explicitly");
    assert_eq!(1, read);
    assert_eq!([0xfeed_beef], output);

    let read = finish_with(&mut input, &mut decoder, &mut output, 0, 1).expect("finished decoder should report EOF");
    assert_eq!(0, read);
    assert_eq!(Ok(1), decoder.max_finish_output_len());
}

#[test]
fn test_buffered_decode_input_delegates_zero_width_finish_at_clean_eof() {
    let input = ChunkedInput::new(Vec::new());
    let mut decoder = ZeroWidthFailingFinishDecoder;
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut output = [0_u32; 1];

    let error = finish_with(&mut input, &mut decoder, &mut output, 0, 1)
        .expect_err("zero-width finish errors should not be skipped");
    assert_eq!(ErrorKind::InvalidData, error.kind());
}

#[test]
fn test_buffered_decode_input_takes_decoder_per_call() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003, 0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    let mut first_decoder = PairDecoder;
    let mut second_decoder = PairDecoder;
    let mut mapper: fn(TranscodeDecodeError<PairDecodeError>) -> Error = map_error;
    let mut output = [0_u32; 2];
    let first = input
        .transcode(&mut first_decoder, &mut mapper, &mut output, 0, 1)
        .expect("first decoder should read one value");
    let second = input
        .transcode(&mut second_decoder, &mut mapper, &mut output, 1, 1)
        .expect("second decoder should continue from the same buffer");

    assert_eq!(1, first);
    assert_eq!(1, second);
    assert_eq!([0x0001_0002, 0x0003_0004], output);
}

#[test]
fn test_buffered_decode_input_exposes_buffer_capacity_and_fill_until() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);

    assert!(input.capacity() >= 4);
    assert_eq!(0, input.unread_len());

    let filled = input.fill_until(2).expect("fill should read buffered units");
    assert!(filled);
    assert_eq!(2, input.unread_len());
}

/// Verifies that an explicit refill can grow the owned decode buffer.
#[test]
fn test_buffered_decode_input_fill_until_grows_buffer() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![0x0001, 0x0002]]), 1);

    assert!(input.fill_until(2).expect("refill should grow the buffer"));
    assert_eq!(&[0x0001, 0x0002], input.unread());

    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![]), 1);
    let error = input
        .fill_until(usize::MAX)
        .expect_err("an impossible refill should fail");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());
}

/// Verifies one-step decoding and the clean-EOF result of the input adapter.
#[test]
fn test_buffered_decode_input_transcode_step_reports_progress_and_eof() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![0x0001, 0x0002]]), 2);
    let mut decoder = PairDecoder;
    let mut mapper = map_error;
    let mut output = [0_u32; 1];

    assert_eq!(
        Some(TranscodeProgress::complete(2, 1)),
        input
            .transcode_step(&mut decoder, &mut mapper, &mut output, 0, 1)
            .expect("one-step decode should succeed"),
    );
    assert_eq!([0x0001_0002], output);
    assert_eq!(
        None,
        input
            .transcode_step(&mut decoder, &mut mapper, &mut output, 0, 1)
            .expect("clean EOF should return no step"),
    );

    assert_eq!(
        Some(TranscodeProgress::complete(0, 0)),
        input
            .transcode_step(&mut decoder, &mut mapper, &mut output, 0, 0)
            .expect("zero-count step should complete immediately"),
    );

    let error = input
        .transcode_step(&mut decoder, &mut mapper, &mut output, 2, 1)
        .expect_err("an invalid step output range should fail");
    assert_eq!(ErrorKind::InvalidInput, error.kind());
}

#[test]
fn test_step_temporary_zero_keeps_batch_window_open() {
    let source = CountedChunkedByteInput {
        events: VecDeque::from([None, Some(vec![7_u8])]),
        calls: 0,
    };
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut output = [u32::MAX; 2];

    assert_eq!(
        None,
        input
            .transcode_step(&mut decoder, &mut mapper, &mut output, 0, 2)
            .unwrap()
    );
    assert_eq!(1, input.inner().calls);
    assert_eq!([u32::MAX; 2], output);
    assert_eq!(0, decoder.eof_calls);

    assert_eq!(
        2,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    assert_eq!(3, input.inner().calls);
    assert_eq!([7, 8], output);
    assert_eq!(1, decoder.eof_calls);
}

#[test]
fn test_buffered_decode_input_transcode_eof_step_consumes_buffered_tail() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![0x1234]]), 1);
    assert!(input.fill_until(1).expect("buffer the EOF tail"));
    let mut decoder = EofTailDecoder;
    let mut mapper = map_error;
    let mut output = [0_u32; 1];

    assert_eq!(
        TranscodeProgress::complete(0, 0),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 0)
            .expect("zero-count EOF step should complete immediately"),
    );

    let progress = input
        .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 1)
        .expect("EOF step should decode and consume the buffered tail");

    assert_eq!(TranscodeProgress::complete(1, 1), progress);
    assert_eq!([0x1234], output);
    assert_eq!(0, input.unread_len());

    assert_eq!(
        TranscodeProgress::complete(0, 0),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 1)
            .expect("empty EOF step should complete immediately"),
    );
    let error = input
        .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 1, 1)
        .expect_err("invalid EOF output range must fail");
    assert_eq!(ErrorKind::InvalidInput, error.kind());
}

#[test]
fn test_buffered_decode_input_dispatches_empty_eof_and_retries_output() {
    let mut input = TranscodeDecodeInput::new(Cursor::new(Vec::<u8>::new()));
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut output = [0_u32; 2];

    assert_eq!(
        TranscodeProgress::complete(0, 0),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 0)
            .expect("zero output capacity should not dispatch EOF"),
    );
    assert_eq!(0, decoder.eof_calls);

    assert_eq!(
        TranscodeProgress::need_output(crate::nonzero(2), 0, 0),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 1)
            .expect("empty EOF must reach the decoder and report its output requirement"),
    );
    assert_eq!(1, decoder.eof_calls);

    assert_eq!(
        TranscodeProgress::complete(0, 2),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 2)
            .expect("EOF output should complete after providing sufficient capacity"),
    );
    assert_eq!([42, 43], output);
    assert_eq!(2, decoder.eof_calls);
    assert_eq!(
        TranscodeProgress::complete(0, 0),
        input
            .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 2)
            .expect("completed EOF should be idempotent"),
    );
    assert_eq!(
        0,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    assert_eq!(2, decoder.eof_calls);
}

#[test]
fn test_batch_eof_complete_deduplicates_exact_and_short_returns() {
    for count in [2, 3] {
        let mut input = TranscodeDecodeInput::new(Cursor::new(vec![9_u8]));
        let mut decoder = EmptyEofDecoder::default();
        let mut mapper = map_error;
        let mut output = [0_u32; 3];

        assert_eq!(
            2,
            input
                .transcode(&mut decoder, &mut mapper, &mut output, 0, count)
                .unwrap()
        );
        assert_eq!(1, decoder.eof_calls);
        assert_eq!(
            0,
            input
                .transcode(&mut decoder, &mut mapper, &mut output, 0, count)
                .unwrap()
        );
        assert_eq!(
            TranscodeProgress::complete(0, 0),
            input
                .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, count)
                .unwrap(),
        );
        assert_eq!(1, decoder.eof_calls);
    }
}

#[test]
fn test_completed_eof_dispatches_again_for_new_input_window() {
    let source = ChunkedByteInput(VecDeque::from([Some(vec![7_u8]), None, Some(vec![8_u8])]));
    let mut input = TranscodeDecodeInput::with_capacity(source, 1);
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut output = [0_u32; 2];

    assert_eq!(
        2,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    assert_eq!(1, decoder.eof_calls);
    assert!(input.fill_until(1).unwrap());
    assert_eq!(
        0,
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap()
    );
    assert_eq!(2, decoder.eof_calls);
}

#[test]
fn test_buffered_decode_input_transcode_dispatches_empty_eof_event() {
    let mut input = TranscodeDecodeInput::new(Cursor::new(vec![9_u8]));
    let mut decoder = EmptyEofDecoder::default();
    let mut mapper = map_error;
    let mut output = [0_u32; 2];

    assert_eq!(
        2,
        input
            .transcode(&mut decoder, &mut mapper, &mut output, 0, 2)
            .expect("complete input should be followed by an empty EOF event"),
    );
    assert_eq!([9, 10], output);
    assert_eq!(1, decoder.eof_calls);
}

#[test]
fn test_review_batch_zero_can_mean_eof_output_backpressure() {
    let mut input = TranscodeDecodeInput::new(Cursor::new(Vec::<u8>::new()));
    let mut decoder = EmptyEofDecoder::default();
    decoder.reset(&mut [], 0).expect("reset");
    let mut mapper = map_error;
    let mut output = [0_u32; 2];

    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 1).unwrap(),
        0
    );
    assert!(!decoder.emitted, "zero output must leave EOF output pending");
    assert_eq!(
        input.transcode(&mut decoder, &mut mapper, &mut output, 0, 2).unwrap(),
        2
    );
    assert_eq!(output, [42, 43]);
    assert!(decoder.emitted);
}

#[test]
fn test_review_eof_step_preserves_output_requirement() {
    let mut input = TranscodeDecodeInput::new(Cursor::new(Vec::<u8>::new()));
    let mut decoder = EmptyEofDecoder::default();
    decoder.reset(&mut [], 0).expect("reset");
    let mut mapper = map_error;
    let mut output = [0_u32; 2];

    // The empty source is already known to be at EOF; this method does not read
    // it.
    let progress = input
        .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 1)
        .unwrap();
    assert_eq!(progress, TranscodeProgress::need_output(crate::nonzero(2), 0, 0));
    let progress = input
        .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 2)
        .unwrap();
    assert_eq!(progress, TranscodeProgress::complete(0, 2));
    assert_eq!(output, [42, 43]);
}

#[test]
fn test_buffered_decode_input_transcode_uses_eof_for_a_short_tail() {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![0x1234]]), 1);
    let mut decoder = EofTailDecoder;
    let mut mapper = map_error;
    let mut output = [0_u32; 1];

    assert_eq!(
        1,
        input
            .transcode(&mut decoder, &mut mapper, &mut output, 0, 1)
            .expect("streaming transcode should resolve the EOF tail"),
    );
    assert_eq!([0x1234], output);
}

#[test]
fn test_sync_eof_need_input_is_rejected_before_consumption() -> IoResult<()> {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![1, 2]]), 2);
    assert!(input.fill_until(2)?);
    let mut decoder = EofNeedInputDecoder { eof_read: 1 };
    let mut output = [0_u32; 1];
    let mut mapper = map_error;
    let error = input
        .transcode_eof_step(&mut decoder, &mut mapper, &mut output, 0, 1)
        .expect_err("NeedInput is invalid at EOF");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(&[1, 2], input.unread(), "invalid progress is not committed");
    Ok(())
}

#[test]
fn test_sync_eof_need_input_without_consumption_is_rejected() -> IoResult<()> {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![1]]), 1);
    assert!(input.fill_until(1)?);
    let mut decoder = EofNeedInputDecoder::default();
    let mut mapper = map_error;
    let error = input
        .transcode_eof_step(&mut decoder, &mut mapper, &mut [0_u32; 1], 0, 1)
        .expect_err("NeedInput is invalid at EOF");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(&[1], input.unread());
    Ok(())
}

#[test]
fn test_batch_eof_need_input_is_not_successful_zero() -> IoResult<()> {
    let mut input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![vec![1]]), 1);
    let mut decoder = EofNeedInputDecoder::default();
    let mut mapper = map_error;
    let error = input
        .transcode(&mut decoder, &mut mapper, &mut [0_u32; 1], 0, 1)
        .expect_err("invalid EOF progress must not become Ok(0)");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!(&[1], input.unread());
    Ok(())
}

/// Verifies that a decoder reset rejects an undersized output range.
#[test]
fn test_buffered_decode_input_reset_rejects_insufficient_bound() {
    let input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![]), 1);
    let mut decoder = ResetDecoder::default();
    let mut mapper = map_error;
    let error = input
        .reset(&mut decoder, &mut mapper, &mut [], 0, 0)
        .expect_err("reset should require its declared output bound");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("insufficient output"));

    let mut output = [0_u32; 1];
    let error = input
        .reset(&mut decoder, &mut mapper, &mut output, 2, 0)
        .expect_err("an invalid reset output range should fail");
    assert_eq!(ErrorKind::InvalidInput, error.kind());
}

/// Verifies that allocation failures from the private codec driver are mapped.
#[test]
fn test_buffered_decode_input_maps_codec_driver_allocation_failures() {
    let mut minimum_input = TranscodeDecodeInput::new(Cursor::new(vec![1_u8]));
    let error = minimum_input
        .read_decoded_with(&mut HugeMinimumCodec, |_| {
            Error::new(ErrorKind::InvalidData, "unused codec error")
        })
        .expect_err("minimum-width allocation should fail");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());

    let mut incomplete_input = TranscodeDecodeInput::new(Cursor::new(vec![1_u8]));
    let error = incomplete_input
        .read_decoded_with(&mut HugeIncompleteCodec, |_| {
            Error::new(ErrorKind::InvalidData, "unused codec error")
        })
        .expect_err("incomplete refill allocation should fail");
    assert_eq!(ErrorKind::OutOfMemory, error.kind());
}

#[test]
fn test_buffered_decode_input_copy_unread_and_read_unchecked() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    assert!(input.fill_until(3).expect("fill should succeed"));

    let mut copied = [0_u16; 3];
    // SAFETY: The destination range is valid and does not overlap the buffer.
    unsafe {
        input.copy_unread_to(&mut copied, 0, 2);
    }
    assert_eq!([0x0001, 0x0002, 0], copied);
    assert_eq!(3, input.unread_len());

    let mut read = [0_u16; 2];
    // SAFETY: The destination range is valid.
    let read_count = unsafe { input.read_unchecked(&mut read, 0, 2) }.expect("read should copy unread units");
    assert_eq!(2, read_count);
    assert_eq!([0x0001, 0x0002], read);
    assert_eq!(1, input.unread_len());
}

#[derive(Debug, Default)]
struct InvalidPairReadCodec;

impl Codec for InvalidPairReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        let _ = input[input_index];
        Err(DecodeFailure::invalid(
            PairDecodeError::BadInputIndex,
            crate::nonzero(1),
        ))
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

#[derive(Debug, Default)]
struct GrowingPairReadCodec {
    pass: bool,
    incomplete_attempts: usize,
}

impl Codec for GrowingPairReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 4;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 4;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        let available = input.len().saturating_sub(input_index);
        if !self.pass && available < 4 {
            self.incomplete_attempts += 1;
            return Err(DecodeFailure::incomplete(crate::nonzero(4)));
        }
        self.pass = true;
        let high = input[input_index] as u32;
        let low = input[input_index + 1] as u32;
        Ok(((high << 16) | low, crate::nonzero(2)))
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

#[derive(Debug, Default)]
struct OverconsumeReadCodec;

impl Codec for OverconsumeReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((0, NonZeroUsize::new(3).expect("three units")))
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

#[test]
fn test_buffered_decode_input_read_decoded_reports_unexpected_eof() {
    let input = ChunkedInput::new(Vec::<Vec<u16>>::new());
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = FixedPairCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("empty input should fail before a complete value");

    assert_eq!(ErrorKind::UnexpectedEof, error.kind());
}

#[test]
fn test_buffered_decode_input_maps_incomplete_source_at_eof() {
    let input = ChunkedInput::new(vec![vec![0x0001]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = ContextualIncompleteReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("EOF should preserve the codec incomplete source");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad input index", error.to_string());
    let context = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
        .expect("EOF incomplete codec source should retain the Main phase");
    assert!(matches!(
        context,
        TranscodeDomainError::Main {
            input_index: 0,
            input_consumed: None,
            ..
        }
    ));
    assert!(input.unread().is_empty());
}

#[test]
fn test_buffered_decode_input_read_decoded_maps_invalid_input() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = InvalidPairReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("invalid codec input should be mapped");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad input index", error.to_string());
}

#[test]
fn test_buffered_decode_input_read_decoded_grows_when_value_exceeds_capacity() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003, 0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = FixedPairCodec;

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("decode should grow its persistent buffer across refills");

    assert_eq!(0x0001_0002, value);
    assert!(input.capacity() >= 2);
}

#[test]
fn test_buffered_decode_input_read_decoded_refills_after_incomplete() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002], vec![0x0003, 0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    let mut codec = GrowingPairReadCodec::default();

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("incomplete input should refill before decoding");

    assert_eq!(0x0001_0002, value);
    assert_eq!(1, codec.incomplete_attempts);
    assert_eq!(2, input.inner().reads);
    assert_eq!(&[0x0003, 0x0004], input.unread());
}

#[test]
fn test_buffered_decode_input_read_decoded_rejects_overconsuming_codec() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = OverconsumeReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("codec over-consumption should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("codec consumed units exceed unread window"));
}

#[derive(Debug, Default)]
struct PartialWindowIncompleteCodec;

impl Codec for PartialWindowIncompleteCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 4;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 4;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        let available = input.len().saturating_sub(input_index);
        if available < 4 {
            return Err(DecodeFailure::incomplete(crate::nonzero(4)));
        }
        let high = input[input_index] as u32;
        let low = input[input_index + 1] as u32;
        Ok(((high << 16) | low, crate::nonzero(2)))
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

#[derive(Debug, Default)]
struct OverlongIncompleteReadCodec;

impl Codec for OverlongIncompleteReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::incomplete(crate::nonzero(3)))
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

#[derive(Debug, Default)]
struct OverconsumeInvalidReadCodec;

impl Codec for OverconsumeInvalidReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::invalid(
            PairDecodeError::BadInputIndex,
            NonZeroUsize::new(3).expect("three units"),
        ))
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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ScratchReadMode {
    #[default]
    GrowThenSucceed,
    Succeed,
    Overconsume,
    StuckIncomplete,
    Invalid,
    InvalidOverconsume,
    InvalidUnknown,
}

#[derive(Debug, Default)]
struct ScratchGrowingReadCodec {
    mode: ScratchReadMode,
}

impl ScratchGrowingReadCodec {
    /// Creates the fixture in the selected decode-outcome mode.
    fn with_mode(mode: ScratchReadMode) -> Self {
        Self { mode }
    }
}

impl Codec for ScratchGrowingReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 4;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 4;

    unsafe fn decode(
        &mut self,
        input: &[u16],
        input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        let available = input.len().saturating_sub(input_index);
        match self.mode {
            ScratchReadMode::GrowThenSucceed if available < 3 => {
                return Err(DecodeFailure::incomplete(crate::nonzero(3)));
            }
            ScratchReadMode::StuckIncomplete => {
                return Err(DecodeFailure::incomplete(crate::nonzero(2)));
            }
            ScratchReadMode::Overconsume => {
                return Ok((0, crate::nonzero(5)));
            }
            ScratchReadMode::Invalid => {
                return Err(DecodeFailure::invalid(
                    PairDecodeError::BadInputIndex,
                    crate::nonzero(1),
                ));
            }
            ScratchReadMode::InvalidOverconsume => {
                return Err(DecodeFailure::invalid(
                    PairDecodeError::BadInputIndex,
                    crate::nonzero(5),
                ));
            }
            ScratchReadMode::InvalidUnknown => {
                return Err(DecodeFailure::invalid_unknown(PairDecodeError::BadInputIndex));
            }
            ScratchReadMode::GrowThenSucceed | ScratchReadMode::Succeed => {}
        }
        let high = input[input_index] as u32;
        let low = input[input_index + 1] as u32;
        Ok(((high << 16) | low, crate::nonzero(2)))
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

/// Runs one configured single-value decode and returns its final input state.
///
/// The returned result preserves I/O or mapped codec errors, while the adapter
/// lets each scenario verify exactly which source units remain unread.
#[must_use = "check the decode result and inspect the remaining input state"]
fn read_with_scratch_mode(
    input: ChunkedInput,
    capacity: usize,
    mode: ScratchReadMode,
) -> (IoResult<u32>, TranscodeDecodeInput<ChunkedInput>) {
    let mut input = TranscodeDecodeInput::with_capacity(input, capacity);
    let mut codec = ScratchGrowingReadCodec::with_mode(mode);
    let result = input.read_decoded_with(&mut codec, map_codec_error);
    (result, input)
}

#[derive(Debug, Default)]
struct ScratchByteCodec;

impl Codec for ScratchByteCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 3;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 3;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        let available = input.len().saturating_sub(input_index);
        if available < 3 {
            return Err(DecodeFailure::incomplete(crate::nonzero(3)));
        }
        Ok((input[input_index], crate::nonzero(2)))
    }

    unsafe fn encode(
        &mut self,
        _value: &u8,
        _output: &mut [u8],
        _output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        Ok(1)
    }
}

#[test]
fn test_buffered_decode_input_read_decoded_refills_after_incomplete_hint() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003], vec![0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    let mut codec = GrowingPairReadCodec::default();

    assert!(input.fill_until(3).expect("prefill should succeed"));
    assert_eq!(&[0x0001, 0x0002, 0x0003], input.unread());
    assert_eq!(1, input.inner().reads);
    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("decoder should refill to satisfy its incomplete hint");

    assert_eq!(0x0001_0002, value);
    assert_eq!(1, codec.incomplete_attempts);
    assert_eq!(2, input.inner().reads);
    assert_eq!(&[0x0003, 0x0004], input.unread());
}

#[test]
fn test_buffered_decode_input_read_decoded_handles_incomplete_in_main_loop() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002], vec![0x0003, 0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    let mut codec = PartialWindowIncompleteCodec;

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("incomplete input should refill inside the main decode loop");

    assert_eq!(0x0001_0002, value);
}

#[test]
fn test_buffered_decode_input_switches_to_scratch_when_incomplete_exceeds_capacity() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002], vec![0x0003, 0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = PartialWindowIncompleteCodec;

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("decode should switch to scratch when the hint exceeds capacity");

    assert_eq!(0x0001_0002, value);
    assert_eq!(&[0x0003, 0x0004], input.unread());
}

#[test]
#[should_panic(expected = "Codec::decode incomplete required_total exceeded Codec::MAX_DECODE_UNITS_PER_VALUE")]
fn test_buffered_decode_input_panics_when_scratch_hint_exceeds_codec_maximum() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002, 0x0003]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = OverlongIncompleteReadCodec;

    let _ = input.read_decoded_with(&mut codec, map_codec_error);
}

#[test]
fn test_buffered_decode_input_read_decoded_rejects_invalid_consumed_hint() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = OverconsumeInvalidReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("invalid consumed hints beyond the unread window should fail");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(
        error
            .to_string()
            .contains("decode error consumed units exceed unread window")
    );
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_grows_required_window() {
    let input = ChunkedInput::new(vec![vec![0x0001], vec![0x0002, 0x0003]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = ScratchGrowingReadCodec::default();

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch decode should grow the required window across refills");

    assert_eq!(0x0001_0002, value);
    assert_eq!(&[0x0003], input.unread());
}

#[test]
fn test_buffered_decode_input_configurable_codec_validates_buffered_decode_contract() {
    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        2,
        ScratchReadMode::Succeed,
    );
    assert_eq!(0x0001_0002, result.expect("a complete pair should decode"));
    assert!(input.unread().is_empty());

    let (result, input) = read_with_scratch_mode(ChunkedInput::new(Vec::new()), 2, ScratchReadMode::Succeed);
    assert_eq!(
        ErrorKind::UnexpectedEof,
        result.expect_err("empty input should report EOF").kind(),
    );
    assert!(input.unread().is_empty());

    let (result, input) =
        read_with_scratch_mode(ChunkedInput::failing_after(Vec::new(), 0), 2, ScratchReadMode::Succeed);
    assert_eq!(
        ErrorKind::BrokenPipe,
        result.expect_err("initial read errors should propagate").kind(),
    );
    assert!(input.unread().is_empty());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        2,
        ScratchReadMode::StuckIncomplete,
    );
    let error = result.expect_err("a satisfied incomplete hint should be rejected");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("available window"));
    assert_eq!(&[0x0001, 0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        2,
        ScratchReadMode::Overconsume,
    );
    let error = result.expect_err("successful decode cannot over-consume input");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("unread window"));
    assert_eq!(&[0x0001, 0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        2,
        ScratchReadMode::Invalid,
    );
    assert_eq!(
        "codec main error at input index 0: bad input index",
        result.expect_err("codec errors should be mapped").to_string(),
    );
    assert_eq!(&[0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        2,
        ScratchReadMode::InvalidOverconsume,
    );
    let error = result.expect_err("invalid-input hints cannot over-consume input");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("unread window"));
    assert_eq!(&[0x0001, 0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        2,
        ScratchReadMode::InvalidUnknown,
    );
    assert_eq!(
        "codec main error at input index 0: bad input index",
        result.expect_err("unknown consumption should be mapped").to_string(),
    );
    assert_eq!(&[0x0001, 0x0002], input.unread());
}

#[test]
fn test_buffered_decode_input_configurable_codec_validates_scratch_decode_contract() {
    let (result, input) = read_with_scratch_mode(ChunkedInput::new(Vec::new()), 1, ScratchReadMode::Succeed);
    assert_eq!(
        ErrorKind::UnexpectedEof,
        result.expect_err("empty scratch input should report EOF").kind(),
    );
    assert!(input.unread().is_empty());

    let (result, input) =
        read_with_scratch_mode(ChunkedInput::failing_after(Vec::new(), 0), 1, ScratchReadMode::Succeed);
    assert_eq!(
        ErrorKind::BrokenPipe,
        result.expect_err("scratch read errors should propagate").kind(),
    );
    assert!(input.unread().is_empty());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        1,
        ScratchReadMode::StuckIncomplete,
    );
    let error = result.expect_err("a satisfied scratch hint should be rejected");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("available window"));
    assert_eq!(&[0x0001, 0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        1,
        ScratchReadMode::Overconsume,
    );
    let error = result.expect_err("successful scratch decode cannot over-consume input");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("unread window"));
    assert_eq!(&[0x0001, 0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        1,
        ScratchReadMode::Invalid,
    );
    assert_eq!(
        "codec main error at input index 0: bad input index",
        result.expect_err("scratch codec errors should be mapped").to_string(),
    );
    assert_eq!(&[0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        1,
        ScratchReadMode::InvalidOverconsume,
    );
    let error = result.expect_err("scratch invalid hints cannot over-consume input");
    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("unread window"));
    assert_eq!(&[0x0001, 0x0002], input.unread());

    let (result, input) = read_with_scratch_mode(
        ChunkedInput::new(vec![vec![0x0001, 0x0002]]),
        1,
        ScratchReadMode::InvalidUnknown,
    );
    assert_eq!(
        "codec main error at input index 0: bad input index",
        result
            .expect_err("unknown scratch consumption should be mapped")
            .to_string(),
    );
    assert_eq!(&[0x0001, 0x0002], input.unread());
}

#[test]
fn test_buffered_decode_input_scratch_unread_supports_buffer_apis() {
    let input = ChunkedInput::new(vec![vec![0x0001], vec![0x0002, 0x0003], vec![0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = ScratchGrowingReadCodec::default();

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch decode should leave a scratch tail");
    assert_eq!(0x0001_0002, value);
    assert_eq!(1, input.unread_len());
    assert_eq!(&[0x0003], input.unread());

    assert!(
        input.fill_until(2).expect("scratch refill should append units"),
        "scratch refill should reach the requested length",
    );
    assert_eq!(&[0x0003, 0x0004], input.unread());

    let mut copied = [0_u16; 2];
    // SAFETY: The destination range is valid and separate from the input
    // buffer.
    unsafe {
        input.copy_unread_to(&mut copied, 0, 2);
    }
    assert_eq!([0x0003, 0x0004], copied);

    input.consume(1);
    assert_eq!(&[0x0004], input.unread());

    let mut empty = [0_u16; 0];
    // SAFETY: The empty destination range is valid.
    let read = unsafe { input.read_unchecked(&mut empty, 0, 0) }.expect("zero-count scratch read should succeed");
    assert_eq!(0, read);

    let mut one = [0_u16; 1];
    // SAFETY: The destination range is valid.
    let read = unsafe { input.read_unchecked(&mut one, 0, 1) }.expect("scratch-only read should succeed");
    assert_eq!(1, read);
    assert_eq!([0x0004], one);
}

#[test]
fn test_buffered_decode_input_scratch_fill_until_reports_eof() {
    let input = ChunkedInput::new(vec![vec![0x0001], vec![0x0002, 0x0003]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = ScratchGrowingReadCodec::default();

    input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch decode should leave one unread unit");

    assert!(
        !input.fill_until(2).expect("scratch refill should report clean EOF"),
        "scratch refill should return false when the wrapped input ends",
    );
    assert_eq!(&[0x0003], input.unread());
}

#[test]
fn test_buffered_decode_input_scratch_fill_until_propagates_read_errors() {
    let input = ChunkedInput::failing_after(vec![vec![0x0001, 0x0002], vec![0x0003]], 2);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = ScratchGrowingReadCodec::default();

    input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch decode should leave one unread unit");
    let error = input.fill_until(2).expect_err("scratch refill errors should propagate");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert_eq!(&[0x0003], input.unread());
}

#[test]
fn test_buffered_decode_input_scratch_read_unchecked_continues_into_input() {
    let input = ChunkedInput::new(vec![vec![0x0001], vec![0x0002, 0x0003], vec![0x0004, 0x0005]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = ScratchGrowingReadCodec::default();

    input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch decode should leave one unread unit");
    assert!(input.fill_until(2).expect("scratch refill should succeed"));

    let mut output = [0_u16; 3];
    // SAFETY: The destination range is valid.
    let read = unsafe { input.read_unchecked(&mut output, 0, 3) }
        .expect("scratch read should continue into the wrapped input");

    assert_eq!(3, read);
    assert_eq!([0x0003, 0x0004, 0x0005], output);
}

#[test]
fn test_buffered_decode_input_into_parts_preserves_scratch_unread() {
    let input = ChunkedInput::new(vec![vec![0x0001], vec![0x0002, 0x0003], vec![0x0004]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = ScratchGrowingReadCodec::default();

    input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch decode should leave one unread unit");
    assert!(input.fill_until(2).expect("scratch refill should succeed"));

    let (_inner, unread) = input.into_parts();

    assert_eq!(&[0x0003, 0x0004], unread.readable());
}

#[test]
fn test_buffered_decode_input_seek_adjusts_for_scratch_unread() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![1, 2, 3, 4]), 1);
    let mut codec = ScratchByteCodec;

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch byte decode should leave one unread byte");
    assert_eq!(1, value);
    assert_eq!(&[3], input.unread());

    let position =
        Seek::seek(&mut input, SeekFrom::Current(0)).expect("relative seek should account for scratch unread bytes");
    assert_eq!(2, position);
    assert_eq!(&[3], input.unread());

    let mut next = [0_u8; 1];
    let read = Read::read(&mut input, &mut next).expect("read should return the preserved scratch unread byte");
    assert_eq!(1, read);
    assert_eq!([3], next);
}

#[test]
fn test_buffered_decode_input_seek_rejects_underflowing_scratch_adjustment() {
    let mut input = TranscodeDecodeInput::with_capacity(Cursor::new(vec![1, 2, 3]), 1);
    let mut codec = ScratchByteCodec;

    input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("scratch byte decode should leave one unread byte");
    let error = Seek::seek(&mut input, SeekFrom::Current(i64::MIN))
        .expect_err("relative seek adjustment should reject underflow");

    assert_eq!(ErrorKind::InvalidInput, error.kind());
}

#[test]
fn test_buffered_decode_input_seek_propagates_wrapped_seek_errors() {
    let mut input = TranscodeDecodeInput::with_capacity(FailingSeekInput, 1);

    let error = Seek::seek(&mut input, SeekFrom::Start(0)).expect_err("wrapped seek errors should be propagated");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_maps_invalid_input() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = InvalidPairReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("scratch decode should map invalid codec input");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad input index", error.to_string());
    assert_eq!(&[0x0002], input.unread());
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_maps_invalid_unknown() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = InvalidWithoutConsumedReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("scratch decode should map invalid unknown input");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad input index", error.to_string());
    assert_eq!(&[0x0001, 0x0002], input.unread());
}

#[derive(Debug, Default)]
struct AlwaysIncompleteReadCodec;

impl Codec for AlwaysIncompleteReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 4;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 4;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::incomplete(crate::nonzero(4)))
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

#[derive(Debug, Default)]
struct StuckIncompleteReadCodec;

impl Codec for StuckIncompleteReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::incomplete(crate::nonzero(2)))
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

#[test]
fn test_buffered_decode_input_read_decoded_reports_eof_before_minimum_width() {
    let input = ChunkedInput::new(vec![vec![0x0001]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    assert!(input.fill_until(1).expect("buffer the incomplete unit"));
    assert!(!input.unread().is_empty());
    let mut codec = FixedPairCodec;

    let mut mapper_calls = 0;
    let error = input
        .read_decoded_with(&mut codec, |_| {
            mapper_calls += 1;
            Error::other("unexpected mapper call")
        })
        .expect_err("single unit input should fail before a pair is available");

    assert_eq!(ErrorKind::UnexpectedEof, error.kind());
    assert_eq!(0, mapper_calls);
    assert!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
            .is_none()
    );
    assert!(input.unread().is_empty());
}

#[test]
fn test_buffered_decode_input_read_decoded_reports_eof_after_incomplete() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    assert!(input.fill_until(2).expect("buffer the incomplete units"));
    assert!(!input.unread().is_empty());
    let mut codec = AlwaysIncompleteReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("incomplete decode should fail at EOF");

    assert_eq!(ErrorKind::UnexpectedEof, error.kind());
    assert!(input.unread().is_empty());
}

#[test]
fn test_buffered_decode_input_read_decoded_refills_after_required_window_growth() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002], vec![0x0003]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut codec = ScratchGrowingReadCodec::default();

    let value = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect("required window growth should refill and retry decoding");

    assert_eq!(0x0001_0002, value);
    assert_eq!(&[0x0003], input.unread());
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_reports_eof() {
    let input = ChunkedInput::new(Vec::<Vec<u16>>::new());
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = FixedPairCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("scratch decode should fail at EOF");

    assert_eq!(ErrorKind::UnexpectedEof, error.kind());
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_rejects_impossible_incomplete() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = StuckIncompleteReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("scratch decode should reject impossible incomplete windows");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("available window"));
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_rejects_overconsuming_codec() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = OverconsumeReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("scratch decode should reject over-consumption");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(error.to_string().contains("codec consumed units exceed unread window"));
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_rejects_invalid_consumed_hint() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 1);
    let mut codec = OverconsumeInvalidReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("scratch decode should reject invalid consumed hints");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(
        error
            .to_string()
            .contains("decode error consumed units exceed unread window")
    );
}

#[derive(Debug, Default)]
struct ImpossibleIncompleteMainLoopCodec;

impl Codec for ImpossibleIncompleteMainLoopCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::incomplete(crate::nonzero(2)))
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

#[derive(Debug, Default)]
struct InvalidWithConsumedReadCodec;

impl Codec for InvalidWithConsumedReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::invalid(
            PairDecodeError::BadInputIndex,
            NonZeroUsize::MIN,
        ))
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

#[derive(Debug, Default)]
struct FailingReadInput;

impl Input for FailingReadInput {
    type Item = u16;

    unsafe fn read_unchecked(
        &mut self,
        _output: &mut [u16],
        _index: usize,
        _count: usize,
    ) -> qubit_io::TransferResult<usize> {
        Err(super::internal::transfer_error(Error::new(
            ErrorKind::BrokenPipe,
            "input read failure",
        )))
    }
}

#[derive(Debug)]
struct ErrorAfterTwoUnitInput {
    first_read: bool,
}

impl Default for ErrorAfterTwoUnitInput {
    fn default() -> Self {
        Self { first_read: true }
    }
}

impl Input for ErrorAfterTwoUnitInput {
    type Item = u16;

    unsafe fn read_unchecked(
        &mut self,
        output: &mut [u16],
        index: usize,
        count: usize,
    ) -> qubit_io::TransferResult<usize> {
        if self.first_read {
            self.first_read = false;
            let read = count.min(2);
            output[index..index + read].copy_from_slice(&[0x0001, 0x0002][..read]);
            Ok(read)
        } else {
            Err(super::internal::transfer_error(Error::new(
                ErrorKind::BrokenPipe,
                "refill failure",
            )))
        }
    }
}

#[derive(Debug, Default)]
struct IncompleteBeyondBufferReadCodec;

impl Codec for IncompleteBeyondBufferReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 4;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 4;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::incomplete(crate::nonzero(4)))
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

#[derive(Debug, Default)]
struct InvalidWithoutConsumedReadCodec;

impl Codec for InvalidWithoutConsumedReadCodec {
    type Value = u32;
    type Unit = u16;
    type DecodeError = PairDecodeError;
    type EncodeError = PairDecodeError;

    const MIN_UNITS_PER_VALUE: usize = 2;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        _input: &[u16],
        _input_index: usize,
    ) -> Result<(u32, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Err(DecodeFailure::invalid_unknown(PairDecodeError::BadInputIndex))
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

#[test]
fn test_buffered_decode_input_read_decoded_rejects_impossible_incomplete_in_window() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 4);
    let mut codec = ImpossibleIncompleteMainLoopCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("incomplete inside the decode window should be rejected");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert!(
        error
            .to_string()
            .contains("codec reported incomplete input within available window")
    );
}

#[test]
fn test_buffered_decode_input_read_decoded_consumes_invalid_consumed_hint() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = InvalidWithConsumedReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("invalid consumed hints should be mapped after consumption");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad input index", error.to_string());
    assert_eq!(1, input.unread_len());
}

#[test]
fn test_buffered_decode_input_read_decoded_propagates_initial_refill_error() {
    let mut input = TranscodeDecodeInput::with_capacity(FailingReadInput, 2);
    let mut codec = FixedPairCodec;

    let mut mapper_calls = 0;
    let error = input
        .read_decoded_with(&mut codec, |_| {
            mapper_calls += 1;
            Error::other("unexpected mapper call")
        })
        .expect_err("initial non-scratch refill errors should propagate");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert_eq!(0, mapper_calls);
    assert!(
        error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TranscodeDomainError<Error>>())
            .is_none()
    );
}

#[test]
fn test_buffered_decode_input_read_decoded_preserves_prefix_on_initial_refill_error() {
    let input = ChunkedInput::failing_after(vec![vec![0x0001]], 1);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = FixedPairCodec;
    let mut mapper_calls = 0;

    let error = input
        .read_decoded_with(&mut codec, |_| {
            mapper_calls += 1;
            Error::other("unexpected mapper call")
        })
        .expect_err("initial refill errors should preserve any buffered prefix");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert_eq!(0, mapper_calls);
    assert_eq!(&[0x0001], input.unread());
}

#[test]
fn test_buffered_decode_input_read_decoded_propagates_codec_required_refill_error() {
    let mut input = TranscodeDecodeInput::with_capacity(ErrorAfterTwoUnitInput::default(), 4);
    let mut codec = GrowingPairReadCodec::default();

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("refill errors required by an incomplete decode should propagate");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert_eq!(&[0x0001, 0x0002], input.unread());
}

#[test]
fn test_buffered_decode_input_read_decoded_propagates_incomplete_refill_error() {
    let input = ChunkedInput::failing_after(vec![vec![0x0001, 0x0002]], 1);
    let mut input = TranscodeDecodeInput::with_capacity(input, 3);
    let mut codec = IncompleteBeyondBufferReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("refill errors after an incomplete decode should propagate");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
    assert_eq!(&[0x0001, 0x0002], input.unread());
}

#[test]
fn test_buffered_decode_input_read_decoded_maps_invalid_unknown() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut codec = InvalidWithoutConsumedReadCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("invalid unknown decode should be mapped");

    assert_eq!(ErrorKind::InvalidData, error.kind());
    assert_eq!("codec main error at input index 0: bad input index", error.to_string());
    assert_eq!(2, input.unread_len());
}

#[test]
fn test_buffered_decode_input_read_decoded_scratch_propagates_read_errors() {
    let mut input = TranscodeDecodeInput::with_capacity(FailingReadInput, 1);
    let mut codec = FixedPairCodec;

    let error = input
        .read_decoded_with(&mut codec, map_codec_error)
        .expect_err("scratch decode should propagate read failures");

    assert_eq!(ErrorKind::BrokenPipe, error.kind());
}

#[test]
fn test_buffered_decode_input_transcode_accepts_zero_count() {
    let input = ChunkedInput::new(vec![vec![0x0001, 0x0002]]);
    let mut input = TranscodeDecodeInput::with_capacity(input, 2);
    let mut decoder = PairDecoder;
    let mut mapper = map_error;

    assert_eq!(
        0,
        input
            .transcode(&mut decoder, &mut mapper, &mut [0_u32; 1], 0, 0)
            .expect("zero count should succeed without reading"),
    );
}

#[test]
fn test_buffered_decode_input_debug_shows_wrapped_input() {
    let input = TranscodeDecodeInput::with_capacity(ChunkedInput::new(vec![]), 2);
    let debug = format!("{input:?}");

    assert!(debug.contains("TranscodeDecodeInput"));
    assert!(debug.contains("input"));
}
