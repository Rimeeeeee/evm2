//! TCREATE accounting and rollback across transaction frames.

mod common;

use alloy_eips::eip8141::{FrameMode, FrameStatus};
use alloy_primitives::{Address, B256, U256};
use common::{APPROVE_BOTH, BODY, SENDER, frame, payload, recovered};
use evm2::{
    EvmFeatures, SpecId, Version,
    interpreter::{MessageKind, derive_create_destination, op},
};

fn push(code: &mut Vec<u8>, value: U256) {
    let bytes = value.to_be_bytes::<32>();
    let start = bytes.iter().position(|b| *b != 0).unwrap_or(31);
    code.push(op::PUSH1 + (31 - start) as u8);
    code.extend_from_slice(&bytes[start..]);
}

fn create_code(init: &[u8], value: u64) -> Vec<u8> {
    assert!(init.len() <= 32);
    let mut code = Vec::new();
    push(&mut code, U256::from_be_slice(init));
    code.extend([op::PUSH0, op::MSTORE]);
    for value in [0, init.len() as u64, 32 - init.len() as u64, value] {
        push(&mut code, U256::from(value));
    }
    code.extend([op::TCREATE, op::POP, op::STOP]);
    code
}

fn init() -> Vec<u8> {
    let mut runtime = vec![op::PUSH20];
    runtime.extend_from_slice(BODY.as_slice());
    runtime.push(op::SELFDESTRUCT);
    let mut init = Vec::new();
    push(&mut init, U256::from_be_slice(&runtime));
    init.extend([op::PUSH0, op::MSTORE]);
    push(&mut init, U256::from(runtime.len()));
    push(&mut init, U256::from(32 - runtime.len()));
    init.push(op::RETURN);
    init
}

#[test]
fn tcreate_refills_the_frame_that_paid_for_its_balance() {
    let init = init();
    let body = create_code(&init, 7);
    let db = common::database_with_nonce_manager([(SENDER, APPROVE_BOTH), (BODY, &body)]);
    let mut evm = common::evm(db);
    let mut version = Version::new(SpecId::BOGOTA);
    version.features.insert(EvmFeatures::EIP8360);
    common::set_version(&mut evm, version);
    let target = derive_create_destination(MessageKind::TCreate, &BODY, &B256::ZERO, &init, 0);
    let tx = recovered(payload(vec![
        frame(FrameMode::Verify, SENDER),
        frame(FrameMode::Sender, BODY),
        frame(FrameMode::Default, target),
    ]));
    let result = evm.transact(&tx).unwrap().commit();
    assert!(result.status);
    let outcome = result.frame.unwrap();
    assert!(outcome.receipts.iter().all(|r| r.status == FrameStatus::Success));
    assert_eq!(outcome.receipts[1].gas_used.state, 0);
    assert_eq!(outcome.receipts[2].gas_used.state, 0);
    assert!(evm.state_mut().account(&target).unwrap().get().is_none());
}

#[test]
fn tcreate_assertion_failure_rolls_back_code_lifecycle_and_balance_charges() {
    let init = init();
    let body = create_code(&init, 7);
    let assertion = Address::with_last_byte(0xc0);
    let revert = [op::PUSH0, op::PUSH0, op::REVERT];
    let db = common::database_with_nonce_manager([
        (SENDER, APPROVE_BOTH),
        (BODY, &body),
        (assertion, &revert),
    ]);
    let mut evm = common::evm(db);
    let mut version = Version::new(SpecId::BOGOTA);
    version.features.insert(EvmFeatures::EIP8360);
    common::set_version(&mut evm, version);
    let target = derive_create_destination(MessageKind::TCreate, &BODY, &B256::ZERO, &init, 0);
    let tx = recovered(payload(vec![
        frame(FrameMode::Verify, SENDER),
        frame(FrameMode::Sender, BODY),
        frame(FrameMode::Assert, assertion),
    ]));
    let result = evm.transact(&tx).unwrap().commit();
    assert!(!result.status);
    let outcome = result.frame.unwrap();
    assert_eq!(outcome.receipts[1].gas_used.state, 0);
    assert!(evm.state_mut().account(&target).unwrap().get().is_none());
    assert_eq!(evm.state_mut().account(&BODY).unwrap().balance(), U256::from(1_000_000_000));
}

#[test]
fn prefunding_before_tcreate_is_refilled_to_its_original_frame() {
    let init = init();
    let body = create_code(&init, 0);
    let db = common::database_with_nonce_manager([(SENDER, APPROVE_BOTH), (BODY, &body)]);
    let mut evm = common::evm(db);
    let mut version = Version::new(SpecId::BOGOTA);
    version.features.insert(EvmFeatures::EIP8360);
    common::set_version(&mut evm, version);
    let target = derive_create_destination(MessageKind::TCreate, &BODY, &B256::ZERO, &init, 0);
    let funding =
        alloy_eips::eip8141::Frame { value: U256::from(7), ..frame(FrameMode::Sender, target) };
    let tx = recovered(payload(vec![
        frame(FrameMode::Verify, SENDER),
        funding,
        frame(FrameMode::Sender, BODY),
        frame(FrameMode::Default, target),
    ]));
    let result = evm.transact(&tx).unwrap().commit();
    assert!(result.status);
    let outcome = result.frame.unwrap();
    assert!(outcome.receipts.iter().all(|r| r.status == FrameStatus::Success));
    assert!(outcome.receipts.iter().all(|r| r.gas_used.state == 0));
    assert!(evm.state_mut().account(&target).unwrap().get().is_none());
}

#[test]
fn a_later_frame_cannot_spend_a_refill_owned_by_an_earlier_frame() {
    let init = init();
    let body = create_code(&init, 7);
    let target = derive_create_destination(MessageKind::TCreate, &BODY, &B256::ZERO, &init, 0);
    let helper = Address::with_last_byte(0xc0);
    let mut helper_code = Vec::new();
    for value in [
        U256::ZERO,
        U256::ZERO,
        U256::ZERO,
        U256::ZERO,
        U256::ZERO,
        U256::from_be_slice(target.as_slice()),
        U256::from(50_000),
    ] {
        push(&mut helper_code, value);
    }
    helper_code.extend([op::CALL, op::POP, op::PUSH1, 1, op::PUSH0, op::SSTORE, op::STOP]);
    let db = common::database_with_nonce_manager([
        (SENDER, APPROVE_BOTH),
        (BODY, &body),
        (helper, &helper_code),
    ]);
    let mut evm = common::evm(db);
    let mut version = Version::new(SpecId::BOGOTA);
    version.features.insert(EvmFeatures::EIP8360);
    let cost = version.gas_params.new_account_state_gas();
    common::set_version(&mut evm, version);
    let mut later = frame(FrameMode::Sender, helper);
    later.limits.state = 0;
    let tx = recovered(payload(vec![
        frame(FrameMode::Verify, SENDER),
        frame(FrameMode::Sender, BODY),
        later,
    ]));
    let result = evm.transact(&tx).unwrap().commit();
    assert!(result.status);
    let outcome = result.frame.unwrap();
    assert_eq!(outcome.receipts[1].gas_used.state, cost);
    assert_eq!(outcome.receipts[2].status, FrameStatus::Failure);
    assert_eq!(evm.state_mut().account(&target).unwrap().balance(), U256::from(7));
    assert_eq!(common::stored(&mut evm, helper, U256::ZERO), U256::ZERO);
}

#[test]
fn failed_value_call_preserves_the_earlier_frames_balance_charge() {
    let helper = Address::with_last_byte(0xc0);
    let runtime = [
        op::PUSH0,
        op::PUSH0,
        op::PUSH0,
        op::PUSH0,
        op::PUSH1,
        7,
        op::PUSH1,
        0xc0,
        op::PUSH2,
        0xc3,
        0x50,
        op::CALL,
        op::POP,
        op::STOP,
    ];
    let mut init = Vec::new();
    push(&mut init, U256::from_be_slice(&runtime));
    init.extend([op::PUSH0, op::MSTORE]);
    push(&mut init, U256::from(runtime.len()));
    push(&mut init, U256::from(32 - runtime.len()));
    init.push(op::RETURN);
    let body = create_code(&init, 7);
    let db = common::database_with_nonce_manager([
        (SENDER, APPROVE_BOTH),
        (BODY, &body),
        (helper, &[op::INVALID]),
    ]);
    let mut evm = common::evm(db);
    let mut version = Version::new(SpecId::BOGOTA);
    version.features.insert(EvmFeatures::EIP8360);
    let cost = version.gas_params.new_account_state_gas();
    common::set_version(&mut evm, version);
    let target = derive_create_destination(MessageKind::TCreate, &BODY, &B256::ZERO, &init, 0);
    let tx = recovered(payload(vec![
        frame(FrameMode::Verify, SENDER),
        frame(FrameMode::Sender, BODY),
        frame(FrameMode::Default, target),
    ]));
    let result = evm.transact(&tx).unwrap().commit();
    assert!(result.status);
    let outcome = result.frame.unwrap();
    assert!(outcome.receipts.iter().all(|r| r.status == FrameStatus::Success));
    assert_eq!(outcome.receipts[1].gas_used.state, cost);
    assert_eq!(outcome.receipts[2].gas_used.state, 0);
    assert_eq!(evm.state_mut().account(&target).unwrap().balance(), U256::from(7));
}
