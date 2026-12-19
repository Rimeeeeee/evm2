//! `ecrecover` precompile.
//!
//! Depending on enabled features, it will use different implementations of `ecrecover`.
//! * [`k256`](https://crates.io/crates/k256) - uses maintained pure rust lib `k256`, it is perfect
//!   use for no_std environments.
//! * [`secp256k1`](https://crates.io/crates/secp256k1) - uses `bitcoin_secp256k1` lib, it is a C
//!   implementation of secp256k1 used in bitcoin core. It is faster than k256 and enabled by
//!   default and in std environment.
//!
//! Order of preference is `secp256k1` -> `k256`. Where if no features are enabled, it will use
//! `k256`.
//!
//! Input format:
//! [32 bytes for message][64 bytes for signature][1 byte for recovery id]
//!
//! Output format:
//! [32 bytes for recovered address]

#[cfg(feature = "secp256k1")]
pub(crate) mod bitcoin_secp256k1;
pub(crate) mod k256;

use crate::{
    Evm, EvmFeatures, EvmTypesHost,
    constants::{EIP7702_BYTECODE_LEN, EIP7702_MAGIC_BYTES, EIP7702_VERSION},
    interpreter::{GasTracker, Message},
    precompiles::{PrecompileOutput, PrecompileResult},
    utils::right_pad,
    version::GasId,
};
use alloy_primitives::{Address, B256, Bytes, keccak256};

/// `ecrecover` precompile function. Read more about input and output format in [this module
/// docs](self).
pub fn run<T: EvmTypesHost>(
    evm: &mut Evm<'_, T>,
    message: &Message<T>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    const ECRECOVER_BASE: u64 = 3_000;

    let restrict_recovery = evm.feature(EvmFeatures::EIP8151);
    gas.spend(if restrict_recovery { 2_800 } else { ECRECOVER_BASE })?;

    let input = right_pad::<128>(evm.message_input(message));

    // `v` must be a 32-byte big-endian integer equal to 27 or 28.
    if !(input[32..63].iter().all(|&b| b == 0) && matches!(input[63], 27 | 28)) {
        return Ok(PrecompileOutput::new(Bytes::new()));
    }

    let msg = input.first_chunk().unwrap();
    let recid = input[63] - 27;
    let sig = input.last_chunk().unwrap();

    let Ok(recovered) = crate::precompiles::crypto().secp256k1_ecrecover(sig, recid, msg) else {
        return Ok(PrecompileOutput::new(Bytes::new()));
    };
    if restrict_recovery {
        let digest = B256::from_slice(msg);
        let input = *input;
        let address = Address::from_word(recovered.into());
        let warm_cost = evm.version().gas_params.get(GasId::WarmStorageReadCost);
        let access_cost = if evm.state().is_account_warm(&address) {
            warm_cost
        } else {
            evm.version().gas_params.cold_account_additional_cost() + warm_cost
        };
        gas.spend(access_cost + warm_cost)?;
        let mut account = evm.state_mut().account(&address)?;
        account.warm();
        let code = account.load_code()?;
        let raw = code.original_byte_slice();
        let permitted = is_ecrecover_code_permitted(raw);
        drop(account);
        evm.inspect_ecrecover(address, digest, permitted);
        if !permitted && !evm.state().is_vouched(&address, &keccak256(input).into()) {
            return Ok(PrecompileOutput::new(Bytes::new()));
        }
    }
    Ok(PrecompileOutput::new(recovered.to_vec().into()))
}

/// Returns the EIP-8151 raw-code class, independently of signature vouches.
fn is_ecrecover_code_permitted(raw: &[u8]) -> bool {
    raw.is_empty()
        || (raw.len() == EIP7702_BYTECODE_LEN
            && raw.starts_with(EIP7702_MAGIC_BYTES)
            && raw[2] == EIP7702_VERSION)
}

pub(crate) fn ecrecover_bytes(sig: &[u8; 64], recid: u8, msg: &[u8; 32]) -> Option<[u8; 32]> {
    ecrecover(sig.into(), recid, msg.into()).ok().map(|address| address.0)
}

// Select the correct implementation based on the enabled features.
core::cfg_select! {
    feature = "secp256k1" => {
        pub(crate) use bitcoin_secp256k1::ecrecover;
    }
    _ => {
        pub(crate) use k256::ecrecover;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::k256::{
        FieldBytes, ProjectivePoint, Scalar, Secp256k1,
        ecdsa::{RecoveryId, Signature, SigningKey, VerifyingKey},
        elliptic_curve::{Curve, PrimeField, bigint::U256, ops::Reduce, sec1::ToSec1Point},
    };
    use alloy_primitives::{B256, B512, keccak256};
    use rand::{RngExt, SeedableRng, rngs::StdRng};

    /// `ecrecover` as implemented with `VerifyingKey::recover_from_prehash`.
    fn recover_from_prehash_ct(sig: &B512, mut recid: u8, msg: &B256) -> Option<B256> {
        let sig = Signature::from_slice(sig.as_slice()).ok()?;
        let sig_normalized = sig.normalize_s();
        if sig != sig_normalized {
            recid ^= 1;
        }
        let recid = RecoveryId::from_byte(recid).unwrap();
        let key = VerifyingKey::recover_from_prehash(&msg[..], &sig_normalized, recid).ok()?;
        let mut hash = keccak256(&key.to_sec1_point(false).as_bytes()[1..]);
        hash[..12].fill(0);
        Some(hash)
    }

    fn check(sig: &B512, recid: u8, msg: &B256) -> bool {
        let expected = recover_from_prehash_ct(sig, recid, msg);
        assert_eq!(
            k256::ecrecover(sig, recid, msg).ok(),
            expected,
            "k256: sig={sig} recid={recid} msg={msg}"
        );
        #[cfg(feature = "secp256k1")]
        assert_eq!(
            bitcoin_secp256k1::ecrecover(sig, recid, msg).ok(),
            expected,
            "secp256k1: sig={sig} recid={recid} msg={msg}"
        );
        expected.is_some()
    }

    fn sig_bytes(r: &[u8; 32], s: &[u8; 32]) -> B512 {
        let mut sig = B512::ZERO;
        sig[..32].copy_from_slice(r);
        sig[32..].copy_from_slice(s);
        sig
    }

    fn be(x: U256) -> [u8; 32] {
        x.to_be_bytes().into()
    }

    #[test]
    fn k256_ecrecover_vartime_matches_constant_time() {
        let n = *Secp256k1::ORDER;
        let one = U256::ONE;
        let half_n = n >> 1;
        let rs = [
            U256::ZERO,
            one,
            U256::from(2u8),
            U256::from(0xdead_beefu32),
            U256::ONE << 128,
            half_n,
            n.wrapping_sub(&one),
            n,
            n.wrapping_add(&one),
            U256::MAX,
        ];
        let ss = [
            U256::ZERO,
            one,
            U256::from(0xdead_beefu32),
            half_n,
            half_n.wrapping_add(&one),
            n.wrapping_sub(&one),
            n,
            U256::MAX,
        ];
        let msgs = [
            B256::ZERO,
            B256::repeat_byte(0xff),
            B256::from(be(n)),
            B256::from(be(n.wrapping_sub(&one))),
            keccak256(b"edge"),
        ];

        let mut recovered = [0usize; 4];
        for r in rs {
            for s in ss {
                let sig = sig_bytes(&be(r), &be(s));
                for msg in &msgs {
                    for recid in 0..4 {
                        recovered[recid as usize] += check(&sig, recid, msg) as usize;
                    }
                }
            }
        }
        // Small `r` must recover for the x-reduced ids too.
        assert!(recovered.iter().all(|&c| c > 0), "{recovered:?}");

        // With `R = k*G`, `r = x(R)`, `s = 1` and message `k` the recovered point is the identity.
        for k in 1u8..20 {
            let point = (ProjectivePoint::GENERATOR * Scalar::from(u64::from(k))).to_affine();
            let encoded = point.to_sec1_point(true);
            let r = encoded.x().unwrap();
            let sig = sig_bytes(&(*r).into(), &be(U256::ONE));
            let recid = encoded.as_bytes()[0] & 1;
            let msg = B256::from(be(U256::from(k)));
            assert!(!check(&sig, recid, &msg));
        }

        let mut rng = StdRng::seed_from_u64(0x6563_7265);
        let mut recovered = [0usize; 4];
        for _ in 0..300 {
            let key = SigningKey::from_bytes(&FieldBytes::from(rng.random::<[u8; 32]>())).unwrap();
            let msg = B256::from(rng.random::<[u8; 32]>());
            let (sig, id) = key.sign_prehash_recoverable(msg.as_slice());
            let (r, s) = (sig.r().to_repr(), sig.s().to_repr());
            let high_s = (-*sig.s().as_ref()).to_repr();
            let other_msg = B256::from(rng.random::<[u8; 32]>());

            for s in [s, high_s] {
                let sig = sig_bytes(&r.into(), &s.into());
                for recid in 0..4 {
                    recovered[recid as usize] += check(&sig, recid, &msg) as usize;
                    check(&sig, recid, &other_msg);
                }
            }
            // The genuine signature recovers the signer's address.
            let sig = sig_bytes(&r.into(), &s.into());
            let mut address = keccak256(&key.verifying_key().to_sec1_point(false).as_bytes()[1..]);
            address[..12].fill(0);
            assert_eq!(k256::ecrecover(&sig, id.to_byte(), &msg).ok(), Some(address));

            // Random scalars as `r` and `s`: about half of the `r` values lie on the curve.
            let r = Scalar::reduce(&FieldBytes::from(rng.random::<[u8; 32]>()));
            let s = Scalar::reduce(&FieldBytes::from(rng.random::<[u8; 32]>()));
            check(
                &sig_bytes(&r.to_repr().into(), &s.to_repr().into()),
                rng.random_range(0..4),
                &msg,
            );
        }
        assert!(recovered[..2].iter().all(|&c| c > 0), "{recovered:?}");
    }
}

#[cfg(test)]
mod eip8151_tests {
    use super::*;
    use crate::{
        BaseEvmTypes, Precompiles, SpecId,
        bytecode::Bytecode,
        env::BlockEnvExt,
        evm::{AccountInfo, InMemoryDB},
        interpreter::{Host, InstrStop, MessageExt, op},
        precompiles::SECP256K1_ECRECOVER,
        registry::TxRegistry,
    };
    use ::k256::ecdsa::SigningKey;
    use alloc::vec;
    use alloy_primitives::U256;

    fn signed_input() -> (Address, [u8; 128]) {
        let key = SigningKey::from_slice(&[0x11; 32]).unwrap();
        let address =
            Address::from_raw_public_key(&key.verifying_key().to_sec1_point(false).as_bytes()[1..]);
        let hash = [0x42; 32];
        let (signature, recovery_id) = key.sign_prehash_recoverable(&hash);
        let mut input = [0; 128];
        input[..32].copy_from_slice(&hash);
        input[63] = 27 + recovery_id.to_byte();
        input[64..].copy_from_slice(&signature.to_bytes());
        (address, input)
    }

    fn recovery_evm(
        spec: SpecId,
        address: Address,
        code: Option<Bytecode>,
    ) -> Evm<'static, BaseEvmTypes> {
        let mut db = InMemoryDB::default();
        if let Some(code) = code {
            db.insert_account_info(&address, AccountInfo::default().with_code(code));
        }
        let mut evm =
            Evm::new(spec, BlockEnvExt::default(), TxRegistry::new(), db, Precompiles::base(spec));
        evm.state_mut().enable_bal_builder();
        evm
    }

    fn recover(
        evm: &mut Evm<'_, BaseEvmTypes>,
        input: &[u8; 128],
        gas: &mut GasTracker,
    ) -> PrecompileResult {
        let message = Message::<BaseEvmTypes> {
            input: Bytes::copy_from_slice(input).into(),
            ..Default::default()
        };
        SECP256K1_ECRECOVER().run()(evm, &message, gas)
    }

    #[test]
    fn recovery_checks_raw_code_only_after_activation() {
        let (address, input) = signed_input();
        let delegate = Address::with_last_byte(0x42);
        let delegation = Bytecode::new_eip7702(delegate);
        let mut wrong_version = delegation.original_byte_slice().to_vec();
        wrong_version[2] = EIP7702_VERSION + 1;
        let mut long = delegation.original_byte_slice().to_vec();
        long.push(0);
        let cases = [
            (None, true),
            (Some(Bytecode::default()), true),
            (Some(Bytecode::new_legacy(Bytes::from_static(&[0]))), false),
            (Some(delegation.clone()), true),
            (Some(Bytecode::new_legacy(delegation.original_byte_slice().to_vec().into())), true),
            (Some(Bytecode::new_legacy(wrong_version.into())), false),
            (Some(Bytecode::new_legacy(long.into())), false),
            (Some(Bytecode::new_legacy(vec![0xef, 0x01, 0x00].into())), false),
        ];
        for spec in [SpecId::AMSTERDAM, SpecId::BOGOTA] {
            for (code, permitted) in &cases {
                let mut evm = recovery_evm(spec, address, code.clone());
                let mut gas = GasTracker::new(10_000);
                let output = recover(&mut evm, &input, &mut gas).unwrap();
                let activated = spec == SpecId::BOGOTA;
                let expected = if !activated || *permitted {
                    address.into_word().as_slice().to_vec()
                } else {
                    vec![]
                };
                assert_eq!(output.bytes(), expected, "{spec:?}, {code:?}");
                assert_eq!(gas.spent(), if activated { 5_900 } else { 3_000 });
                assert_eq!(evm.state().is_account_warm(&address), activated);
                evm.state_mut().commit_transaction();
                let accounts = &evm.state().bal_builder().unwrap().accounts;
                assert_eq!(accounts.contains_key(&address), activated);
                assert!(!accounts.contains_key(&delegate));
            }
        }
    }

    #[test]
    fn invalid_signatures_do_not_access_state() {
        let (address, valid_input) = signed_input();
        let mut invalid_v = valid_input;
        invalid_v[32] = 1;
        let mut invalid_signature = [0; 128];
        invalid_signature[63] = 27;
        for spec in [SpecId::AMSTERDAM, SpecId::BOGOTA] {
            for input in [invalid_v, invalid_signature] {
                let mut evm = recovery_evm(spec, address, None);
                let base = if spec == SpecId::BOGOTA { 2_800 } else { 3_000 };
                let mut gas = GasTracker::new(base);
                assert!(recover(&mut evm, &input, &mut gas).unwrap().bytes().is_empty());
                assert_eq!(gas.spent(), base);
                assert!(evm.state().bal_builder().unwrap().accounts.is_empty());
                assert!(!evm.state().is_account_warm(&address));
            }
        }
    }

    #[test]
    fn recovery_gas_is_paid_before_accessing_state() {
        let (address, input) = signed_input();
        for warm in [false, true] {
            let required = if warm { 3_000 } else { 5_900 };
            for limit in [2_799, 2_800, 2_999, 3_000, 5_899, 5_900] {
                let mut evm = recovery_evm(SpecId::BOGOTA, address, None);
                if warm {
                    evm.state_mut().prewarm(&address);
                }
                let mut gas = GasTracker::new(limit);
                let result = recover(&mut evm, &input, &mut gas);
                if limit < required {
                    assert!(result.unwrap_err().is_oog());
                    assert!(evm.state().bal_builder().unwrap().accounts.is_empty());
                    assert_eq!(evm.state().is_account_warm(&address), warm);
                } else {
                    assert_eq!(result.unwrap().bytes(), address.into_word().as_slice());
                    assert_eq!(gas.spent(), required);
                    assert!(evm.state().is_account_warm(&address));
                }
            }
        }
    }

    #[test]
    fn rejected_code_keeps_reads_and_reverts_only_runtime_warmth() {
        let (address, input) = signed_input();
        for code in [Bytecode::default(), Bytecode::new_legacy(Bytes::from_static(&[0]))] {
            let mut evm = recovery_evm(SpecId::BOGOTA, address, Some(code.clone()));
            let checkpoint = evm.state().checkpoint();
            for expected_gas in [5_900, 3_000] {
                let mut gas = GasTracker::new(expected_gas);
                let output = recover(&mut evm, &input, &mut gas).unwrap();
                assert_eq!(output.bytes().is_empty(), !code.is_empty());
                assert_eq!(gas.spent(), expected_gas);
            }
            let features = evm.version().features;
            evm.state_mut().rollback(checkpoint, features);
            assert!(!evm.state().is_account_warm(&address));
            evm.state_mut().commit_transaction();
            let account = &evm.state().bal_builder().unwrap().accounts[&address];
            assert!(account.account_info.nonce.is_empty());
            assert!(account.account_info.balance.is_empty());
            assert!(account.account_info.code.is_empty());
            assert!(account.storage.storage.is_empty());
        }
    }

    #[test]
    fn recovery_observes_retired_delegation_and_its_rollback() {
        let (address, input) = signed_input();
        let source = Address::with_last_byte(0x33);
        let mut evm = recovery_evm(SpecId::BOGOTA, address, Some(Bytecode::new_eip7702(source)));
        evm.overlay_db_mut().insert_account_info(
            &source,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0]))),
        );
        let mut gas = GasTracker::new(5_900);
        assert_eq!(
            recover(&mut evm, &input, &mut gas).unwrap().bytes(),
            address.into_word().as_slice()
        );
        let checkpoint = evm.state().checkpoint();
        assert!(evm.set_self_delegate(&address, &source).unwrap());
        evm.state_mut().commit_pending_codes().unwrap();
        let mut gas = GasTracker::new(3_000);
        assert!(recover(&mut evm, &input, &mut gas).unwrap().bytes().is_empty());
        let features = evm.version().features;
        evm.state_mut().rollback(checkpoint, features);
        let mut gas = GasTracker::new(3_000);
        assert_eq!(
            recover(&mut evm, &input, &mut gas).unwrap().bytes(),
            address.into_word().as_slice()
        );
    }
    #[derive(Default)]
    struct RecoveryObserver {
        reads: alloc::vec::Vec<(Address, B256, bool)>,
    }

    impl crate::Inspector<crate::BaseEvmTypes> for RecoveryObserver {
        fn ecrecover(&mut self, address: Address, digest: B256, permitted: bool) {
            self.reads.push((address, digest, permitted));
        }
    }

    #[test]
    fn signer_reads_are_reported_only_after_payment_and_survive_rollback() {
        let (address, input) = signed_input();
        for has_code in [false, true] {
            for budget in [5_899, 5_900] {
                let code = has_code.then(|| Bytecode::new_legacy(Bytes::from_static(&[0])));
                let mut evm = recovery_evm(SpecId::BOGOTA, address, code);
                evm.set_inspector(RecoveryObserver::default());
                let checkpoint = evm.state().checkpoint();
                let result = recover(&mut evm, &input, &mut GasTracker::new(budget));
                assert_eq!(result.is_ok(), budget == 5_900);
                let features = evm.version().features;
                evm.state_mut().rollback(checkpoint, features);
                let observer = evm.clear_inspector_as::<RecoveryObserver>().unwrap();
                let expected = if budget == 5_900 {
                    alloc::vec![(address, B256::from_slice(&input[..32]), !has_code)]
                } else {
                    alloc::vec![]
                };
                assert_eq!(observer.reads, expected);
            }
        }
    }

    #[test]
    fn vouches_bind_the_full_signature_and_follow_transaction_scope() {
        let (address, input) = signed_input();
        let slot = U256::from_be_bytes(keccak256(input).0);
        let mut alternate = input;
        alternate[63] = 55 - input[63];
        let s = alloy_eips::eip8141::SECP256K1N - U256::from_be_slice(&input[96..]);
        alternate[96..].copy_from_slice(&s.to_be_bytes::<32>());

        for code in [
            Bytecode::new_legacy(Bytes::from_static(&[0])),
            Bytecode::new_eip7851(Address::with_last_byte(0x42)),
        ] {
            let mut evm = recovery_evm(SpecId::BOGOTA, address, Some(code));
            evm.set_inspector(RecoveryObserver::default());
            evm.state_mut().set_vouch(&Address::ZERO, &slot, true);
            evm.state_mut().tstore(&address, &slot, &U256::ONE);
            assert!(
                recover(&mut evm, &input, &mut GasTracker::new(5_900)).unwrap().bytes().is_empty()
            );

            let checkpoint = evm.state().checkpoint();
            let mut bytecode = vec![op::PUSH1, 1, op::PUSH32];
            bytecode.extend_from_slice(&slot.to_be_bytes::<32>());
            bytecode.extend_from_slice(&[op::VOUCH, op::STOP]);
            let result = evm
                .execute_message(&mut MessageExt {
                    destination: address,
                    call_target: address,
                    code_address: address,
                    code: Bytecode::new_legacy(bytecode.into()),
                    gas_limit: 106,
                    ..MessageExt::default()
                })
                .unwrap();
            assert_eq!(result.stop, InstrStop::Stop);
            assert_eq!(result.gas.spent(), 106);
            assert!(recover(&mut evm, &input, &mut GasTracker::new(2_999)).unwrap_err().is_oog());
            let mut gas = GasTracker::new(3_000);
            assert_eq!(
                recover(&mut evm, &input, &mut gas).unwrap().bytes(),
                address.into_word().as_slice()
            );
            assert_eq!(gas.spent(), 3_000);
            assert!(
                recover(&mut evm, &alternate, &mut GasTracker::new(3_000))
                    .unwrap()
                    .bytes()
                    .is_empty()
            );
            let features = evm.version().features;
            evm.state_mut().rollback(checkpoint, features);
            assert!(
                recover(&mut evm, &input, &mut GasTracker::new(3_000)).unwrap().bytes().is_empty()
            );

            evm.state_mut().set_vouch(&address, &slot, true);
            evm.state_mut().clear_transient_storage();
            assert_eq!(
                recover(&mut evm, &input, &mut GasTracker::new(3_000)).unwrap().bytes(),
                address.into_word().as_slice()
            );
            let observer = evm.clear_inspector_as::<RecoveryObserver>().unwrap();
            assert_eq!(observer.reads, vec![(address, B256::from_slice(&input[..32]), false); 5]);
            evm.state_mut().commit_transaction();
            let account = &evm.state().bal_builder().unwrap().accounts[&address];
            assert!(account.storage.storage.is_empty());
            evm.state_mut().clear_transaction_state();
            assert!(!evm.state().is_vouched(&address, &slot));
        }
    }
}
