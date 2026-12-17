// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Tests for the codec-backed value encoder adapter.

use core::convert::Infallible;
use core::num::NonZeroUsize;
use core::sync::atomic::AtomicBool;
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::Ordering;

use qubit_codec::Codec;
use qubit_codec::CodecValueEncoder;
use qubit_codec::DecodeFailure;
use qubit_codec::TranscodeDomainError;
use qubit_codec::TranscodeEncodeError;
use qubit_codec::TranscodeFailure;
use qubit_codec::ValueEncoder;

static PANIC_ON_SECOND_UNIT_DEFAULT: AtomicBool = AtomicBool::new(false);
static UNIT_DEFAULT_CALLS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PanicDefaultUnit(u8);

impl Default for PanicDefaultUnit {
    fn default() -> Self {
        let call = UNIT_DEFAULT_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
        if PANIC_ON_SECOND_UNIT_DEFAULT.load(Ordering::SeqCst) && call == 2 {
            panic!("injected second unit default panic");
        }
        Self(0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PanicDefaultUnitCodec;

impl Codec for PanicDefaultUnitCodec {
    type Value = u8;
    type Unit = PanicDefaultUnit;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        input: &[Self::Unit],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index].0, NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [Self::Unit],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = PanicDefaultUnit(*value);
        output[output_index + 1] = PanicDefaultUnit(value.wrapping_add(1));
        Ok(2)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PanickingEncodeCodec;

impl Codec for PanickingEncodeCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        _value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = 0xfe;
        panic!("codec encode panic");
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PairByteCodec;

impl Codec for PairByteCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        debug_assert!(input_index < input.len());

        // SAFETY: The caller guarantees that `input_index` is readable.
        let value = unsafe { *input.as_ptr().add(input_index) };
        Ok((value, NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        debug_assert!(output_index + 2 <= output.len());

        // SAFETY: The caller guarantees that two bytes are writable from
        // `output_index`.
        unsafe {
            *output.as_mut_ptr().add(output_index) = *value;
            *output.as_mut_ptr().add(output_index + 1) = value.wrapping_add(1);
        }
        Ok(2)
    }
}

#[test]
fn test_codec_value_encoder_exposes_codec_accessors() {
    let mut encoder = CodecValueEncoder::new(PairByteCodec);

    assert_eq!(&PairByteCodec, encoder.codec());
    *encoder.codec_mut() = PairByteCodec;
    assert_eq!(PairByteCodec, encoder.into_codec());
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RejectOddCodec;

impl Codec for RejectOddCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = &'static str;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    fn can_encode_value(&self, value: &u8) -> bool {
        value.is_multiple_of(2)
    }

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        debug_assert!(input_index < input.len());

        // SAFETY: The caller guarantees that `input_index` is readable.
        let value = unsafe { *input.as_ptr().add(input_index) };
        Ok((value, NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        debug_assert!(self.can_encode_value(value));
        debug_assert!(output_index < output.len());

        // SAFETY: The caller guarantees that `output_index` is writable.
        unsafe {
            *output.as_mut_ptr().add(output_index) = *value;
        }
        Ok(1)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct OverreportingEncodeCodec;

impl Codec for OverreportingEncodeCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        debug_assert!(input_index < input.len());

        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        debug_assert!(output_index < output.len());

        output[output_index] = *value;
        Ok(2)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct FailingEncodeCodec;

impl Codec for FailingEncodeCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = &'static str;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        if *value == 7 {
            Err("encode failed")
        } else {
            output[output_index] = *value;
            Ok(1)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct AppendOverflowCodec;

impl Codec for AppendOverflowCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_RESET_UNITS: usize = usize::MAX - 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = *value;
        Ok(1)
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
struct NonCloneValue {
    value: u8,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct NonCloneValueCodec;

impl Codec for NonCloneValueCodec {
    type Value = NonCloneValue;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(NonCloneValue, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        debug_assert!(input_index < input.len());

        // SAFETY: The caller guarantees that `input_index` is readable.
        let value = unsafe { *input.as_ptr().add(input_index) };
        Ok((NonCloneValue { value }, NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &NonCloneValue,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        debug_assert!(output_index < output.len());

        // SAFETY: The caller guarantees that `output_index` is writable.
        unsafe {
            *output.as_mut_ptr().add(output_index) = value.value;
        }
        Ok(1)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ResetFailLifecycleCodec {
    fail_reset: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("reset failed")]
struct ResetFailError;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct FinishFailLifecycleCodec {
    fail_finish: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("finish failed")]
struct FinishFailError;

impl Codec for ResetFailLifecycleCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = ResetFailError;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_RESET_UNITS: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = *value;
        Ok(1)
    }

    unsafe fn encode_reset(&mut self, output: &mut [u8], output_index: usize) -> Result<usize, Self::EncodeError> {
        if self.fail_reset {
            Err(ResetFailError)
        } else {
            output[output_index] = 0xfe;
            Ok(1)
        }
    }
}

impl Codec for FinishFailLifecycleCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = FinishFailError;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_FINISH_UNITS: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = *value;
        Ok(1)
    }

    unsafe fn encode_finish(&mut self, output: &mut [u8], output_index: usize) -> Result<usize, Self::EncodeError> {
        if self.fail_finish {
            Err(FinishFailError)
        } else {
            output[output_index] = 0xff;
            Ok(1)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct OverflowEncodeBoundCodec;

impl Codec for OverflowEncodeBoundCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_RESET_UNITS: usize = usize::MAX;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = *value;
        Ok(1)
    }
}

#[derive(Debug, Default)]
struct ResetWidthCodec {
    reset: bool,
}

impl Codec for ResetWidthCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 2;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 2;

    fn encode_len(&self, _value: &u8) -> usize {
        if self.reset { 2 } else { 1 }
    }

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        assert!(self.reset, "encode must observe reset state");
        output[output_index] = *value;
        output[output_index + 1] = value.wrapping_add(1);
        Ok(2)
    }

    unsafe fn encode_reset(&mut self, _output: &mut [u8], _output_index: usize) -> Result<usize, Self::EncodeError> {
        self.reset = true;
        Ok(0)
    }

    unsafe fn encode_finish(&mut self, _output: &mut [u8], _output_index: usize) -> Result<usize, Self::EncodeError> {
        self.reset = false;
        Ok(0)
    }
}

#[derive(Debug, Default)]
struct OversizedResetWidthCodec;

impl Codec for OversizedResetWidthCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_RESET_UNITS: usize = 1;

    fn encode_len(&self, _value: &u8) -> usize {
        2
    }

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = *value;
        output[output_index + 1] = value.wrapping_add(1);
        Ok(2)
    }
}

#[derive(Debug, Default)]
struct ResetDomainCodec {
    reset: bool,
}

impl Codec for ResetDomainCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    fn can_encode_value(&self, _value: &u8) -> bool {
        self.reset
    }

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        assert!(self.reset, "encode must observe reset domain");
        output[output_index] = *value;
        Ok(1)
    }

    unsafe fn encode_reset(&mut self, _output: &mut [u8], _output_index: usize) -> Result<usize, Self::EncodeError> {
        self.reset = true;
        Ok(0)
    }

    unsafe fn encode_finish(&mut self, _output: &mut [u8], _output_index: usize) -> Result<usize, Self::EncodeError> {
        self.reset = false;
        Ok(0)
    }
}

#[derive(Default)]
struct StatefulLifecycleCodec {
    encode_state: usize,
}

impl Codec for StatefulLifecycleCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = Infallible;

    const MIN_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;

    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;

    const MAX_ENCODE_RESET_UNITS: usize = 1;

    const MAX_ENCODE_FINISH_UNITS: usize = 1;

    unsafe fn decode(
        &mut self,
        input: &[u8],
        input_index: usize,
    ) -> Result<(u8, NonZeroUsize), DecodeFailure<Self::DecodeError>> {
        Ok((input[input_index], NonZeroUsize::MIN))
    }

    unsafe fn encode(
        &mut self,
        value: &u8,
        output: &mut [u8],
        output_index: usize,
    ) -> Result<usize, Self::EncodeError> {
        output[output_index] = value.wrapping_add(self.encode_state as u8);
        self.encode_state += 1;
        Ok(1)
    }

    unsafe fn encode_reset(&mut self, output: &mut [u8], output_index: usize) -> Result<usize, Self::EncodeError> {
        output[output_index] = 0xfe;
        self.encode_state = 1;
        Ok(1)
    }

    unsafe fn encode_finish(&mut self, output: &mut [u8], output_index: usize) -> Result<usize, Self::EncodeError> {
        output[output_index] = self.encode_state as u8;
        self.encode_state = 0;
        Ok(1)
    }
}

#[derive(Default)]
struct FinishWriteThenFailCodec;

impl Codec for FinishWriteThenFailCodec {
    type Value = u8;
    type Unit = u8;
    type DecodeError = Infallible;
    type EncodeError = &'static str;

    const MIN_UNITS_PER_VALUE: usize = 1;
    const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;
    const MAX_ENCODE_RESET_UNITS: usize = 1;
    const MAX_ENCODE_FINISH_UNITS: usize = 1;

    unsafe fn decode(&mut self, input: &[u8], index: usize) -> Result<(u8, NonZeroUsize), DecodeFailure<Infallible>> {
        Ok((input[index], NonZeroUsize::MIN))
    }

    unsafe fn encode(&mut self, value: &u8, output: &mut [u8], index: usize) -> Result<usize, Self::EncodeError> {
        output[index] = *value;
        Ok(1)
    }

    unsafe fn encode_reset(&mut self, output: &mut [u8], index: usize) -> Result<usize, Self::EncodeError> {
        output[index] = 0xfe;
        Ok(1)
    }

    unsafe fn encode_finish(&mut self, output: &mut [u8], index: usize) -> Result<usize, Self::EncodeError> {
        output[index] = 0xff;
        Err("finish failed after writing")
    }
}

#[test]
fn test_codec_value_encoder_runs_complete_encode_lifecycle() {
    let mut encoder = CodecValueEncoder::<StatefulLifecycleCodec>::new(StatefulLifecycleCodec::default());

    let output = ValueEncoder::<u8>::encode(&mut encoder, &41).expect("encoding should be infallible");

    assert_eq!(vec![0xfe, 42, 2], output);
}

/// Verifies that lifecycle output is appended after an existing prefix.
#[test]
fn test_codec_value_encoder_encode_into_appends_complete_lifecycle() {
    let mut encoder = CodecValueEncoder::new(StatefulLifecycleCodec::default());
    let mut output = vec![0xaa, 0xbb];

    let written = encoder
        .encode_into(&41, &mut output)
        .expect("complete lifecycle should append");

    assert_eq!(3, written);
    assert_eq!(vec![0xaa, 0xbb, 0xfe, 42, 2], output);
}

/// Verifies that a finish error removes the complete appended lifecycle.
#[test]
fn test_codec_value_encoder_encode_into_rolls_back_after_finish_write_error() {
    let mut encoder = CodecValueEncoder::new(FinishWriteThenFailCodec);
    let mut output = vec![0xaa, 0xbb];

    let error = encoder
        .encode_into(&7, &mut output)
        .expect_err("finish should fail after writing");

    assert_eq!(
        TranscodeEncodeError::domain_finish("finish failed after writing"),
        error
    );
    assert_eq!(vec![0xaa, 0xbb], output);
}

#[test]
fn test_codec_value_encoder_resets_stream_state_on_each_call() {
    let mut encoder = CodecValueEncoder::<StatefulLifecycleCodec>::new(StatefulLifecycleCodec::default());

    let first = ValueEncoder::<u8>::encode(&mut encoder, &41).expect("first encoding should be infallible");
    let second = ValueEncoder::<u8>::encode(&mut encoder, &41).expect("second encoding should be infallible");

    assert_eq!(vec![0xfe, 42, 2], first);
    assert_eq!(vec![0xfe, 42, 2], second);
}

/// Verifies that complete encoding sizes the value in reset state.
#[test]
fn test_codec_value_encoder_queries_width_after_reset() {
    let mut encoder = CodecValueEncoder::<ResetWidthCodec>::new(ResetWidthCodec::default());

    let output = ValueEncoder::<u8>::encode(&mut encoder, &41).expect("reset-state width should be reserved");

    assert_eq!(vec![41, 42], output);
}

/// Verifies that unused reset capacity cannot hide an invalid value bound.
#[test]
#[should_panic(expected = "Codec::encode_len exceeded Codec::MAX_ENCODE_UNITS_PER_VALUE")]
fn test_codec_value_encoder_rejects_reset_state_width_beyond_maximum() {
    let mut encoder = CodecValueEncoder::<OversizedResetWidthCodec>::new(OversizedResetWidthCodec);

    let _ = ValueEncoder::<u8>::encode(&mut encoder, &41);
}

/// Verifies that complete encoding checks the value domain after reset.
#[test]
fn test_codec_value_encoder_checks_domain_after_reset() {
    let mut encoder = CodecValueEncoder::<ResetDomainCodec>::new(ResetDomainCodec::default());

    let output = ValueEncoder::<u8>::encode(&mut encoder, &41).expect("reset-state domain should accept the value");

    assert_eq!(vec![41], output);
}

#[test]
fn test_codec_value_encoder_default_and_debug() {
    let encoder = CodecValueEncoder::<PairByteCodec>::default();
    let debug = format!("{encoder:?}");

    assert!(debug.contains("CodecValueEncoder"));
    assert!(debug.contains("codec"));
}

#[test]
fn test_codec_value_encoder_encodes_one_value_to_owned_units() {
    let mut encoder = CodecValueEncoder::<PairByteCodec>::new(PairByteCodec);

    let output = ValueEncoder::<u8>::encode(&mut encoder, &7).expect("encoding should be infallible");

    assert_eq!(vec![7, 8], output);
}

#[test]
fn test_codec_value_encoder_encode_into_appends_to_existing_vec() {
    let mut encoder = CodecValueEncoder::<PairByteCodec>::new(PairByteCodec);
    let mut output = vec![0xaa];

    let written = encoder
        .encode_into(&7, &mut output)
        .expect("encoding into caller Vec should be infallible");

    assert_eq!(2, written);
    assert_eq!(vec![0xaa, 7, 8], output);
}

#[test]
fn test_codec_value_encoder_encode_into_truncates_after_unit_default_panic() {
    UNIT_DEFAULT_CALLS.store(0, Ordering::SeqCst);
    PANIC_ON_SECOND_UNIT_DEFAULT.store(true, Ordering::SeqCst);
    let mut encoder = CodecValueEncoder::new(PanicDefaultUnitCodec);
    let mut output = vec![PanicDefaultUnit(0xaa), PanicDefaultUnit(0xbb)];

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = encoder.encode_into(&7, &mut output);
    }));

    assert!(panic.is_err());
    assert_eq!(vec![PanicDefaultUnit(0xaa), PanicDefaultUnit(0xbb)], output);

    PANIC_ON_SECOND_UNIT_DEFAULT.store(false, Ordering::SeqCst);
    let written = encoder
        .encode_into(&7, &mut output)
        .expect("encoding should succeed after disabling the injected panic");

    assert_eq!(2, written);
    assert_eq!(
        vec![
            PanicDefaultUnit(0xaa),
            PanicDefaultUnit(0xbb),
            PanicDefaultUnit(7),
            PanicDefaultUnit(8),
        ],
        output
    );
}

#[test]
fn test_codec_value_encoder_accepts_non_clone_values() {
    let mut encoder = CodecValueEncoder::<NonCloneValueCodec>::new(NonCloneValueCodec);

    let output = ValueEncoder::<NonCloneValue>::encode(&mut encoder, &NonCloneValue { value: 11 })
        .expect("encoding should not require cloning the value");

    assert_eq!(vec![11], output);
}

#[test]
fn test_codec_value_encoder_propagates_encode_error() {
    let mut encoder = CodecValueEncoder::<RejectOddCodec>::new(RejectOddCodec);

    let output = ValueEncoder::<u8>::encode(&mut encoder, &8).expect("even value should be encoded");
    assert_eq!(vec![8], output);

    let error = ValueEncoder::<u8>::encode(&mut encoder, &7).expect_err("odd value should be rejected");

    assert_eq!(TranscodeEncodeError::unencodable_without_context(0), error,);
}

#[test]
fn test_codec_value_encoder_truncates_output_after_encode_error() {
    let mut encoder = CodecValueEncoder::<FailingEncodeCodec>::new(FailingEncodeCodec);
    let mut output = vec![0xaa];

    let error = encoder
        .encode_into(&7, &mut output)
        .expect_err("codec encode error should be propagated");

    assert!(matches!(
        error,
        TranscodeEncodeError::Domain(TranscodeDomainError::Main {
            source: "encode failed",
            input_index: 0,
            input_consumed: None
        })
    ),);
    assert_eq!(vec![0xaa], output);

    let written = encoder
        .encode_into(&8, &mut output)
        .expect("non-failing value should be appended");
    assert_eq!(1, written);
    assert_eq!(vec![0xaa, 8], output);
}

#[test]
fn test_codec_value_encoder_rejects_output_length_overflow() {
    let mut encoder = CodecValueEncoder::<OverflowEncodeBoundCodec>::new(OverflowEncodeBoundCodec);

    let error = ValueEncoder::<u8>::encode(&mut encoder, &7).expect_err("reset plus value bound should overflow");

    assert_eq!(
        TranscodeEncodeError::Failure(TranscodeFailure::output_length_overflow()),
        error
    );
}

#[test]
fn test_codec_value_encoder_encode_into_rejects_bound_overflow() {
    let mut encoder = CodecValueEncoder::<OverflowEncodeBoundCodec>::new(OverflowEncodeBoundCodec);
    let mut output = vec![0xaa];

    let error = encoder
        .encode_into(&7, &mut output)
        .expect_err("reset plus value bound should overflow");

    assert_eq!(
        TranscodeEncodeError::Failure(TranscodeFailure::output_length_overflow()),
        error
    );
    assert_eq!(vec![0xaa], output);
}

#[test]
fn test_codec_value_encoder_reports_allocation_failure() {
    let mut encoder = CodecValueEncoder::<AppendOverflowCodec>::new(AppendOverflowCodec);

    let error =
        ValueEncoder::<u8>::encode(&mut encoder, &7).expect_err("unrepresentable allocation should be reported");

    assert_eq!(
        TranscodeEncodeError::Failure(TranscodeFailure::allocation_failed()),
        error
    );
}

#[test]
fn test_codec_value_encoder_encode_into_rejects_target_len_overflow() {
    let mut encoder = CodecValueEncoder::<AppendOverflowCodec>::new(AppendOverflowCodec);
    let mut output = vec![0xaa];

    let error = encoder
        .encode_into(&7, &mut output)
        .expect_err("appending encoded units should report length overflow");

    assert_eq!(
        TranscodeEncodeError::Failure(TranscodeFailure::output_length_overflow()),
        error
    );
    assert_eq!(vec![0xaa], output);
}

#[test]
#[should_panic(expected = "Codec::encode wrote a different length than Codec::encode_len")]
fn test_codec_value_encoder_panics_when_codec_reports_wrong_value_width() {
    let mut encoder = CodecValueEncoder::<OverreportingEncodeCodec>::new(OverreportingEncodeCodec);

    let _ = ValueEncoder::<u8>::encode(&mut encoder, &7);
}

#[test]
fn test_codec_value_encoder_propagates_encode_reset_error() {
    let mut encoder = CodecValueEncoder::<ResetFailLifecycleCodec>::new(ResetFailLifecycleCodec { fail_reset: true });

    let error = ValueEncoder::<u8>::encode(&mut encoder, &7).expect_err("encode reset failure should propagate");

    assert_eq!(TranscodeEncodeError::domain_reset(ResetFailError), error,);

    let mut encoder = CodecValueEncoder::<ResetFailLifecycleCodec>::new(ResetFailLifecycleCodec { fail_reset: false });
    let output = ValueEncoder::<u8>::encode(&mut encoder, &7).expect("successful reset mode should encode");
    assert_eq!(vec![0xfe, 7], output);
}

#[test]
fn test_codec_value_encoder_propagates_encode_finish_error() {
    let mut encoder =
        CodecValueEncoder::<FinishFailLifecycleCodec>::new(FinishFailLifecycleCodec { fail_finish: true });

    let error = ValueEncoder::<u8>::encode(&mut encoder, &7).expect_err("encode finish failure should propagate");

    assert_eq!(TranscodeEncodeError::domain_finish(FinishFailError), error,);

    let mut encoder =
        CodecValueEncoder::<FinishFailLifecycleCodec>::new(FinishFailLifecycleCodec { fail_finish: false });
    let output = ValueEncoder::<u8>::encode(&mut encoder, &7).expect("successful finish mode should encode");
    assert_eq!(vec![7, 0xff], output);
}

#[test]
fn test_codec_value_encoder_encode_into_truncates_after_panic() {
    let mut encoder = CodecValueEncoder::new(PanickingEncodeCodec);
    let mut output = vec![0xaa, 0xbb];

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = encoder.encode_into(&7, &mut output);
    }));

    assert!(panic.is_err());
    assert_eq!(vec![0xaa, 0xbb], output);
}
