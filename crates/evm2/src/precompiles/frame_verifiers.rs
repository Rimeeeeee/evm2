//! Pure EIP-8141 claim verifiers. Failure halts the call and consumes all forwarded gas.

use crate::{
    interpreter::GasTracker,
    precompiles::{PrecompileError, PrecompileHalt, PrecompileOutput, PrecompileResult},
    utils::bool_to_bytes32,
};
use alloy_eips::eip8141::{
    LEANSPHINCS_PUBLIC_KEY_LENGTH, LEANSPHINCS_SIGNATURE_LENGTH, SECP256K1N,
};
use alloy_primitives::{Address, U256};

/// Execution gas consumed by the secp256k1 verifier, excluding frame-entry access.
pub const SECP256K1_GAS: u64 = 3_000;
/// Execution gas consumed by the leanSPHINCS verifier, excluding frame-entry access.
pub const LEANSPHINCS_GAS: u64 = 23_500;

const _: () = assert!(lean_sphincs::SIG_SIZE == LEANSPHINCS_SIGNATURE_LENGTH);
const _: () = assert!(lean_sphincs::PUB_KEY_SIZE == LEANSPHINCS_PUBLIC_KEY_LENGTH);
const _: () = assert!(lean_sphincs::MESSAGE_LEN == 40);

fn charge(gas: &mut GasTracker, cost: u64) -> Result<(), PrecompileError> {
    if gas.spend(cost).is_err() {
        gas.set_remaining(0);
        return Err(PrecompileHalt::OutOfGas.into());
    }
    Ok(())
}

fn outcome(valid: bool, gas: &mut GasTracker) -> PrecompileResult {
    if !valid {
        gas.set_remaining(0);
        return Err(PrecompileHalt::InvalidFrameProof.into());
    }
    Ok(PrecompileOutput::new(bool_to_bytes32(true)))
}

/// Verifies a 32-byte address key, a 32-byte message, and a 65-byte signature.
pub fn secp256k1(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    secp256k1_with_message(input, None, gas)
}

fn secp256k1_with_message(
    input: &[u8],
    message: Option<&[u8; 32]>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    charge(gas, SECP256K1_GAS)?;
    let valid = if let Ok(input) = <&[u8; 131]>::try_from(input)
        && input.starts_with(&[32, 32])
    {
        let r = U256::from_be_slice(&input[67..99]);
        let s = U256::from_be_slice(&input[99..131]);
        input[66] <= 1
            && r > U256::ZERO
            && r < SECP256K1N
            && s > U256::ZERO
            && s <= SECP256K1N / U256::from(2)
            && crate::precompiles::crypto()
                .secp256k1_ecrecover(
                    arrayref::array_ref![input, 67, 64],
                    input[66],
                    message.unwrap_or(arrayref::array_ref![input, 34, 32]),
                )
                .is_ok_and(|key| key.as_slice() == &input[2..34])
    } else {
        false
    };
    outcome(valid, gas)
}

/// Verifies a 40-byte leanSPHINCS key and message with a 6,772-byte signature.
pub fn leansphincs(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    leansphincs_with_message(input, None, gas)
}

fn leansphincs_with_message(
    input: &[u8],
    message: Option<&[u8; 40]>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    charge(gas, LEANSPHINCS_GAS)?;
    const MESSAGE_START: usize = 2 + LEANSPHINCS_PUBLIC_KEY_LENGTH;
    const PROOF_START: usize = MESSAGE_START + lean_sphincs::MESSAGE_LEN;
    let valid = if let Ok(input) =
        <&[u8; PROOF_START + LEANSPHINCS_SIGNATURE_LENGTH]>::try_from(input)
        && input.starts_with(&[40, 40])
    {
        let pk = arrayref::array_ref![input, 2, LEANSPHINCS_PUBLIC_KEY_LENGTH];
        let message = message.unwrap_or(arrayref::array_ref![
            input,
            MESSAGE_START,
            lean_sphincs::MESSAGE_LEN
        ]);
        let signature = arrayref::array_ref![input, PROOF_START, LEANSPHINCS_SIGNATURE_LENGTH];
        lean_sphincs::verify(
            &lean_sphincs::LeanSphincsPublicKey::from_bytes(pk),
            message,
            &lean_sphincs::LeanSphincsSignature::from_bytes(signature),
        )
    } else {
        false
    };
    outcome(valid, gas)
}

/// Evaluates a reserved protocol verifier, without looking up account state.
pub(crate) fn verify(
    address: Address,
    input: &[u8],
    signing_hash: Option<&[u8; 40]>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    match address {
        alloy_eips::eip8141::SECP256K1_VERIFIER => secp256k1_with_message(
            input,
            signing_hash.map(|hash| arrayref::array_ref![hash, 0, 32]),
            gas,
        ),
        alloy_eips::eip8141::LEANSPHINCS_VERIFIER => {
            leansphincs_with_message(input, signing_hash, gas)
        }
        _ => Err(PrecompileHalt::InvalidFrameProof.into()),
    }
}
