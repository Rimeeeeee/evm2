//! Frame transaction execution must use compiled code with the same gas and rollback semantics.

use super::*;
use crate::runtime::{ArtifactStore, RuntimeArtifactStore, RuntimeConfig, RuntimeTuning};
use alloy_consensus::{TxEip8141, TxLegacy, transaction::Recovered};
use alloy_eips::eip8141::{Frame, FrameLimits, FrameMode, FrameStatus};
use alloy_primitives::{Address, Bytes, TxKind, U256};
use evm2::{
    BaseEvmTypes, Evm, Precompiles, SpecId, TxResultWithState,
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{AccountInfo, InMemoryDB},
    interpreter::op,
    registry::{FrameTransactionError, HandlerError},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn run(backend: Option<&JitBackend>, state: u64, revert: bool, opcode: u8) -> TxResultWithState {
    let sender = Address::with_last_byte(0xa0);
    let body = Address::with_last_byte(0xb0);
    let observer = Address::with_last_byte(0xc0);
    let validation = [0x60, 3, 0x5f, 0x5f, 0xaa];
    let mut body_code = vec![
        0x5f, 0xb0, 0x50, // TXPARAM type
        0x60, 1, 0x60, 2, 0xb3, 0x50, // FRAMEPARAM execution budget
        0x60, 11, 0xb0, 0x50, // TXPARAM state gas left
        0x5f, 0x5f, 0x5f, 0xb4, 0x50, // HASCLAIM absent claim
        0x60, 2, 0x5f, 0xb1, 0x50, // FRAMEDATALOAD
        0x60, 2, 0x60, 32, 0x5f, 0x5f, 0xb2, // FRAMEDATACOPY
        0x5f, 0x35, 0x5f, 0x55, // Ordinary SSTORE, with isolated state gas
    ];
    // Write the length-prefixed claim at memory offset 64.
    body_code.extend_from_slice(&[op::PUSH2, 32, 32, op::PUSH1, 34, op::MSTORE]);
    for offset in [66, 98] {
        body_code.push(op::PUSH32);
        body_code.extend_from_slice(&[1; 32]);
        body_code.extend_from_slice(&[op::PUSH1, offset, op::MSTORE]);
    }
    body_code.extend_from_slice(&[
        op::PUSH1,
        66,
        op::PUSH1,
        64,
        op::PUSH1,
        0xd0,
        op::HASCLAIM,
        op::PUSH1,
        35,
        op::MSTORE8,
        op::PUSH1,
        36,
        op::PUSH0,
        op::LOG0,
        op::STOP,
    ]);
    let mut observer_code = vec![opcode];
    observer_code.extend_from_slice(if revert {
        &[op::PUSH0, op::PUSH0, op::REVERT]
    } else {
        &[
            op::PUSH1,
            2,
            op::PUSH1,
            32,
            op::PUSH0,
            op::PUSH0,
            op::FRAMEDATACOPY,
            op::PUSH1,
            32,
            op::PUSH0,
            op::RETURN,
        ]
    });
    let mut database = InMemoryDB::default();
    for (address, code) in [
        (sender, validation.as_slice()),
        (body, body_code.as_slice()),
        (observer, observer_code.as_slice()),
        (
            Address::with_last_byte(0xd0),
            &[
                op::PUSH1,
                op::ADDRESS,
                op::POP,
                op::PUSH0,
                op::PUSH0,
                op::KECCAK256,
                op::POP,
                op::STOP,
            ][..],
        ),
    ] {
        database.insert_account_info(
            &address,
            AccountInfo::default()
                .with_balance(U256::from(1_000_000_000))
                .with_code(Bytecode::new_legacy(Bytes::copy_from_slice(code))),
        );
    }
    let mut frames: Vec<_> = [
        (FrameMode::Verify, sender, 3),
        (FrameMode::Sender, body, 0),
        (FrameMode::Sender, observer, 0),
    ]
    .into_iter()
    .map(|(mode, target, flags)| Frame {
        mode,
        target: target.into(),
        flags,
        limits: FrameLimits { execution: 100_000, state },
        data: U256::from(42).to_be_bytes::<32>().to_vec().into(),
        ..Default::default()
    })
    .collect();
    // The pure verifier and subsequent HASCLAIM both run in compiled code.
    frames.insert(
        0,
        Frame {
            mode: FrameMode::Proof,
            target: Address::with_last_byte(0xd0).into(),
            limits: FrameLimits { execution: 4000, state: 0 },
            data: [&[32, 32][..], &[1; 64], b"abcd"].concat().into(),
            ..Default::default()
        },
    );
    let tx =
        TxEip8141 { sender, chain_id: 1, frames, nonce_keys: Some(vec![]), ..Default::default() };
    let mut evm = Evm::<BaseEvmTypes>::new(
        SpecId::BOGOTA,
        BlockEnvExt::default(),
        ethereum_tx_registry(SpecId::BOGOTA),
        database,
        Precompiles::base(SpecId::BOGOTA),
    );
    if let Some(backend) = backend {
        evm.set_interpreter_runner(JitInterpreterRunner::new(backend.clone()));
    }
    evm.transact(&Recovered::new_unchecked(TxEnvelope::Eip8141(tx), Address::ZERO))
        .unwrap()
        .detach()
}

#[test]
fn native_frames_match_interpreter_with_jit_aot_and_reloaded_artifacts() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    for aot in [false, true] {
        let store = Arc::new(RuntimeArtifactStore::new().unwrap()) as Arc<dyn ArtifactStore>;
        let config = RuntimeConfig {
            enabled: true,
            blocking: true,
            aot,
            single_error: false,
            store: aot.then_some(store),
            tuning: RuntimeTuning {
                jit_hot_threshold: 0,
                jit_worker_count: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut backend = JitBackend::new(config.clone()).unwrap();
        for reload in [false, true] {
            if reload && aot {
                backend = JitBackend::new(config.clone()).unwrap();
            }
            for state in [0, 300_000] {
                for revert in [false, true] {
                    let interpreted = run(None, state, revert, op::JUMPDEST);
                    let before = backend.stats().lookup_hits;
                    let compiled = run(Some(&backend), state, revert, op::JUMPDEST);
                    if state != 0 && !revert {
                        assert!(interpreted.result.status);
                        let expected = U256::from(42).to_be_bytes::<32>().to_vec();
                        assert_eq!(
                            interpreted.result.frame.as_ref().unwrap().receipts[2].logs[0]
                                .data
                                .data[35],
                            1
                        );
                        assert_eq!(
                            interpreted.result.frame.as_ref().unwrap().outputs.last().unwrap(),
                            &Bytes::from(expected)
                        );
                    }
                    assert_eq!(
                        compiled.result, interpreted.result,
                        "aot={aot}, reload={reload}, state={state}, revert={revert}"
                    );
                    assert_eq!(compiled.pending_state, interpreted.pending_state);
                    let stats = backend.stats();
                    assert!(
                        stats.lookup_hits >= before + 4,
                        "every root must actually execute compiled code: aot={aot}, \
                         reload={reload}, state={state}, revert={revert}, \
                         previous_hits={before}, stats={stats:?}"
                    );
                    assert_eq!(stats.compilations_failed, 0);
                }
            }
            let interpreted = run(None, 300_000, false, 0xb6);
            let compiled = run(Some(&backend), 300_000, false, 0xb6);
            assert!(interpreted.result.status);
            assert_eq!(
                interpreted.result.frame.as_ref().unwrap().receipts.last().unwrap().status,
                FrameStatus::Failure
            );
            assert_eq!(compiled.result, interpreted.result);
            assert_eq!(compiled.pending_state, interpreted.pending_state);
            assert_eq!(backend.stats().compilations_failed, 0);
        }
    }
}

#[test]
fn repeated_frames_reuse_compilations_and_release_cleared_programs() {
    for aot in [false, true] {
        let store = Arc::new(RuntimeArtifactStore::new().unwrap()) as Arc<dyn ArtifactStore>;
        let backend = JitBackend::new(RuntimeConfig {
            enabled: true,
            blocking: true,
            aot,
            single_error: false,
            store: aot.then(|| store.clone()),
            tuning: RuntimeTuning { jit_worker_count: 1, ..Default::default() },
            ..Default::default()
        })
        .unwrap();
        // These two transactions contain five unique bytecodes: proof, validation, body and the two
        // observer endings. Fresh EVM instances and reverted state must not create new keys.
        for revert in [false, true] {
            let _ = run(Some(&backend), 300_000, revert, op::JUMPDEST);
        }
        let warm = backend.stats();
        assert_eq!(warm.resident_entries, 5);
        assert_eq!(warm.compilations_succeeded, 5);
        assert_eq!(warm.compilations_failed, 0);
        for repeat in 0..32 {
            let _ = run(
                Some(&backend),
                if repeat % 2 == 0 { 0 } else { 300_000 },
                repeat % 3 == 0,
                op::JUMPDEST,
            );
            let stats = backend.stats();
            assert_eq!(stats.lookup_hits, warm.lookup_hits + (repeat + 1) * 4);
            assert_eq!(stats.resident_entries, warm.resident_entries);
            assert_eq!(stats.compilations_dispatched, warm.compilations_dispatched);
            assert_eq!(stats.compilations_failed, 0);
            assert_eq!(stats.pending_jobs, 0);
        }

        let program = backend
            .get_compiled(alloy_primitives::keccak256([0x60, 3, 0x5f, 0x5f, 0xaa]), SpecId::BOGOTA)
            .unwrap();
        let program_lifetime = Arc::downgrade(&program);
        drop(program);
        backend.clear_all();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if backend.stats().resident_entries == 0
                && program_lifetime.upgrade().is_none()
                && store.load_all().unwrap().is_empty()
            {
                break;
            }
            assert!(Instant::now() < deadline, "frame programs retained after clearing aot={aot}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn run_self_delegation(backend: Option<&JitBackend>, revert: bool) -> TxResultWithState {
    let sender = Address::with_last_byte(0xa0);
    let body = Address::with_last_byte(0xb0);
    let source = Address::with_last_byte(0xc0);
    let beneficiary = Address::with_last_byte(0xd0);
    let caller = Address::with_last_byte(0xe0);
    let mut code = vec![op::PUSH20];
    code.extend_from_slice(source.as_slice());
    code.extend_from_slice(&[op::SETSELFDELEGATE, op::POP, op::INVALID]);
    let mut outer = vec![op::PUSH0; 5];
    outer.push(op::PUSH20);
    outer.extend_from_slice(body.as_slice());
    outer.extend_from_slice(&[op::GAS, op::CALL, op::POP]);
    if revert {
        outer.extend_from_slice(&[op::PUSH0, op::PUSH0, op::REVERT]);
    } else {
        outer.push(op::PUSH20);
        outer.extend_from_slice(beneficiary.as_slice());
        outer.push(op::SELFDESTRUCT);
    }
    let mut database = InMemoryDB::default();
    for (address, balance, code) in [
        (sender, 1_000_000_000, Bytecode::default()),
        (body, 7, Bytecode::new_eip7702(source)),
        (source, 0, Bytecode::new_legacy(code.into())),
        (caller, 7, Bytecode::new_legacy(outer.into())),
    ] {
        database.insert_account_info(
            &address,
            AccountInfo::default().with_balance(U256::from(balance)).with_code(code),
        );
    }
    let mut evm = Evm::<BaseEvmTypes>::new(
        SpecId::BOGOTA,
        BlockEnvExt::default(),
        ethereum_tx_registry(SpecId::BOGOTA),
        database,
        Precompiles::base(SpecId::BOGOTA),
    );
    if let Some(backend) = backend {
        evm.set_interpreter_runner(JitInterpreterRunner::new(backend.clone()));
    }
    let tx = TxLegacy { gas_limit: 1_000_000, to: TxKind::Call(caller), ..Default::default() };
    evm.transact(&Recovered::new_unchecked(TxEnvelope::Legacy(tx), sender)).unwrap().detach()
}

#[test]
fn self_delegation_and_selfdestruct_match_interpreter_jit_aot_and_reloaded_artifacts() {
    for aot in [false, true] {
        let store = Arc::new(RuntimeArtifactStore::new().unwrap()) as Arc<dyn ArtifactStore>;
        let config = RuntimeConfig {
            enabled: true,
            blocking: true,
            aot,
            store: aot.then_some(store),
            tuning: RuntimeTuning {
                jit_hot_threshold: 0,
                jit_worker_count: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut backend = JitBackend::new(config.clone()).unwrap();
        for reload in [false, true] {
            if reload && aot {
                backend = JitBackend::new(config.clone()).unwrap();
            }
            for revert in [false, true] {
                let interpreted = run_self_delegation(None, revert);
                let before = backend.stats().lookup_hits;
                let compiled = run_self_delegation(Some(&backend), revert);
                assert_eq!(interpreted.result.status, !revert);
                assert_eq!(compiled.result, interpreted.result);
                assert_eq!(compiled.pending_state, interpreted.pending_state);
                assert!(backend.stats().lookup_hits > before);
                assert_eq!(backend.stats().compilations_failed, 0);
            }
        }
    }
}

#[test]
fn compiled_proofs_preserve_pure_context_checks_and_unreachable_code() {
    let backend = super::tests::blocking_backend();
    let sender = Address::with_last_byte(0xa0);
    let verifier = Address::with_last_byte(0xd0);
    let mut cases = vec![
        (vec![op::PUSH1, op::ADDRESS, op::POP, op::STOP], true),
        (vec![op::ADDRESS, op::POP, op::STOP], false),
        (vec![op::STOP, op::ADDRESS], true),
    ];
    for (target, valid) in [(2, true), (1, false), (0xc0, false)] {
        cases.push((
            vec![
                op::PUSH0,
                op::PUSH0,
                op::PUSH0,
                op::PUSH0,
                op::PUSH1,
                target,
                op::PUSH2,
                0x03,
                0xe8,
                op::STATICCALL,
                op::POP,
                op::STOP,
            ],
            valid,
        ));
    }
    for (code, valid) in cases {
        let execute = |compiled| {
            let mut database = InMemoryDB::default();
            for (address, code) in [
                (sender, &[op::PUSH1, 3, op::PUSH0, op::PUSH0, op::APPROVE][..]),
                (verifier, code.as_slice()),
            ] {
                database.insert_account_info(
                    &address,
                    AccountInfo::default()
                        .with_balance(U256::from(1_000_000))
                        .with_code(Bytecode::new_legacy(Bytes::copy_from_slice(code))),
                );
            }
            let mut evm = Evm::<BaseEvmTypes>::new(
                SpecId::BOGOTA,
                BlockEnvExt::default(),
                ethereum_tx_registry(SpecId::BOGOTA),
                database,
                Precompiles::base(SpecId::BOGOTA),
            );
            if compiled {
                evm.set_interpreter_runner(JitInterpreterRunner::new(backend.clone()));
            }
            let tx = TxEip8141 {
                sender,
                chain_id: 1,
                frames: vec![
                    Frame {
                        mode: FrameMode::Proof,
                        target: verifier.into(),
                        data: Bytes::from([&[32, 32][..], &[1; 64]].concat()),
                        limits: FrameLimits { execution: 10_000, state: 0 },
                        ..Default::default()
                    },
                    Frame {
                        mode: FrameMode::Verify,
                        flags: 3,
                        limits: FrameLimits { execution: 10_000, state: 0 },
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            evm.transact(&Recovered::new_unchecked(TxEnvelope::Eip8141(tx), sender))
                .map(|result| result.detach())
        };
        let interpreted = execute(false);
        let before = backend.stats().lookup_hits;
        let compiled = execute(true);
        if code.contains(&op::STATICCALL) {
            assert!(
                backend.stats().lookup_hits > before,
                "STATICCALL proof must run compiled: {code:?}"
            );
        }
        if valid {
            let interpreted = interpreted.unwrap();
            let compiled = compiled.unwrap();
            assert_eq!(compiled.result, interpreted.result, "{code:?}");
            assert_eq!(compiled.pending_state, interpreted.pending_state, "{code:?}");
        } else {
            let expected =
                HandlerError::InvalidFrameTransaction(FrameTransactionError::ProofFrameFailed);
            assert_eq!(interpreted.unwrap_err(), expected, "{code:?}");
            assert_eq!(compiled.unwrap_err(), expected, "{code:?}");
        }
    }
}
