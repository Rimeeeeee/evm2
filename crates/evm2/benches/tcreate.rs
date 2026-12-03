//! Ordinary execution baselines for changes to transient-creation support.

use alloy_consensus::{TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, Bytes, TxKind, U256};
use evm2::{
    BaseEvmTypes, Evm, Precompiles, SpecId,
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{AccountInfo, InMemoryDB},
    interpreter::op,
};
use std::{hint::black_box, time::Instant};

fn measure(name: &str, code: Vec<u8>, iterations: u32) {
    let sender = Address::repeat_byte(0x11);
    let contract = Address::repeat_byte(0x22);
    let target = Address::repeat_byte(0x33);
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &sender,
        AccountInfo::default().with_balance(U256::from(1_000_000_000u64)),
    );
    db.insert_account_info(
        &contract,
        AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from(code))),
    );
    db.insert_account_info(&target, AccountInfo::default().with_nonce(1));
    let spec = SpecId::BOGOTA;
    let mut evm = Evm::<BaseEvmTypes>::new(
        spec,
        BlockEnvExt::default(),
        ethereum_tx_registry(spec),
        db,
        Precompiles::base(spec),
    );
    let tx = Recovered::new_unchecked(
        TxEnvelope::Legacy(TxLegacy {
            gas_limit: 1_000_000,
            to: TxKind::Call(contract),
            ..Default::default()
        }),
        sender,
    );
    for _ in 0..1_000 {
        assert!(black_box(evm.call_tx(&tx).unwrap()).status);
    }
    let mut samples = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..iterations {
            assert!(black_box(evm.call_tx(black_box(&tx)).unwrap()).status);
        }
        samples.push(start.elapsed().as_nanos() as f64 / f64::from(iterations));
    }
    samples.sort_by(f64::total_cmp);
    println!("{name},{:.1}", samples[3]);
}

fn main() {
    let iterations =
        std::env::var("TCREATE_BENCH_ITERATIONS").map_or(10_000, |v| v.parse().unwrap());
    let mut arithmetic = Vec::new();
    let mut sload = Vec::new();
    let mut sstore = Vec::new();
    let mut calls = Vec::new();
    for _ in 0..64 {
        arithmetic.extend([op::PUSH1, 1, op::PUSH1, 2, op::ADD, op::POP]);
        sload.extend([op::PUSH0, op::SLOAD, op::POP]);
        sstore.extend([op::PUSH1, 1, op::PUSH0, op::SSTORE]);
        calls.extend([op::PUSH0, op::PUSH0, op::PUSH0, op::PUSH0, op::PUSH0, op::PUSH20]);
        calls.extend(Address::repeat_byte(0x33).as_slice());
        calls.extend([op::PUSH2, 0x27, 0x10, op::CALL, op::POP]);
    }
    println!("case,median_ns_per_transaction");
    measure("arithmetic_64", arithmetic, iterations);
    measure("sload_64", sload, iterations);
    measure("sstore_64", sstore, iterations);
    measure("call_64", calls, iterations);
}
