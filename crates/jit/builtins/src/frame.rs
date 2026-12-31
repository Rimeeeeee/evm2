//! Runtime operations for compiled frame instructions.

use super::*;
use alloy_eips::eip8141::{MAX_PROOF_CLAIM_LENGTH, MIN_PROOF_CLAIM_LENGTH};

#[inline]
pub unsafe fn __revmc_builtin_approve<T: EvmTypesHost>(
    ecx: &mut EvmContext<'_, '_, '_, T>,
    sp: &mut [EvmWord; 3],
) -> BuiltinResult {
    let rev![offset, len, scope] = sp;
    let len = word_to_usize(len.to_u256())?;
    let offset = if len == 0 { 0 } else { word_to_usize(offset.to_u256())? };
    let output = output_memory_range(ecx, offset, len)?;
    let address = ecx.message().destination;
    let left = ecx.gas.reservoir();
    let is_static = ecx.is_static();
    let charge = ecx
        .host()
        .approve_frame(address, scope.to_u256(), left, is_static)
        .map_err(|e| ecx.interpreter_mut().fail(e))?;
    ecx.gas.spend_state(charge)?;
    ecx.interpreter_mut().set_output(output);
    Err(InstrStop::Return.into())
}

#[inline]
pub unsafe fn __revmc_builtin_txparam<T: EvmTypesHost>(
    ecx: &mut EvmContext<'_, '_, '_, T>,
    param: &mut EvmWord,
) -> BuiltinResult {
    let left = ecx.gas.reservoir();
    *param =
        ecx.host().frame_tx_param(param.to_u256(), left).ok_or(InstrStop::OpcodeNotFound)?.into();
    Ok(())
}

#[inline]
pub unsafe fn __revmc_builtin_framedataload<T: EvmTypesHost>(
    ecx: &mut EvmContext<'_, '_, '_, T>,
    sp: &mut [EvmWord; 2],
) -> BuiltinResult {
    let rev![offset, index] = sp;
    let data = ecx.host().frame_data(index.to_u256()).ok_or(InstrStop::OpcodeNotFound)?;
    let offset = offset.to_u256().saturating_to::<usize>();
    *index = U256::from_be_bytes(read_word_padded(&data, offset).0).into();
    Ok(())
}

#[inline]
pub unsafe fn __revmc_builtin_frameparam<T: EvmTypesHost>(
    ecx: &mut EvmContext<'_, '_, '_, T>,
    sp: &mut [EvmWord; 2],
) -> BuiltinResult {
    let rev![index, param] = sp;
    *param = ecx
        .host()
        .frame_param(index.to_u256(), param.to_u256())
        .ok_or(InstrStop::OpcodeNotFound)?
        .into();
    Ok(())
}

#[inline]
pub unsafe fn __revmc_builtin_hasclaim<T: EvmTypesHost>(
    ecx: &mut EvmContext<'_, '_, '_, T>,
    sp: &mut [EvmWord; 3],
) -> BuiltinResult {
    let rev![verifier, offset, len] = sp;
    let length = len.to_u256().saturating_to::<usize>();
    let (offset, length) = if (MIN_PROOF_CLAIM_LENGTH..=MAX_PROOF_CLAIM_LENGTH).contains(&length) {
        ecx.gas.spend(3 * length.div_ceil(32) as u64)?;
        let offset = word_to_usize(offset.to_u256())?;
        ensure_memory(ecx, offset, length)?;
        (offset, length)
    } else {
        (0, 0)
    };
    let (memory, host) = ecx.interpreter_mut().memory_host();
    *len = host
        .frame_has_claim(verifier.to_u256(), memory.slice(offset, length))
        .ok_or(InstrStop::OpcodeNotFound)?
        .into();
    Ok(())
}

#[inline]
pub unsafe fn __revmc_builtin_framedatacopy<T: EvmTypesHost>(
    ecx: &mut EvmContext<'_, '_, '_, T>,
    sp: &mut [EvmWord; 4],
) -> BuiltinResult {
    let rev![memory, offset, len, index] = sp;
    let data = ecx.host().frame_data(index.to_u256()).ok_or(InstrStop::OpcodeNotFound)?;
    let len = word_to_usize(len.to_u256())?;
    let offset = offset.to_u256().saturating_to::<usize>();
    ecx.gas.spend(ecx.gas_params().copy_cost(len))?;
    if len != 0 {
        let memory = word_to_usize(memory.to_u256())?;
        ensure_memory(ecx, memory, len)?;
        ecx.memory_mut().set_data(memory, offset, len, &data);
    }
    Ok(())
}
