//! Bogota frame introspection and approval instructions.

use crate::{
    interpreter::{Host, InstrStop},
    utils::{WordExt, b256_to_word, read_word_padded},
};
use evm2_macros::instruction;

#[instruction(dynamic_gas)]
pub fn approve(cx: _, [offset, len, scope]: [Word]) -> Result {
    let output = super::control::output_memory_range(cx.gas, cx.state, offset, len)?;
    let address = cx.state.message().destination;
    let left = cx.gas.reservoir();
    let charge =
        cx.state.host().approve_frame(address, *scope, left).map_err(|e| cx.state.fail(e))?;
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

#[instruction]
pub fn hasclaim(cx: _, [verifier, key, msg]: [Word]) -> Result<out> {
    *out =
        cx.state.host().frame_has_claim(*verifier, *key, *msg).ok_or(InstrStop::OpcodeNotFound)?;
}
