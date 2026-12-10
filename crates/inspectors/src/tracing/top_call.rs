//! Hooks for the root-only Geth call tracer.

use super::{TraceStackEntry, TracingInspector};
use alloc::sync::Arc;
use alloy_consensus::TxEip8141;
use alloy_eips::eip8141::{Frame, FrameReceipt};
use alloy_primitives::{Address, Bytes, Log};
use evm2::{
    EvmTypes, Inspector,
    ethereum::eip8141::FrameGas,
    interpreter::{InstrStop, Interpreter, Message, MessageResult, MessageResultExt},
};

/// Uses the ordinary recorder for the root. Hidden messages only need a checkpoint for
/// reverted log indices. Their stack entries have no corresponding arena node.
pub(super) struct TopCall<'a>(pub(super) &'a mut TracingInspector);

impl TopCall<'_> {
    fn hidden<T: EvmTypes>(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
    ) -> bool {
        let tracer = &mut self.0;
        if tracer.trace_stack.is_empty()
            && (message.depth == 0 || tracer.frame_transaction.is_some())
        {
            return false;
        }
        // Parentless calls have always been exempt from the input budget, including at depth > 0.
        if tracer.config.record_inputs && !tracer.trace_stack.is_empty() {
            tracer.budget.reserve(message.input.len());
        }
        tracer.features = interp.version().features;
        tracer.spec_id.get_or_insert(interp.spec());
        tracer.trace_stack.push(TraceStackEntry {
            trace_idx: TraceStackEntry::HIDDEN,
            log_count: tracer.log_count,
        });
        tracer.budget.halt(interp, false);
        true
    }

    fn end<E>(&mut self, address: Address, result: &MessageResultExt<E>) {
        let tracer = &mut self.0;
        if tracer.last_trace_idx() != TraceStackEntry::HIDDEN {
            tracer.fill_trace_on_call_end(address, result);
        } else {
            let checkpoint = tracer.pop_trace();
            if !result.is_success() {
                tracer.log_count = checkpoint.log_count;
            }
        }
    }
}

impl<T: EvmTypes> Inspector<T> for TopCall<'_> {
    fn frame_transaction_start(
        &mut self,
        tx: &Arc<TxEip8141>,
        gas: &FrameGas,
        host: &mut T::Host<'_>,
    ) {
        Inspector::<T>::frame_transaction_start(self.0, tx, gas, host);
    }

    fn frame_start(&mut self, index: usize, frame: &Frame, host: &mut T::Host<'_>) {
        Inspector::<T>::frame_start(self.0, index, frame, host);
    }

    fn frame_end(
        &mut self,
        index: usize,
        receipt: &FrameReceipt,
        output: &Bytes,
        stop: InstrStop,
        host: &mut T::Host<'_>,
    ) {
        Inspector::<T>::frame_end(self.0, index, receipt, output, stop, host);
    }

    fn frame_transaction_end(&mut self, result: &evm2::TxResult<T>, host: &mut T::Host<'_>) {
        Inspector::<T>::frame_transaction_end(self.0, result, host);
    }

    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if self.0.last_trace_idx() != TraceStackEntry::HIDDEN {
            self.0.initialize_interp(interp);
        }
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.0.budget.halt(interp, true);
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.0.budget.halt(interp, true);
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if self.hidden(interp, message) { None } else { self.0.call(interp, message) }
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if self.hidden(interp, message) { None } else { self.0.create(interp, message) }
    }

    fn call_end(
        &mut self,
        _: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.end(message.destination, result);
    }

    fn create_end(
        &mut self,
        _: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.end(message.destination, result);
    }

    fn log(&mut self, log: &Log, host: &mut T::Host<'_>) {
        if self.0.trace_stack.last().is_none_or(|entry| entry.trace_idx != TraceStackEntry::HIDDEN)
        {
            Inspector::<T>::log(self.0, log, host);
        } else if self.0.config.record_logs {
            self.0.next_log_index(host);
        }
    }

    fn logs_end(&mut self, count: usize) {
        Inspector::<T>::logs_end(self.0, count);
    }
}
