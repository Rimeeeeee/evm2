//! PROOF-frame verification, purity, isolation, and introspection regressions.

mod common;

use alloy_consensus::{TxLegacy, transaction::Recovered};
use alloy_eips::eip8141::{
    Frame, FrameLimits, FrameMode, LEANSPHINCS_VERIFIER, SECP256K1_VERIFIER,
};
use alloy_primitives::{Address, B256, TxKind, U256, address, keccak256};
use common::{APPROVE_BOTH, BODY, SENDER, frame, payload, recovered};
use evm2::{
    Precompiles, SpecId,
    bytecode::Bytecode,
    ethereum::TxEnvelope,
    evm::AccountInfo,
    interpreter::{GasTracker, Host, InstrStop, Message, MessageKind, op},
    precompiles::frame_verifiers,
    registry::{FrameTransactionError, HandlerError},
};

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const VERIFIER: Address = Address::with_last_byte(0xc1);

fn proof(target: Address, msg: B256, witness: &[u8], gas: u64) -> Frame {
    let mut data = B256::repeat_byte(1).to_vec();
    data.extend_from_slice(msg.as_slice());
    data.extend_from_slice(witness);
    Frame {
        mode: FrameMode::Proof,
        target: target.into(),
        data: data.into(),
        limits: FrameLimits { execution: gas, state: 0 },
        ..Default::default()
    }
}

#[test]
fn protocol_verifiers_are_never_registered_as_precompiles() {
    for spec in
        [SpecId::OSAKA, SpecId::AMSTERDAM, SpecId::BOGOTA, SpecId::AMSTERDAM, SpecId::BOGOTA]
    {
        let precompiles = Precompiles::<evm2::BaseEvmTypes>::base(spec);
        for address in [SECP256K1_VERIFIER, LEANSPHINCS_VERIFIER] {
            assert!(!precompiles.as_map().contains(&address));
        }
    }
}

#[test]
fn malformed_verifier_inputs_fail_and_consume_every_forwarded_gas_unit() {
    for (run, cost, len) in [
        (frame_verifiers::secp256k1 as fn(&[u8], &mut GasTracker) -> _, 3000, 129),
        (frame_verifiers::leansphincs, 21200, 5746),
    ] {
        for length in [0, 63, len - 1, len, len + 1] {
            let mut gas = GasTracker::new_isolated(cost + 100, 0);
            assert!(run(&vec![0; length], &mut gas).is_err());
            assert_eq!(gas.remaining(), 0);
        }
        let mut gas = GasTracker::new_isolated(cost - 1, 0);
        assert!(run(&vec![0; len], &mut gas).is_err());
        assert_eq!(gas.remaining(), 0);
    }
}

#[test]
fn leansphincs_claim_mapping_and_mutations_use_the_exact_verifier_abi() {
    let mut input = leansphincs_input(B256::repeat_byte(3));
    assert_eq!(input.len(), 5746);
    let mut gas = GasTracker::new_isolated(frame_verifiers::LEANSPHINCS_GAS + 1, 0);
    let output = frame_verifiers::leansphincs(&input, &mut gas).unwrap();
    assert_eq!(output.into_bytes().as_ref(), U256::ONE.to_be_bytes::<32>());
    assert_eq!(gas.remaining(), 1);
    for offset in [0, 31, 32, 63, 64, 99, 100, 1000, 5745] {
        input[offset] ^= 1;
        let mut gas = GasTracker::new_isolated(frame_verifiers::LEANSPHINCS_GAS + 100, 0);
        assert!(frame_verifiers::leansphincs(&input, &mut gas).is_err());
        assert_eq!(gas.remaining(), 0);
        input[offset] ^= 1;
    }
    let mut wrong_padding = input.clone();
    let signature = lean_sphincs::sign(&[11; lean_sphincs::SECRET_KEY_LEN], &[3; 36]);
    wrong_padding[100..].copy_from_slice(&signature.to_bytes());
    let mut gas = GasTracker::new_isolated(frame_verifiers::LEANSPHINCS_GAS, 0);
    assert!(frame_verifiers::leansphincs(&wrong_padding, &mut gas).is_err());
    assert_eq!(gas.remaining(), 0);
    input[64] ^= 1;
    let key = keccak256(&input[64..100]);
    input[..32].copy_from_slice(key.as_slice());
    let mut gas = GasTracker::new_isolated(frame_verifiers::LEANSPHINCS_GAS, 0);
    assert!(frame_verifiers::leansphincs(&input, &mut gas).is_err());
    assert_eq!(gas.remaining(), 0);
}

#[test]
fn contract_verification_is_charged_in_full_and_does_not_warm_the_body_target() {
    for target in [VERIFIER, address!("00000000000000000000000000000000000081a2")] {
        for accepts in [false, true] {
            let code = if accepts { &[0x00][..] } else { &[0x5f, 0x5f, 0xfd][..] };
            let db = common::database([(SENDER, APPROVE_BOTH), (target, code)]);
            let mut evm = common::evm(db);
            let tx = payload(vec![
                proof(target, B256::ZERO, &[], 4000),
                frame(FrameMode::Verify, SENDER),
                frame(FrameMode::Sender, target),
            ]);
            let result = evm.transact(&recovered(tx));
            if accepts {
                let receipts = result.unwrap().discard().frame.unwrap().receipts;
                assert_eq!(receipts[0].gas_used.execution, 4000);
                assert_eq!(receipts[0].gas_used.state, 0);
                assert_eq!(receipts[2].gas_used.execution, 3000);
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed)
                );
            }
        }
    }
}

#[test]
fn pure_verifiers_reject_context_state_calls_and_unknown_extensions() {
    for opcode in [
        0x30, 0x31, 0x32, 0x33, 0x3a, 0x3b, 0x3c, 0x3f, 0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46,
        0x47, 0x48, 0x49, 0x4a, 0x4b, 0x54, 0x5c, 0xaa, 0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xf1, 0xf2,
        0xf4,
    ] {
        // Supply operands so a missing purity guard cannot pass this test via stack underflow.
        let mut code = vec![0x5f; 7];
        code.extend_from_slice(&[opcode, 0x00]);
        let db = common::database([(SENDER, APPROVE_BOTH), (VERIFIER, code.as_slice())]);
        let mut evm = common::evm(db);
        let tx = payload(vec![
            proof(VERIFIER, B256::ZERO, &[], 10000),
            frame(FrameMode::Verify, SENDER),
        ]);
        assert_eq!(
            evm.transact(&recovered(tx)).unwrap_err(),
            HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed),
            "opcode {opcode:#x}"
        );
    }
}

#[test]
fn zero_message_is_resolved_for_the_verifier_without_mutating_the_encoded_claim() {
    for message in [B256::ZERO, B256::repeat_byte(3)] {
        // Return failure unless CALLDATALOAD(32) is nonzero.
        let code = [0x60, 32, 0x35, 0x15, 0x60, 8, 0x57, 0x00, 0x5b, 0x5f, 0x5f, 0xfd];
        let db = common::database([(SENDER, APPROVE_BOTH), (VERIFIER, code.as_slice())]);
        let mut evm = common::evm(db);
        let tx =
            payload(vec![proof(VERIFIER, message, &[], 10000), frame(FrameMode::Verify, SENDER)]);
        let encoded = tx.frames[0].data.clone();
        assert!(evm.transact(&recovered(tx.clone())).is_ok());
        assert_eq!(tx.frames[0].data, encoded);
    }
}

#[test]
fn proof_data_is_hidden_even_for_zero_length_copy() {
    // FRAMEDATACOPY(0,0,0,0), then approve payment and execution.
    let read = [0x5f, 0x5f, 0x5f, 0x5f, 0xb2, 0x60, 3, 0x5f, 0x5f, 0xaa];
    let db = common::database([(SENDER, read.as_slice()), (VERIFIER, &[0x00][..])]);
    let mut evm = common::evm(db);
    let tx =
        payload(vec![proof(VERIFIER, B256::ZERO, &[], 4000), frame(FrameMode::Verify, SENDER)]);
    assert_eq!(
        evm.transact(&recovered(tx)).unwrap_err(),
        HandlerError::InvalidFrameTransaction(FrameTransactionError::VerifyFrameFailed)
    );
}

#[test]
fn proof_runner_requires_statically_pure_code() {
    // VERIFY always visits the runner. Only PUSH hides ADDRESS from the proof purity scan.
    for (code, expected_calls) in [
        (&[op::STOP][..], 2),
        (&[op::STOP, op::ADDRESS][..], 1),
        (&[op::STOP, op::PUSH1, op::ADDRESS][..], 2),
        (&[op::STOP, op::DUPN, op::ADDRESS][..], 1),
        (&[op::STOP, op::SWAPN, op::ADDRESS][..], 1),
        (&[op::STOP, op::EXCHANGE, op::ADDRESS][..], 1),
    ] {
        let db = common::database([(SENDER, APPROVE_BOTH), (VERIFIER, code)]);
        let mut evm = common::evm(db);
        let calls = Arc::new(AtomicUsize::new(0));
        evm.set_interpreter_runner(common::CountingRunner(calls.clone()));
        let tx =
            payload(vec![proof(VERIFIER, B256::ZERO, &[], 4000), frame(FrameMode::Verify, SENDER)]);
        assert!(evm.transact(&recovered(tx)).is_ok());
        assert_eq!(calls.load(Ordering::Relaxed), expected_calls, "verifier {code:x?}");
    }
}

#[test]
fn pure_staticcall_only_accepts_active_pure_precompiles() {
    for (target, valid) in [(2, true), (1, false), (0xc2, false)] {
        // STATICCALL(gas, target, 0, 0, 0, 0), discard success, STOP.
        let code = [0x5f, 0x5f, 0x5f, 0x5f, 0x60, target, 0x61, 0x03, 0xe8, 0xfa, 0x50, 0x00];
        let db = common::database([(SENDER, APPROVE_BOTH), (VERIFIER, code.as_slice())]);
        let mut evm = common::evm(db);
        let tx = payload(vec![
            proof(VERIFIER, B256::ZERO, &[], 10000),
            frame(FrameMode::Verify, SENDER),
        ]);
        assert_eq!(evm.transact(&recovered(tx)).is_ok(), valid, "target {target:#x}");
    }
}

#[test]
fn proof_verifiers_reject_empty_code_delegation_and_stateful_ecrecover() {
    for code in [vec![], [vec![0xef, 0x01, 0x00], vec![0; 20]].concat()] {
        let db = common::database([(SENDER, APPROVE_BOTH), (VERIFIER, code.as_slice())]);
        let mut evm = common::evm(db);
        let tx = payload(vec![
            proof(VERIFIER, B256::ZERO, &[], 10000),
            frame(FrameMode::Verify, SENDER),
        ]);
        assert_eq!(
            evm.transact(&recovered(tx)).unwrap_err(),
            HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed)
        );
    }
    for target in [1, 2, 4] {
        let db = common::database([(SENDER, APPROVE_BOTH)]);
        let mut evm = common::evm(db);
        let tx = payload(vec![
            proof(Address::with_last_byte(target), B256::ZERO, &[], 10000),
            frame(FrameMode::Verify, SENDER),
        ]);
        assert_eq!(
            evm.transact(&recovered(tx)).unwrap_err(),
            HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed)
        );
    }
}

#[test]
fn native_prefix_precheck_preserves_full_budget_charging_and_execution_results() {
    for implicit_message in [false, true] {
        let message = if implicit_message { B256::ZERO } else { B256::repeat_byte(3) };
        let input = leansphincs_input(message);
        let budget = frame_verifiers::LEANSPHINCS_GAS + 1000;
        let claim = Frame {
            mode: FrameMode::Proof,
            target: LEANSPHINCS_VERIFIER.into(),
            data: input.into(),
            limits: FrameLimits { execution: budget, state: 0 },
            ..Default::default()
        };
        let db = common::database([(SENDER, APPROVE_BOTH)]);
        let mut evm = common::evm(db);
        let mut tx = payload(vec![claim, frame(FrameMode::Verify, SENDER)]);
        if implicit_message {
            let signature_hash = tx.signature_hash();
            let mut input = leansphincs_input(signature_hash);
            input[32..64].fill(0);
            tx.frames[0].data = input.into();
            assert_eq!(tx.signature_hash(), signature_hash);
        }
        let tx = recovered(tx);
        let prefix = evm.validate_frame_prefix(&tx, 2).unwrap();
        let result = evm.transact(&tx).unwrap().discard();
        let receipts = result.frame.unwrap().receipts;
        assert_eq!(receipts[0].gas_used.execution, budget);
        assert_eq!(
            prefix.execution_gas,
            receipts.iter().map(|receipt| receipt.gas_used.execution).sum::<u64>()
        );

        let mut precompiles = Precompiles::base(SpecId::BOGOTA);
        let identity = precompiles.as_map().get(&Address::with_last_byte(4)).unwrap();
        precompiles.as_map_mut().insert(identity.with_address(LEANSPHINCS_VERIFIER));
        evm.set_precompiles(precompiles);
        let expected =
            HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed);
        assert_eq!(evm.validate_frame_prefix(&tx, 2).unwrap_err(), expected);
        assert_eq!(evm.transact(&tx).unwrap_err(), expected);
    }
}

fn leansphincs_input(message: B256) -> Vec<u8> {
    let seed = [11; lean_sphincs::SECRET_KEY_LEN];
    let pk = lean_sphincs::key_gen(&seed).to_bytes();
    let mut padded_message = [0; lean_sphincs::MESSAGE_LEN];
    padded_message[..32].copy_from_slice(message.as_slice());
    let signature = lean_sphincs::sign(&seed, &padded_message).to_bytes();
    [keccak256(pk).as_slice(), message.as_slice(), &pk, &signature].concat()
}

#[test]
fn protocol_verifiers_and_ordinary_addresses_resolve_calls() {
    let delegator = Address::with_last_byte(0xd2);
    for target in [
        SECP256K1_VERIFIER,
        LEANSPHINCS_VERIFIER,
        address!("00000000000000000000000000000000000081a2"),
    ] {
        let native = target != address!("00000000000000000000000000000000000081a2");
        let code =
            if native { &[0xfe][..] } else { &[0x60, 42, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3][..] };
        let db = common::database([(SENDER, &[][..]), (target, code)]);
        let mut evm = common::evm(db);
        // Reserving an address for claims does not erase its raw state code from introspection.
        assert_eq!(
            evm.load_account(&target, true, false).unwrap().code.original_byte_slice(),
            code
        );
        for kind in [
            MessageKind::Call,
            MessageKind::CallCode,
            MessageKind::DelegateCall,
            MessageKind::StaticCall,
        ] {
            let balance = evm.state_mut().account(&SENDER).unwrap().balance();
            let target_balance = evm.state_mut().account(&target).unwrap().balance();
            let mut message = Message::<evm2::BaseEvmTypes> {
                kind,
                call_target: target,
                destination: if matches!(kind, MessageKind::CallCode | MessageKind::DelegateCall) {
                    SENDER
                } else {
                    target
                },
                caller: SENDER,
                code: Bytecode::new_legacy(code.to_vec().into()),
                code_address: target,
                gas_limit: 10_000,
                value: if native && kind == MessageKind::Call { U256::ONE } else { U256::ZERO },
                ..Default::default()
            };
            let result = evm.execute_message(&mut message).unwrap();
            assert_eq!(
                result.stop,
                if native { InstrStop::PrecompileError } else { InstrStop::Return }
            );
            if native {
                assert_eq!(result.gas.remaining(), 0);
            } else {
                assert_eq!(result.output.as_ref(), &U256::from(42).to_be_bytes::<32>());
            }
            assert_eq!(evm.state_mut().account(&SENDER).unwrap().balance(), balance);
            assert_eq!(evm.state_mut().account(&target).unwrap().balance(), target_balance);
        }
        let tx = Recovered::new_unchecked(
            TxEnvelope::Legacy(TxLegacy {
                gas_limit: 100_000,
                to: TxKind::Call(target),
                ..Default::default()
            }),
            SENDER,
        );
        assert_eq!(evm.transact(&tx).unwrap().discard().status, !native);
        evm.overlay_db_mut().insert_account_info(
            &delegator,
            AccountInfo::default().with_code(Bytecode::new_eip7702(target)),
        );
        let tx = Recovered::new_unchecked(
            TxEnvelope::Legacy(TxLegacy {
                gas_limit: 100_000,
                to: TxKind::Call(delegator),
                ..Default::default()
            }),
            SENDER,
        );
        assert!(evm.transact(&tx).unwrap().discard().status);
    }
}

#[test]
fn bogota_rejects_removed_extensions() {
    let db = common::database([(SENDER, APPROVE_BOTH)]);
    let mut evm = common::evm(db);
    for (mut tx, error) in [
        (
            payload(vec![proof(VERIFIER, B256::ZERO, &[], 4000), frame(FrameMode::Verify, SENDER)]),
            FrameTransactionError::ReservedFrameFlag,
        ),
        (
            payload(vec![frame(FrameMode::Verify, SENDER)]),
            FrameTransactionError::NoncePayloadMismatch,
        ),
    ] {
        if error == FrameTransactionError::ReservedFrameFlag {
            tx.frames[0].flags = 8;
        }
        if error == FrameTransactionError::NoncePayloadMismatch {
            tx.nonce_keys = Some(vec![U256::ZERO]);
        }
        assert_eq!(
            evm.transact(&recovered(tx)).unwrap_err(),
            HandlerError::InvalidFrameTransaction(error)
        );
    }
    let version = *evm.version();
    let canonical = payload(vec![frame(FrameMode::Verify, SENDER)]);
    let mut keyed = canonical.clone();
    keyed.nonce_keys = Some(vec![U256::ONE]);
    assert_eq!(
        evm2::ethereum::eip8141::FrameGas::calculate(&keyed, &version),
        evm2::ethereum::eip8141::FrameGas::calculate(&canonical, &version)
    );
    assert_eq!(
        evm.transact(&recovered(keyed)).unwrap_err(),
        HandlerError::InvalidFrameTransaction(FrameTransactionError::NoncePayloadMismatch)
    );
    for selector in 12..=15 {
        let mut tx =
            payload(vec![frame(FrameMode::Verify, SENDER), frame(FrameMode::Sender, VERIFIER)]);
        tx.nonce_keys = Some(vec![]);
        evm.overlay_db_mut().insert_account_info(
            &VERIFIER,
            AccountInfo::default()
                .with_code(Bytecode::new_legacy(vec![0x60, selector, 0xb0].into())),
        );
        let result = evm.transact(&recovered(tx)).unwrap().discard();
        assert_eq!(result.frame.unwrap().stops[1], InstrStop::OpcodeNotFound);
    }
}

#[test]
fn indicators_stored_at_protocol_verifiers_are_not_followed() {
    let delegate = Address::with_last_byte(0xd3);
    let origin = Address::with_last_byte(0xe0);
    for target in [SECP256K1_VERIFIER, LEANSPHINCS_VERIFIER] {
        // CALL(50_000, target, 0, 0, 0, 0, 0), POP, STOP.
        let mut caller = vec![0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73];
        caller.extend_from_slice(target.as_slice());
        caller.extend_from_slice(&[0x61, 0xc3, 0x50, 0xf1, 0x50, 0x00]);
        let legacy = |to| {
            Recovered::new_unchecked(
                TxEnvelope::Legacy(TxLegacy {
                    gas_limit: 200_000,
                    to: TxKind::Call(to),
                    ..Default::default()
                }),
                origin,
            )
        };
        let framed = recovered(payload(vec![
            frame(FrameMode::Verify, SENDER),
            frame(FrameMode::Sender, target),
        ]));
        for (tx, status) in [(legacy(target), false), (legacy(BODY), true), (framed, true)] {
            let db = common::database([
                (SENDER, APPROVE_BOTH),
                (origin, &[][..]),
                (BODY, &caller[..]),
                (delegate, &[0x00][..]),
            ]);
            let mut evm = common::evm(db);
            evm.overlay_db_mut().insert_account_info(
                &target,
                AccountInfo::default().with_code(Bytecode::new_eip7702(delegate)),
            );
            evm.state_mut().enable_bal_builder();
            evm.state_mut().reset_bal_index();
            evm.state_mut().bump_bal_index();
            let result = evm.transact(&tx).unwrap().commit();
            assert_eq!(result.status, status);
            // The delegate is neither charged nor accessed, so it stays out of the BAL.
            let bal = evm.state_mut().take_bal_builder().unwrap();
            assert!(!bal.accounts.contains_key(&delegate));
        }
    }
}
