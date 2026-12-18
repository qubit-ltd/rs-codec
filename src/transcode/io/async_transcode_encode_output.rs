// =============================================================================
//    Copyright (c) 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Buffered asynchronous output driver for streaming transcoders.

use core::fmt;
use std::collections::TryReserveError;
use std::future::poll_fn;
use std::io::Error;
use std::io::Result;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use qubit_io::AsyncBufferedOutput;
use qubit_io::AsyncOutput;
use qubit_io::BufferedOutputRecovery;
use qubit_utils::SliceRange;
use qubit_utils::allocation_error;

use super::internal::capacity_error_to_invalid_data;
use super::internal::transfer_error_to_io;
use super::internal::validate_encode_progress;
use crate::TranscodeEncoder;
use crate::TranscodeProgress;
use crate::TranscodeStatus;
use crate::Transcoder;

/// Buffers asynchronous transcoder output while preserving pending units.
///
/// This adapter is the asynchronous counterpart to
/// [`super::TranscodeEncodeOutput`]. It owns the unit-level buffer, so a
/// future cancelled while the wrapped output is pending retains units still
/// owned by the adapter. Exact delivery may already have removed a confirmed
/// prefix, so the recovered suffix alone does not describe progress through a
/// caller-owned source slice. Each successful nonzero transcode request
/// invokes the encoder exactly once, so its successful progress is the explicit
/// source-consumption commit boundary. Preflight or delivery of older pending
/// output may return `Pending` or an error before the encoder is invoked. A
/// legal zero-count range completes as `Complete(0, 0)` after range validation,
/// without invoking the encoder, preparing capacity, or delivering older
/// pending output. Progress statements about an encoder invocation apply only
/// to nonzero requests.
///
/// Cancellation and pending-output recovery assume that wrapped I/O calls
/// obey their normal return contracts. After normal returns with valid `Exact`
/// delivery progress, the confirmed written prefix is removed and `Pending`
/// contains the deterministic undelivered suffix of adapter-owned units. An
/// `AtLeast` count is only a confirmed lower bound and is not a replay
/// boundary; reconcile delivery before replaying. An indeterminate outcome
/// must be checked even when no units remain buffered. This adapter does not
/// track poisoning or indeterminate delivery after an inner I/O panic. If an
/// unwind is caught, `into_parts` returning `Pending` does not prove the
/// wrapped output had no effect; audit external side effects before retrying
/// or replaying pending units. Cancellation preserves only units still held by
/// the adapter, not a complete record of the operation's effects. Recovery of
/// older pending units is distinct from progress on the current transcode
/// call: a failure while draining older units does not imply that the current
/// input was consumed.
///
/// # Type Parameters
///
/// * `O` - Wrapped asynchronous unit output.
///
/// # Examples
///
/// ```
/// use core::convert::Infallible;
/// use core::num::NonZeroUsize;
/// use std::future::Future;
/// use std::io::Result;
/// use std::pin::{pin, Pin};
/// use std::task::{Context, Poll, Waker};
///
/// use qubit_codec::{AsyncTranscodeEncodeOutput, Codec, CodecTranscodeEncoder};
/// use qubit_codec::{DecodeFailure, TranscodeEncoder};
/// use qubit_io::AsyncOutput;
///
/// struct ByteCodec;
/// impl Codec for ByteCodec {
///     type Value = u8;
///     type Unit = u8;
///     type DecodeError = Infallible;
///     type EncodeError = Infallible;
///     const MIN_UNITS_PER_VALUE: usize = 1;
///     const MAX_DECODE_UNITS_PER_VALUE: usize = 1;
///     const MAX_ENCODE_UNITS_PER_VALUE: usize = 1;
///     unsafe fn decode(&mut self, input: &[u8], index: usize)
///         -> std::result::Result<(u8, NonZeroUsize), DecodeFailure<Infallible>> {
///         Ok((input[index], NonZeroUsize::MIN))
///     }
///     unsafe fn encode(&mut self, value: &u8, output: &mut [u8], index: usize)
///         -> std::result::Result<usize, Infallible> {
///         output[index] = *value;
///         Ok(1)
///     }
/// }
///
/// #[derive(Default)]
/// struct Sink { bytes: Vec<u8>, flushes: usize }
/// impl AsyncOutput for Sink {
///     type Item = u8;
///     unsafe fn poll_write_unchecked(
///         self: Pin<&mut Self>, _: &mut Context<'_>, units: &[u8], index: usize, count: usize,
///     ) -> Poll<qubit_io::TransferResult<usize>> {
///         self.get_mut().bytes.extend_from_slice(&units[index..index + count]);
///         Poll::Ready(Ok(count))
///     }
///     fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<qubit_io::TransferResult<()>> {
///         self.get_mut().flushes += 1;
///         Poll::Ready(Ok(()))
///     }
/// }
///
/// async fn run_example() -> Result<()> {
///     let mut encoder = CodecTranscodeEncoder::new(ByteCodec);
///     let mut output = AsyncTranscodeEncodeOutput::with_capacity(Sink::default(), 8);
///     let mut map_error = |_| std::io::Error::other("encode error");
///     output.reset_async(&mut encoder, &mut map_error).await?;
///     let values = [1_u8, 2, 3];
///     let mut offset = 0;
///     while offset < values.len() {
///         let progress = output.transcode_async(
///             &mut encoder, &mut map_error, &values, offset, values.len() - offset,
///         ).await?;
///         assert!(progress.read() > 0);
///         offset += progress.read();
///     }
///     output.finish_async(&mut encoder, &mut map_error).await?;
///     assert_eq!(output.pending_len(), values.len());
///     output.flush_async().await?;
///     let (sink, pending) = output.into_parts();
///     assert!(matches!(pending, qubit_io::BufferedOutputRecovery::Pending(buffer) if buffer.is_empty()));
///     assert_eq!(sink.bytes, vec![1, 2, 3]);
///     assert_eq!(sink.flushes, 1);
///     Ok(())
/// }
///
/// let mut future = pin!(run_example());
/// let mut context = Context::from_waker(Waker::noop());
/// match future.as_mut().poll(&mut context) {
///     Poll::Ready(result) => result.unwrap(),
///     Poll::Pending => panic!("the example sink always completes immediately"),
/// }
/// ```
///
/// `finish_async` commits final units to the adapter buffer. `flush_async`
/// delivers those units and flushes the wrapped sink.
#[must_use]
pub struct AsyncTranscodeEncodeOutput<O>
where
    O: AsyncOutput,
    O::Item: Clone + Default,
{
    /// Owned output buffer retaining units until the wrapped sink accepts them.
    output: AsyncBufferedOutput<O>,
    /// Minimum spare units requested by the previous encoder progress report.
    required_spare: usize,
}

impl<O> AsyncTranscodeEncodeOutput<O>
where
    O: AsyncOutput,
    O::Item: Clone + Default,
{
    /// Creates an asynchronous encoder output with the default unit capacity.
    ///
    /// # Parameters
    ///
    /// * `inner` - Unit output receiving transcoder data.
    ///
    /// # Returns
    ///
    /// Returns a buffered asynchronous output adapter.
    ///
    /// # Panics
    ///
    /// Panics if initializing the default buffer requires `O::Item::default()`
    /// or `O::Item::clone()` and either operation panics, or if the default
    /// backing length exceeds `Vec`'s supported capacity.
    pub fn new(inner: O) -> Self {
        Self {
            output: AsyncBufferedOutput::new(inner),
            required_spare: 1,
        }
    }

    /// Creates an asynchronous encoder output with at least `capacity` units.
    ///
    /// # Parameters
    ///
    /// * `inner` - Unit output receiving transcoder data.
    /// * `capacity` - Requested internal unit capacity.
    ///
    /// # Returns
    ///
    /// Returns a buffered asynchronous output adapter.
    ///
    /// # Panics
    ///
    /// Panics if initializing the buffer requires `O::Item::default()` or
    /// `O::Item::clone()` and either operation panics, or if the requested
    /// backing length exceeds `Vec`'s supported capacity.
    pub fn with_capacity(inner: O, capacity: usize) -> Self {
        Self {
            output: AsyncBufferedOutput::with_capacity(inner, capacity),
            required_spare: 1,
        }
    }

    /// Tries to create an adapter with at least `capacity` buffered units.
    ///
    /// # Parameters
    ///
    /// * `inner` - Output moved into the adapter, including on allocation
    ///   failure.
    /// * `capacity` - Minimum number of units to reserve.
    ///
    /// # Returns
    ///
    /// Returns an empty buffered adapter on successful allocation.
    ///
    /// # Errors
    ///
    /// Returns an allocation error when the internal unit buffer cannot be
    /// allocated.
    ///
    /// # Panics
    ///
    /// Panics if initializing the buffer requires `O::Item::default()` or
    /// `O::Item::clone()` and either operation panics.
    pub fn try_with_capacity(inner: O, capacity: usize) -> std::result::Result<Self, TryReserveError> {
        Ok(Self {
            output: AsyncBufferedOutput::try_with_capacity(inner, capacity)?,
            required_spare: 1,
        })
    }

    /// Returns the total internal unit-buffer capacity.
    ///
    /// # Returns
    ///
    /// The allocated unit capacity, including occupied and spare slots.
    #[must_use]
    #[inline]
    pub fn capacity(&self) -> usize {
        self.output.capacity()
    }

    /// Returns a shared reference to the wrapped asynchronous output.
    ///
    /// # Returns
    ///
    /// Returns the wrapped output. Units can still be pending in this adapter.
    #[must_use]
    #[inline]
    pub const fn inner(&self) -> &O {
        self.output.inner()
    }

    /// Returns a mutable reference to the wrapped asynchronous output.
    ///
    /// Pending adapter units are not automatically delivered before direct
    /// output operations. Call [`Self::flush_async`] first when ordering with
    /// previously transcoded data matters.
    ///
    /// # Returns
    ///
    /// Returns the wrapped output.
    #[must_use]
    #[inline]
    pub fn inner_mut(&mut self) -> &mut O {
        self.output.inner_mut()
    }

    /// Returns the number of units retained pending delivery.
    ///
    /// # Returns
    ///
    /// Returns the length of the pending unit window.
    #[must_use]
    #[inline]
    pub const fn pending_len(&self) -> usize {
        self.output.pending_len()
    }

    /// Consumes this adapter without flushing the wrapped output.
    ///
    /// This method performs no asynchronous I/O. The returned buffer holds
    /// units that must be delivered before the logical stream can continue.
    ///
    /// After normal completion with determinate delivery progress, `Exact`
    /// confirms the written prefix and `Pending` contains the known-undelivered
    /// suffix of adapter-owned units. An `AtLeast` count is only a lower bound,
    /// not a replay boundary. If a custom wrapped output performs external
    /// effects and then unwinds, retained units may overlap a prefix already
    /// delivered; after catching the unwind, audit those effects before
    /// deciding whether replay is safe. `Indeterminate` must be audited even
    /// when its buffer is empty. Pending delivery from an earlier call is
    /// separate from progress on the current transcode call.
    ///
    /// # Returns
    ///
    /// Returns the wrapped output and this layer's recovery state without
    /// flushing. After normal completion with determinate delivery progress,
    /// `Pending` contains units known to be undelivered and still owned by this
    /// layer; units already handed to a downstream buffered output belong to
    /// that output. If a custom wrapped output performs external effects and
    /// then unwinds, catching the unwind does not make `Pending` proof that no
    /// units were delivered. Reconcile those external effects before deciding
    /// whether to replay retained units. Match
    /// [`BufferedOutputRecovery::Pending`] and
    /// [`BufferedOutputRecovery::Indeterminate`] according to that recovery
    /// state.
    #[must_use = "the returned output and recovery state must be handled"]
    #[inline]
    pub fn into_parts(self) -> (O, BufferedOutputRecovery<O::Item>) {
        self.output.into_parts()
    }
}

impl<O> AsyncTranscodeEncodeOutput<O>
where
    O: AsyncOutput + Unpin,
    O::Item: Clone + Default + Unpin,
{
    /// Flushes pending transcoded units and the wrapped asynchronous output.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` after pending units are delivered and the sink is
    /// flushed. This includes older pending units as well as units committed
    /// by earlier transcode calls; it does not report progress for a current
    /// input slice.
    ///
    /// # Errors
    ///
    /// Returns output-delivery or flush errors from the wrapped output. The
    /// reported top-level progress may include work performed by deeper
    /// buffered layers. Inspect the structured `TransferError` cause and use
    /// `into_parts` at each layer to locate its retained suffix and recovery
    /// state. For example, an outer buffer can become empty after handing off
    /// four units while its sink accepts `ab`; `Exact(2)` then describes that
    /// deeper flush, and the inner layer retains `cd`. Cancellation or unwind
    /// can leave external effects uncertain; reconcile them before replay.
    pub async fn flush_async(&mut self) -> Result<()> {
        self.output.flush_async().await.map_err(transfer_error_to_io)
    }

    /// Delivers pending transcoded units to the directly wrapped output
    /// without flushing it. If that output is buffered, delivery only
    /// transfers ownership to that layer; use [`Self::flush_async`] to also
    /// advance the downstream flush operation.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` when older pending units have been handed to the
    /// directly wrapped output. It does not flush that output or report
    /// progress for a current transcode input slice.
    ///
    /// # Errors
    ///
    /// Returns output-delivery errors from the directly wrapped output. Exact
    /// progress identifies this layer's confirmed handoff and retained suffix;
    /// it does not flush a deeper layer. Inspect the structured
    /// `TransferError` cause and each layer's `into_parts` recovery state.
    /// Reconcile external effects after indeterminate delivery, cancellation,
    /// or a caught unwind before replaying units.
    pub async fn drain_async(&mut self) -> Result<()> {
        let capacity = self.output.capacity();
        self.output
            .ensure_spare_capacity_async(capacity)
            .await
            .map_err(transfer_error_to_io)
    }

    /// Runs encoder reset and buffers its stream-prefix units.
    ///
    /// # Type Parameters
    ///
    /// * `E` - Encoder producing the wrapped output item type.
    /// * `M` - Error mapper invoked for encoder failures.
    /// * `Value` - Logical input value type accepted by the encoder.
    ///
    /// # Parameters
    ///
    /// * `encoder` - Streaming encoder whose lifecycle is being started.
    /// * `map_error` - Maps transcoder errors into I/O errors.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` with the reset prefix retained in the buffer.
    /// Preparing the required spare capacity may deliver some or all older
    /// pending units before the encoder is called. A successful reset discards
    /// the previous stream's spare-capacity hint; any older units still held
    /// remain before the reset prefix in delivery order.
    ///
    /// # Errors
    ///
    /// Returns capacity planning, output delivery, allocation, or mapped reset
    /// errors. While preparing capacity, older pending units may be partially
    /// or fully delivered; before an error, any prefix confirmed as delivered
    /// may already have been removed. Cancellation likewise preserves only
    /// units still held by the adapter. This older-pending progress is separate
    /// from progress on the current reset call: if delivery fails before
    /// `encoder.reset` runs, no reset output was produced.
    ///
    /// # Panics
    ///
    /// Panics when `encoder` writes more units than its declared reset bound.
    pub async fn reset_async<E, M, Value>(&mut self, encoder: &mut E, map_error: &mut M) -> Result<()>
    where
        E: Transcoder<Input = Value, Output = O::Item>,
        M: FnMut(E::Error) -> Error,
    {
        let required = encoder.max_reset_output_len().map_err(capacity_error_to_invalid_data)?;
        self.ensure_spare_capacity_async(required).await?;
        let (units, output_index, available) = self.output.spare_raw_parts_mut();
        debug_assert!(available >= required);
        let written = encoder.reset(units, output_index).map_err(&mut *map_error)?;
        assert!(written <= required, "reset wrote beyond its bound");
        // SAFETY: `written` is bounded by the reserved spare range above.
        unsafe {
            self.output.advance(written);
        }
        self.required_spare = 1;
        Ok(())
    }

    /// Polls one cancellation-safe encoder operation.
    ///
    /// The adapter first validates the input range. A valid zero-count range
    /// completes as `Complete(0, 0)` without querying encoder capacity,
    /// preparing capacity, delivering old output, or calling the encoder. For
    /// example, with input `['x']`, `(input_index, count) == (1, 0)` is valid
    /// and completes, while `(2, 0)` is invalid and returns `InvalidInput`.
    /// With nonzero input, capacity
    /// planning, allocation, or delivery of older output may fail or return
    /// `Pending` before the encoder
    /// runs. One outer poll can perform multiple ready underlying writes while
    /// delivering old output; delivery statistics accumulate confirmed units
    /// across those writes. Once the encoder runs, its progress is validated
    /// before produced units are committed, and the poll returns without
    /// another poll; its [`TranscodeProgress`]
    /// describes that single encoding call. Advance a larger source range by
    /// [`TranscodeProgress::read`] and call again. For example, one poll can
    /// deliver
    /// `ab`, then fail a later write with `Exact(0)`, returning accumulated
    /// delivery `Exact(2)` while `cd` remains pending. In a different case, a
    /// poll after an earlier poll already confirmed `ab` can fail its first
    /// write with `Exact(0)`; `cd` remains pending and current input `x` is not
    /// encoded. An outer poll is not one underlying write.
    ///
    /// # Type Parameters
    ///
    /// * `E` - Encoder producing the wrapped output item type.
    /// * `M` - Error mapper invoked for encoder failures.
    /// * `Value` - Logical input value type accepted by the encoder.
    ///
    /// # Parameters
    ///
    /// * `cx` - Task context used by the sink to register readiness.
    /// * `encoder` - Streaming encoder called once after nonzero-input
    ///   preflight and old-output delivery complete.
    /// * `map_error` - Maps transcoder errors into I/O errors.
    /// * `input` - Source values.
    /// * `input_index` - First source value to transcode.
    /// * `count` - Number of source values available from `input_index`.
    ///
    /// # Returns
    ///
    /// Returns `Pending` while making output space without consuming input, or
    /// `Ready` with one validated encoder progress report or an error. Range
    /// validation comes first: with input `['x']`, `(1, 0)` is valid and
    /// returns `Complete(0, 0)` without querying capacity, preparing, handing
    /// off old output, or encoding, while `(2, 0)` returns `InvalidInput`.
    /// For nonzero input, each successful call invokes the encoder exactly
    /// once;
    /// advance a larger range by `read()` and call again. Preflight or
    /// old-output delivery can happen before encoding. A single
    /// poll may accumulate confirmed delivery over multiple underlying writes.
    /// If it delivers `ab` and a later write fails with `Exact(0)`, the error
    /// reports accumulated `Exact(2)` and `cd` remains pending. If an earlier
    /// poll already confirmed `ab`, a new poll whose first write fails with
    /// `Exact(0)` leaves `cd` pending and input `x` unencoded.
    ///
    /// # Errors
    ///
    /// Returns invalid input ranges, capacity planning, allocation, output
    /// delivery, contract, or mapped transcoder errors. Range validation and
    /// zero-count completion happen before output preparation; zero count
    /// returns `Complete(0, 0)` without handing off pending units. Preparation
    /// can deliver old units or return `Pending` before the encoder sees
    /// current input. An error is scoped to the current poll, but its delivery
    /// progress can accumulate across multiple underlying writes in that poll.
    /// A prefix confirmed by an earlier poll may already be removed. For
    /// example, if this poll first delivers `ab` and a later write fails with
    /// `Exact(0)`, the error can report accumulated `Exact(2)` while `cd`
    /// remains pending. If a previous poll already confirmed `ab`, this poll's
    /// first write can fail with `Exact(0)`; `cd` remains pending and `x` is
    /// not encoded. An encoder error does not
    /// provide general transactional rollback or complete progress: the encoder
    /// may already have advanced, but units written by its failing call are not
    /// committed to this adapter's pending output. Do not replay the original
    /// input range unless the concrete encoder provides an explicit recovery
    /// protocol. Previously committed pending units follow the wrapped output's
    /// recovery contract; reset starts a new logical stream and does not undo
    /// output already delivered.
    pub fn poll_transcode<E, M, Value>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        encoder: &mut E,
        map_error: &mut M,
        input: &[Value],
        input_index: usize,
        count: usize,
    ) -> Poll<Result<TranscodeProgress>>
    where
        E: TranscodeEncoder<Input = Value, Output = O::Item>,
        M: FnMut(E::Error) -> Error,
    {
        let input_end = SliceRange::checked_range_end(
            input.len(),
            input_index,
            count,
            "encode input range exceeds source buffer",
        )?;
        if count == 0 {
            return Poll::Ready(Ok(TranscodeProgress::complete(0, 0)));
        }
        let input = &input[..input_end];
        let this = self.as_mut().get_mut();
        let per_value = match encoder.max_transcode_output_len(1) {
            Ok(required) => required.max(1),
            Err(error) => {
                return Poll::Ready(Err(capacity_error_to_invalid_data(error)));
            }
        };
        let required_spare = this.required_spare.max(per_value);
        if let Err(error) = this.output.try_reserve_capacity(required_spare) {
            return Poll::Ready(Err(allocation_error(error)));
        }
        match Pin::new(&mut this.output).poll_ensure_spare_capacity(cx, required_spare) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(error)) => return Poll::Ready(Err(transfer_error_to_io(error))),
            Poll::Pending => return Poll::Pending,
        }
        let (units, output_index, available_output) = this.output.spare_raw_parts_mut();
        let progress = encoder
            .transcode(input, input_index, units, output_index)
            .map_err(&mut *map_error)
            .and_then(|progress| {
                validate_encode_progress(progress, input_index, count, output_index, available_output)
            });
        let progress = match progress {
            Ok(progress) => progress,
            Err(error) => return Poll::Ready(Err(error)),
        };
        // SAFETY: Progress validation proves the initialized output count fits
        // the spare window provided to the encoder.
        unsafe {
            this.output.advance(progress.written());
        }
        this.required_spare = if let TranscodeStatus::NeedOutput { required, .. } = progress.status() {
            required.get()
        } else {
            // `validate_encode_progress` rejects `NeedInput` before this
            // point.
            debug_assert!(progress.is_complete());
            1
        };
        Poll::Ready(Ok(progress))
    }

    /// Transcodes one cancellation-safe progress step into the retained buffer.
    ///
    /// This is the async wrapper for [`Self::poll_transcode`]. A successful
    /// nonzero request returns progress for exactly one encoder invocation;
    /// callers that need to consume a whole source range must advance the
    /// source index by [`TranscodeProgress::read`] and call it again. Awaiting
    /// may poll while older pending units are being delivered; the encoder is
    /// not called until that delivery completes. A zero-count request completes
    /// without invoking the encoder, and preflight or pending-output delivery
    /// can fail or return `Pending` before encoding.
    /// Range validation precedes all work; a valid zero-count range, including
    /// one at the input end, completes with `Complete(0, 0)` without querying
    /// or preparing capacity, delivering older output, or calling the encoder.
    /// With input `['x']`, `(1, 0)` is valid and completes, while `(2, 0)`
    /// returns `InvalidInput`. For nonzero input, each successful call
    /// corresponds to exactly one encoder invocation; advance a larger range
    /// by `read()` and call again.
    ///
    /// # Type Parameters
    ///
    /// * `E` - Encoder producing the wrapped output item type.
    /// * `M` - Error mapper invoked for encoder failures.
    /// * `Value` - Logical input value type accepted by the encoder.
    ///
    /// # Parameters
    ///
    /// * `encoder` - Encoder invoked once after nonzero-input preflight and
    ///   old-output delivery complete.
    /// * `map_error` - Maps encoder errors to I/O errors.
    /// * `input` - Source values borrowed for this operation.
    /// * `input_index` - Starting source offset.
    /// * `count` - Number of source values available at that offset.
    ///
    /// # Returns
    ///
    /// One validated progress report describing committed source consumption.
    /// Range validation happens first. For input `['x']`, `(1, 0)` is valid
    /// and returns `Complete(0, 0)` without querying or preparing capacity,
    /// delivering pending output, or encoding; `(2, 0)` returns
    /// `InvalidInput`. For nonzero input, each successful call invokes the
    /// encoder exactly once; advance a larger source range by `read()` and
    /// call again.
    ///
    /// # Errors
    ///
    /// Returns range, capacity, allocation, delivery, contract or mapped
    /// encoder errors, with pending units retained as described by
    /// [`Self::poll_transcode`]. The returned error is for the poll that
    /// produced it; confirmed delivery from earlier polls may already have
    /// been removed. One poll can contain multiple underlying writes, so its
    /// delivery error may accumulate confirmed units across those writes. For
    /// example, if this poll delivers `ab` and a later write fails with
    /// `Exact(0)`, the error reports accumulated `Exact(2)` and `cd` remains
    /// pending. If an earlier poll already confirmed `ab`, this poll's first
    /// write can fail with `Exact(0)` while `cd` remains pending and `x` stays
    /// unencoded. A valid zero-count range, including one at the input end,
    /// completes as `Complete(0, 0)` after range validation without calling the
    /// encoder, preparing capacity, or delivering old output. Each successful
    /// nonzero call invokes the encoder once. The error describes its current
    /// poll, not delivery confirmed by an earlier poll.
    pub async fn transcode_async<E, M, Value>(
        &mut self,
        encoder: &mut E,
        map_error: &mut M,
        input: &[Value],
        input_index: usize,
        count: usize,
    ) -> Result<TranscodeProgress>
    where
        E: TranscodeEncoder<Input = Value, Output = O::Item>,
        M: FnMut(E::Error) -> Error,
    {
        poll_fn(|cx| Pin::new(&mut *self).poll_transcode(cx, encoder, map_error, input, input_index, count)).await
    }

    /// Finishes the encoder and retains its final output for delivery.
    ///
    /// # Type Parameters
    ///
    /// * `E` - Encoder producing the wrapped output item type.
    /// * `M` - Error mapper invoked for encoder failures.
    /// * `Value` - Logical input value type accepted by the encoder.
    ///
    /// # Parameters
    ///
    /// * `encoder` - Streaming encoder whose lifecycle is being finished.
    /// * `map_error` - Maps transcoder errors into I/O errors.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` after final units are committed to the buffer. This
    /// commits the encoder's finish phase; call `flush_async` to continue later
    /// delivery instead of finishing the encoder again.
    ///
    /// # Errors
    ///
    /// Returns capacity planning, output delivery, allocation, or mapped finish
    /// errors. Capacity preparation may hand off older output before finishing.
    /// Call [`Self::flush_async`] after successful finalization to deliver
    /// final units. Keeping finalization separate from delivery lets a caller
    /// record the committed lifecycle before any later suspension point; after
    /// a delivery error, inspect per-layer structured recovery and do not
    /// finish again.
    ///
    /// # Panics
    ///
    /// Panics when `encoder` writes more units than its declared finish bound.
    pub async fn finish_async<E, M, Value>(&mut self, encoder: &mut E, map_error: &mut M) -> Result<()>
    where
        E: Transcoder<Input = Value, Output = O::Item>,
        M: FnMut(E::Error) -> Error,
    {
        let required = encoder
            .max_finish_output_len()
            .map_err(capacity_error_to_invalid_data)?;
        self.ensure_spare_capacity_async(required).await?;
        let (units, output_index, available) = self.output.spare_raw_parts_mut();
        debug_assert!(available >= required);
        let written = encoder.finish(units, output_index).map_err(&mut *map_error)?;
        assert!(written <= required, "finish wrote beyond its bound");
        // SAFETY: `written` is bounded by the reserved spare range above.
        unsafe {
            self.output.advance(written);
        }
        Ok(())
    }

    /// Reserves enough total buffer capacity and makes `count` spare slots
    /// available for one transcoder operation. Pending units may be delivered
    /// before the codec operation, and an async poll can return `Pending` until
    /// the wrapped output accepts them.
    ///
    /// # Parameters
    ///
    /// * `count` - Minimum spare units needed after any pending delivery.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the requested spare capacity is available.
    ///
    /// # Errors
    ///
    /// Returns allocation or wrapped output errors; undelivered units remain
    /// buffered.
    async fn ensure_spare_capacity_async(&mut self, count: usize) -> Result<()> {
        self.output.try_reserve_capacity(count).map_err(allocation_error)?;
        self.output
            .ensure_spare_capacity_async(count)
            .await
            .map_err(transfer_error_to_io)
    }
}

impl<O> fmt::Debug for AsyncTranscodeEncodeOutput<O>
where
    O: AsyncOutput,
    O::Item: Clone + Default,
    AsyncBufferedOutput<O>: fmt::Debug,
{
    /// Formats this asynchronous output adapter for debugging.
    ///
    /// # Parameters
    ///
    /// * `formatter` - Destination for the adapter and wrapped buffer
    ///   description.
    ///
    /// # Returns
    ///
    /// `Ok(())` after the description is written.
    ///
    /// # Errors
    ///
    /// Propagates errors reported by the formatter.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AsyncTranscodeEncodeOutput")
            .field("output", &self.output)
            .finish()
    }
}
