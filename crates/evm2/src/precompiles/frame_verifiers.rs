//! Pure EIP-8141 claim verifiers. Failure halts the call and consumes all forwarded gas.

use crate::{
    interpreter::GasTracker,
    precompiles::{PrecompileError, PrecompileHalt, PrecompileOutput, PrecompileResult},
    utils::bool_to_bytes32,
};
use alloy_eips::eip8141::{
    LEANSPHINCS_PUBLIC_KEY_LENGTH, LEANSPHINCS_SIGNATURE_LENGTH, PROOF_CLAIM_LENGTH, SECP256K1N,
};
use alloy_primitives::{Address, U256, keccak256};

/// Execution gas consumed by the secp256k1 verifier, excluding frame-entry access.
pub const SECP256K1_GAS: u64 = 3_000;
/// Execution gas consumed by the leanSPHINCS verifier, excluding frame-entry access.
pub const LEANSPHINCS_GAS: u64 = 21_200;

const _: () = assert!(lean_sphincs::SIG_SIZE == LEANSPHINCS_SIGNATURE_LENGTH);
const _: () = assert!(lean_sphincs::PUB_KEY_SIZE == LEANSPHINCS_PUBLIC_KEY_LENGTH);
const _: () = assert!(lean_sphincs::MESSAGE_LEN == 36);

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

/// Verifies exactly `key[32] || msg[32] || v[1] || r[32] || s[32]`.
/// The key is a left-padded address and v is 0 or 1. Invalid inputs halt the call.
pub fn secp256k1(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    charge(gas, SECP256K1_GAS)?;
    let valid = if let Ok(input) = <&[u8; 129]>::try_from(input) {
        let r = U256::from_be_slice(&input[65..97]);
        let s = U256::from_be_slice(&input[97..129]);
        input[64] <= 1
            && r > U256::ZERO
            && r < SECP256K1N
            && s > U256::ZERO
            && s <= SECP256K1N / U256::from(2)
            && crate::precompiles::crypto()
                .secp256k1_ecrecover(
                    arrayref::array_ref![input, 65, 64],
                    input[64],
                    arrayref::array_ref![input, 32, 32],
                )
                .is_ok_and(|key| key.as_slice() == &input[..32])
    } else {
        false
    };
    outcome(valid, gas)
}

/// Verifies `key[32] || msg[32] || pk[36] || signature[5646]` with leanVM beta.3.
/// The key is `keccak256(pk)` and the signed message is `msg || 0x00000000`.
pub fn leansphincs(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    charge(gas, LEANSPHINCS_GAS)?;
    let valid = if let Ok(input) = <&[u8; PROOF_CLAIM_LENGTH
         + LEANSPHINCS_PUBLIC_KEY_LENGTH
         + LEANSPHINCS_SIGNATURE_LENGTH]>::try_from(input)
    {
        let pk = arrayref::array_ref![input, PROOF_CLAIM_LENGTH, LEANSPHINCS_PUBLIC_KEY_LENGTH];
        let signature = arrayref::array_ref![
            input,
            PROOF_CLAIM_LENGTH + LEANSPHINCS_PUBLIC_KEY_LENGTH,
            LEANSPHINCS_SIGNATURE_LENGTH
        ];
        let mut message = [0; lean_sphincs::MESSAGE_LEN];
        message[..32].copy_from_slice(&input[32..PROOF_CLAIM_LENGTH]);
        keccak256(pk).as_slice() == &input[..32]
            && lean_sphincs::verify(
                &lean_sphincs::LeanSphincsPublicKey::from_bytes(pk),
                &message,
                &lean_sphincs::LeanSphincsSignature::from_bytes(signature),
            )
    } else {
        false
    };
    outcome(valid, gas)
}

/// Evaluates a reserved protocol verifier, without looking up account state.
pub(crate) fn verify(address: Address, input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
    match address {
        alloy_eips::eip8141::SECP256K1_VERIFIER => secp256k1(input, gas),
        alloy_eips::eip8141::LEANSPHINCS_VERIFIER => leansphincs(input, gas),
        _ => Err(PrecompileHalt::InvalidFrameProof.into()),
    }
}
