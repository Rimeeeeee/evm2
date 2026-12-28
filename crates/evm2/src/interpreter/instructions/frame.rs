//! Bogota frame introspection and approval instructions.

use crate::{
    interpreter::{Host, InstrStop},
    utils::{WordExt, b256_to_word, read_word_padded},
};
use alloy_eips::eip8141::{MAX_PROOF_CLAIM_LENGTH, MIN_PROOF_CLAIM_LENGTH};
use evm2_macros::instruction;

#[instruction(dynamic_gas)]
pub fn approve(cx: _, [offset, len, scope]: [Word]) -> Result {
    let output = super::control::output_memory_range(cx.gas, cx.state, offset, len)?;
    let address = cx.state.message().destination;
    let left = cx.gas.reservoir();
    let is_static = cx.state.is_static();
    let charge = cx
        .state
        .host()
        .approve_frame(address, *scope, left, is_static)
        .map_err(|e| cx.state.fail(e))?;
    cx.gas.spend_state(charge)?;
    cx.state.set_output(output);
    Err(InstrStop::Return)
}

#[instruction(dynamic_gas)]
pub fn txparam(cx: _, [param]: [Word]) -> Result<out> {
    let left = cx.gas.reservoir();
    *out = cx.state.host().frame_tx_param(*param, left).ok_or(InstrStop::OpcodeNotFound)?;
}

#[instruction]
pub fn framedataload(cx: _, [offset, index]: [Word]) -> Result<out> {
    let data = cx.state.host().frame_data(*index).ok_or(InstrStop::OpcodeNotFound)?;
    *out = b256_to_word(read_word_padded(&data, offset.to_usize_saturated()));
}

#[instruction(dynamic_gas)]
pub fn framedatacopy(cx: _, [memory, offset, len, index]: [Word]) -> Result {
    let data = cx.state.host().frame_data(*index).ok_or(InstrStop::OpcodeNotFound)?;
    let length = len.to_usize()?;
    // SAFETY: Charging and copying data make no host calls.
    let gas_params = unsafe { cx.state.gas_params_detached() };
    cx.gas.spend(gas_params.copy_cost(length))?;
    super::env::copy_data(cx.gas, &mut cx.state.0.memory, gas_params, memory, offset, length, &data)
}

#[instruction]
pub fn frameparam(cx: _, [index, param]: [Word]) -> Result<out> {
    *out = cx.state.host().frame_param(*index, *param).ok_or(InstrStop::OpcodeNotFound)?;
}

#[instruction(dynamic_gas)]
pub fn hasclaim(cx: _, [verifier, offset, len]: [Word]) -> Result<out> {
    let length = len.to_usize_saturated();
    let range = if (MIN_PROOF_CLAIM_LENGTH..=MAX_PROOF_CLAIM_LENGTH).contains(&length) {
        cx.gas.spend(3 * length.div_ceil(32) as u64)?;
        super::control::output_memory_range(cx.gas, cx.state, offset, len)?
    } else {
        0..0
    };
    let memory = &cx.state.0.memory;
    // SAFETY: The host is initialized for execution. Instructions do not borrow it as a hook.
    let host = unsafe { cx.state.0.host.unwrap_unchecked().as_ref() };
    let claim = memory.slice(range.start as usize, (range.end - range.start) as usize);
    *out = host.frame_has_claim(*verifier, claim).ok_or(InstrStop::OpcodeNotFound)?;
}
