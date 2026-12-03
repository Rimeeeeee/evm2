//! EIP-8360 lifecycle, access-context and gas regression tests.

use super::*;
use crate::{
    BaseEvmTypes, ExecutionConfig, Precompiles, SpecId, Version,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{Bal, InMemoryDB},
    interpreter::{MessageExt, derive_create_destination, op},
    registry::TxRegistry,
    test_utils::{legacy_bytecode, push, push_address, push_all, return_top_word},
};
use alloy_consensus::{TxLegacy, transaction::Recovered};
use alloy_primitives::{KECCAK256_EMPTY, TxKind};

type TestEvm = Evm<'static, BaseEvmTypes>;

fn host() -> TestEvm {
    let spec = SpecId::BOGOTA;
    let mut version = Version::new(spec);
    version.features.insert(EvmFeatures::EIP8360);
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &Address::repeat_byte(0x11),
        AccountInfo::default().with_balance(Word::from(1_000_000)),
    );
    TestEvm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(spec, version),
        spec,
        BlockEnvExt::default(),
        ethereum_tx_registry(spec),
        db,
        Precompiles::base(spec),
    )
}

fn deploy(host: &mut TestEvm, init: &[u8], value: u64, salt: u64) -> MessageResult<BaseEvmTypes> {
    let caller = Address::repeat_byte(0x11);
    let salt = B256::from(Word::from(salt));
    let destination = derive_create_destination(MessageKind::TCreate, &caller, &salt, init, 0);
    let mut message = MessageExt {
        kind: MessageKind::TCreate,
        caller,
        destination,
        call_target: destination,
        code_address: destination,
        depth: 1,
        gas_limit: 1_000_000,
        reservoir: 1_000_000,
        value: Word::from(value),
        code: legacy_bytecode(init.to_vec()),
        salt,
        ..Default::default()
    };
    Host::execute_message(host, &mut message).unwrap()
}

fn call(
    host: &mut TestEvm,
    address: Address,
    code_address: Address,
    kind: MessageKind,
) -> MessageResult<BaseEvmTypes> {
    let code = host.state.code_untracked(&code_address).unwrap();
    let mut message = MessageExt {
        kind,
        destination: address,
        call_target: code_address,
        code_address,
        caller: Address::repeat_byte(0x11),
        gas_limit: 1_000_000,
        reservoir: 1_000_000,
        code,
        ..Default::default()
    };
    Host::execute_message(host, &mut message).unwrap()
}

fn runtime_init(runtime: &[u8]) -> Vec<u8> {
    assert!(runtime.len() <= 32);
    let mut code = Vec::new();
    push(&mut code, Word::from_be_slice(runtime));
    code.extend([op::PUSH0, op::MSTORE]);
    push_all(&mut code, [Word::from(runtime.len()), Word::from(32 - runtime.len())]);
    code.push(op::RETURN);
    code
}

fn create_opcode(init: &[u8], value: u64, suffix: &[u8]) -> Vec<u8> {
    assert!(init.len() <= 32);
    let mut code = Vec::new();
    push(&mut code, Word::from_be_slice(init));
    code.extend([op::PUSH0, op::MSTORE]);
    push_all(
        &mut code,
        [Word::ZERO, Word::from(init.len()), Word::from(32 - init.len()), Word::from(value)],
    );
    code.push(op::TCREATE);
    code.extend(suffix);
    code
}

#[test]
fn tcreate_preserves_balance_and_resets_code_nonce_before_bal() {
    let mut host = host();
    let caller = Address::repeat_byte(0x11);
    host.state.account(&caller).unwrap().set_nonce(7);
    let result = deploy(&mut host, &runtime_init(&[op::STOP]), 9, 0);
    assert!(result.is_success());
    let address = result.created_address.unwrap();
    let account = host.state.account(&address).unwrap();
    assert_eq!(account.nonce(), 1);
    assert!(!account.is_empty_code_hash());
    drop(account);
    assert_eq!(host.state.account(&caller).unwrap().nonce(), 7);
    let version = *host.version();
    host.state.finalize_transaction_(&version);
    let pending = host.state.take_pending_state();
    let account = pending.account_changes().find(|a| a.address == address).unwrap();
    assert_eq!(account.current.unwrap().nonce, 0);
    assert_eq!(account.current.unwrap().balance, Word::from(9));
    assert_eq!(account.current.unwrap().code_hash, KECCAK256_EMPTY);
    assert!(account.code.is_none());
    assert!(!account.created);
    assert!(!account.storage.wiped);
    let mut bal = Bal::default();
    bal.commit(alloy_eip7928::BlockAccessIndex::new(1), pending);
    let list = bal.to_alloy_bal();
    let access = list.iter().find(|a| a.address == address).unwrap();
    assert!(access.nonce_changes.is_empty());
    assert!(access.code_changes.is_empty());
    assert!(access.storage_changes.is_empty());
}

#[test]
fn tcreate_collision_and_revert_do_not_increment_creator() {
    let mut host = host();
    let result = deploy(&mut host, &[op::STOP], 0, 0);
    assert!(result.is_success());
    let collision = deploy(&mut host, &[op::STOP], 0, 0);
    assert_eq!(collision.stop, InstrStop::CreateCollision);
    assert_eq!(collision.gas.remaining(), 0);
    assert_eq!(host.state.account(&Address::repeat_byte(0x11)).unwrap().nonce(), 0);
    let reverted = deploy(&mut host, &[op::PUSH0, op::PUSH0, op::REVERT], 1, 1);
    assert!(reverted.stop.is_revert());
    assert_eq!(host.state.account(&Address::repeat_byte(0x11)).unwrap().nonce(), 0);
    let failed = derive_create_destination(
        MessageKind::TCreate,
        &Address::repeat_byte(0x11),
        &B256::from(Word::ONE),
        &[op::PUSH0, op::PUSH0, op::REVERT],
        0,
    );
    assert!(!host.state.account(&failed).unwrap().is_transient_created());
}

#[test]
fn tcreate_outer_rollback_restores_lifecycle_and_allows_retry() {
    let mut host = host();
    let checkpoint = host.state.checkpoint();
    let result = deploy(&mut host, &runtime_init(&[op::STOP]), 3, 0);
    let address = result.created_address.unwrap();
    host.state.rollback(checkpoint, host.features);
    assert!(!host.state.account(&address).unwrap().is_transient_created());
    assert!(host.state.account(&address).unwrap().get().is_none());
    assert!(deploy(&mut host, &runtime_init(&[op::STOP]), 3, 0).is_success());
}

#[test]
fn tcreate_storage_halts_without_loading_a_slot_in_initcode_or_runtime() {
    for code in [vec![op::PUSH0, op::SLOAD], vec![op::PUSH0, op::PUSH0, op::SSTORE]] {
        let mut host = host();
        let failed = deploy(&mut host, &code, 0, 0);
        assert_eq!(failed.stop, InstrStop::OpcodeNotFound);
        assert_eq!(failed.created_address, None);
        let result = deploy(&mut host, &runtime_init(&code), 0, 1);
        let address = result.created_address.unwrap();
        assert_eq!(
            call(&mut host, address, address, MessageKind::Call).stop,
            InstrStop::OpcodeNotFound
        );
        let pending = host.state.take_pending_state();
        assert!(pending.account_changes().all(|a| a.storage.slots.is_empty()));
    }
}

#[test]
fn tcreate_context_uses_current_address_in_delegated_calls() {
    let mut host = host();
    let code = runtime_init(&[op::PUSH0, op::SLOAD, op::STOP]);
    let transient = deploy(&mut host, &code, 0, 0).created_address.unwrap();
    let permanent = Address::repeat_byte(0x22);
    host.state.account(&permanent).unwrap().set_code_slow(legacy_bytecode(vec![
        op::PUSH0,
        op::SLOAD,
        op::STOP,
    ]));
    assert!(call(&mut host, permanent, transient, MessageKind::DelegateCall).is_success());
    assert_eq!(
        call(&mut host, transient, permanent, MessageKind::DelegateCall).stop,
        InstrStop::OpcodeNotFound
    );
    assert_eq!(
        call(&mut host, transient, permanent, MessageKind::CallCode).stop,
        InstrStop::OpcodeNotFound
    );
}

#[test]
fn tcreate_transient_storage_remains_available() {
    let mut host = host();
    let init = [
        op::PUSH1,
        42,
        op::PUSH0,
        op::TSTORE,
        op::PUSH0,
        op::TLOAD,
        op::PUSH0,
        op::MSTORE,
        op::PUSH1,
        32,
        op::PUSH0,
        op::RETURN,
    ];
    let result = deploy(&mut host, &init, 0, 0);
    assert!(result.is_success());
    assert_eq!(Word::from_be_slice(&result.output), Word::from(42));
}

#[test]
fn tcreate_keeps_existing_storage_for_a_prefunded_target() {
    let mut host = host();
    let caller = Address::repeat_byte(0x11);
    let init = runtime_init(&[op::STOP]);
    let address = derive_create_destination(MessageKind::TCreate, &caller, &B256::ZERO, &init, 0);
    let db = host.database_as_mut::<InMemoryDB>().unwrap();
    db.insert_account_info(&address, AccountInfo::default().with_balance(Word::ONE));
    db.insert_account_storage(&address, &Word::ONE, &Word::from(42));
    assert!(deploy(&mut host, &init, 0, 0).is_success());
    let version = *host.version();
    host.state.finalize_transaction_(&version);
    host.state.commit_transaction();
    assert_eq!(host.state.storage_slot_untracked(&address, &Word::ONE).unwrap(), Word::from(42));
}

#[test]
fn tcreate_without_balance_is_deleted_and_can_be_redeployed_next_transaction() {
    let mut host = host();
    let address = deploy(&mut host, &[op::STOP], 0, 0).created_address.unwrap();
    let version = *host.version();
    host.state.finalize_transaction_(&version);
    assert!(host.state.account(&address).unwrap().get().is_none());
    host.state.commit_transaction();
    assert!(deploy(&mut host, &[op::STOP], 0, 0).is_success());
}

#[test]
fn tcreate_value_state_gas_is_charged_and_refilled_on_selfdestruct() {
    let mut host = host();
    let target = Address::repeat_byte(0x33);
    host.state.account(&target).unwrap().set_balance(Word::ONE);
    let mut init = Vec::new();
    push_address(&mut init, &target);
    init.push(op::SELFDESTRUCT);
    let result = deploy(&mut host, &init, 7, 0);
    assert!(result.is_success());
    assert_eq!(result.gas.state_gas_spent(), 0);
    assert_eq!(host.state.account(&target).unwrap().balance(), Word::from(8));
    assert!(!host.state.account(&result.created_address.unwrap()).unwrap().is_destructed());
    let funded = deploy(&mut host, &[op::STOP], 7, 1);
    assert_eq!(
        funded.gas.state_gas_spent(),
        host.version().gas_params.new_account_state_gas() as i64
    );
}

#[test]
fn tcreate_code_deposit_pays_hash_gas_without_code_state_gas() {
    let mut host = host();
    let result = deploy(&mut host, &runtime_init(&[op::STOP]), 0, 0);
    assert!(result.is_success());
    assert_eq!(result.gas.state_gas_spent(), 0);
    assert!(result.gas.limit() - result.gas.remaining() >= 6);
    let invalid = deploy(&mut host, &runtime_init(&[0xef]), 0, 1);
    assert_eq!(invalid.stop, InstrStop::CreateContractStartingWithEF);
}

#[test]
fn tcreate_opcode_requires_explicit_activation_and_rejects_static_context() {
    let mut host = host();
    let factory = Address::repeat_byte(0x11);
    let mut code = create_opcode(&[op::STOP], 0, &[]);
    return_top_word(&mut code);
    let code = legacy_bytecode(code);
    let mut message = MessageExt {
        destination: factory,
        code_address: factory,
        code,
        gas_limit: 1_000_000,
        reservoir: 1_000_000,
        ..Default::default()
    };
    let result = Host::execute_message(&mut host, &mut message).unwrap();
    assert!(result.is_success());
    assert!(!Word::from_be_slice(&result.output).is_zero());
    message.caller_is_static = true;
    let result = Host::execute_message(&mut host, &mut message).unwrap();
    assert!(!result.is_success());
    message.caller_is_static = false;
    host.set_execution_config(
        ExecutionConfig::for_spec_and_version(SpecId::BOGOTA, Version::new(SpecId::BOGOTA)),
        SpecId::BOGOTA,
        TxRegistry::new(),
        Precompiles::base(SpecId::BOGOTA),
    );
    assert_eq!(
        Host::execute_message(&mut host, &mut message).unwrap().stop,
        InstrStop::OpcodeNotFound
    );
}

#[test]
fn tcreate_nonce_overflow_fails_before_accessing_target() {
    let mut host = host();
    host.state.account(&Address::repeat_byte(0x11)).unwrap().set_nonce(u64::MAX);
    let failed = deploy(&mut host, &[op::STOP], 0, 0);
    assert_eq!(failed.stop, InstrStop::NonceOverflow);
    let target = derive_create_destination(
        MessageKind::TCreate,
        &Address::repeat_byte(0x11),
        &B256::ZERO,
        &[op::STOP],
        0,
    );
    assert!(!host.state.is_account_warm(&target));
}

#[test]
fn tcreate_permits_persistent_create_and_create2_children() {
    for opcode in [op::CREATE, op::CREATE2] {
        let mut host = host();
        let mut child_init = create_opcode(&[op::STOP], 0, &[]);
        let position = child_init.iter().rposition(|byte| *byte == op::TCREATE).unwrap();
        child_init[position] = opcode;
        return_top_word(&mut child_init);
        let result = deploy(&mut host, &child_init, 0, 0);
        assert!(result.is_success(), "{opcode:#x}: {:?}", result.stop);
        let child = Address::from_slice(&result.output[12..]);
        assert_ne!(child, Address::ZERO);
        let parent = result.created_address.unwrap();
        assert_eq!(host.state.account(&parent).unwrap().nonce(), 2);
        let version = *host.version();
        host.state.finalize_transaction_(&version);
        assert!(host.state.account(&parent).unwrap().get().is_none());
        assert_eq!(host.state.account(&child).unwrap().nonce(), 1);
    }
}

#[test]
fn tcreate_nested_transient_creation_finalizes_both_accounts() {
    let mut host = host();
    let mut init = create_opcode(&[op::STOP], 0, &[]);
    return_top_word(&mut init);
    let result = deploy(&mut host, &init, 0, 0);
    assert!(result.is_success());
    let child = Address::from_slice(&result.output[12..]);
    let parent = result.created_address.unwrap();
    assert_eq!(host.state.account(&parent).unwrap().nonce(), 1);
    assert!(host.state.account(&child).unwrap().is_transient_created());
    let version = *host.version();
    host.state.finalize_transaction_(&version);
    assert!(host.state.account(&parent).unwrap().get().is_none());
    assert!(host.state.account(&child).unwrap().get().is_none());
}

#[test]
fn tcreate_live_assertion_snapshot_differs_from_finalized_bal() {
    let mut host = host();
    let result = deploy(&mut host, &runtime_init(&[op::STOP]), 0, 0);
    assert!(result.is_success());
    let before = frame_diff::FrameDiff::capture(&host.state);
    assert_eq!(before.value(alloy_eips::eip7906::TxTraceParam::CodesChanged, 0), Some(Word::ONE));
    assert_eq!(before.value(alloy_eips::eip7906::TxTraceParam::NoncesChanged, 0), Some(Word::ONE));
    let version = *host.version();
    host.state.finalize_transaction_(&version);
    let after = frame_diff::FrameDiff::capture(&host.state);
    assert_eq!(after.value(alloy_eips::eip7906::TxTraceParam::CodesChanged, 0), Some(Word::ZERO));
    assert_eq!(after.value(alloy_eips::eip7906::TxTraceParam::NoncesChanged, 0), Some(Word::ZERO));
}

#[test]
fn tcreate_selfdestruct_to_self_keeps_balance_and_state_charge() {
    let mut host = host();
    let init = [op::ADDRESS, op::SELFDESTRUCT];
    let result = deploy(&mut host, &init, 7, 0);
    assert!(result.is_success());
    assert_eq!(
        result.gas.state_gas_spent(),
        host.version().gas_params.new_account_state_gas() as i64
    );
    let address = result.created_address.unwrap();
    assert_eq!(host.state.account(&address).unwrap().balance(), Word::from(7));
    assert!(!host.state.account(&address).unwrap().is_destructed());
}

#[test]
fn tcreate_cold_creation_keeps_the_account_write_execution_charge() {
    let params = Version::base(SpecId::BOGOTA).gas_params;
    assert_eq!(params.tcreate_cost(32), params.create2_cost(32) + 100);
    assert_eq!(core::mem::size_of::<state::AccountFlags>(), 1);
}

#[test]
fn tcreate_unaffordable_cold_access_never_loads_the_target() {
    for limit in [12_130, 12_131] {
        let mut host = host();
        let caller = Address::repeat_byte(0x11);
        let target =
            derive_create_destination(MessageKind::TCreate, &caller, &B256::ZERO, &[op::STOP], 0);
        let mut message = MessageExt {
            destination: caller,
            code_address: caller,
            code: legacy_bytecode(create_opcode(&[op::STOP], 0, &[op::STOP])),
            gas_limit: limit,
            reservoir: 1_000_000,
            ..Default::default()
        };
        let result = Host::execute_message(&mut host, &mut message).unwrap();
        assert_eq!(result.is_success(), limit == 12_131);
        if limit == 12_130 {
            assert_eq!(result.stop, InstrStop::OutOfGas);
            assert!(!host.state.is_account_warm(&target));
            let pending = host.state.take_pending_state();
            assert!(pending.account_changes().all(|a| a.address != target));
        } else {
            assert!(host.state.is_account_warm(&target));
        }
    }
}

fn value_call(target: Address, value: u64, forwarded: u64) -> Vec<u8> {
    let mut code = Vec::new();
    push_all(&mut code, [Word::ZERO; 4]);
    push(&mut code, Word::from(value));
    push_address(&mut code, &target);
    push(&mut code, Word::from(forwarded));
    code.push(op::CALL);
    code
}

#[test]
fn tcreate_call_charges_parent_before_forwarding_gas() {
    let mut host = host();
    let target = deploy(&mut host, &[op::STOP], 0, 0).created_address.unwrap();
    let factory = Address::repeat_byte(0x11);
    let mut code = value_call(target, 1, 0);
    return_top_word(&mut code);
    let mut message = MessageExt {
        destination: factory,
        code_address: factory,
        code: legacy_bytecode(code),
        gas_limit: 1_000_000,
        reservoir: 0,
        ..Default::default()
    };
    let result = Host::execute_message(&mut host, &mut message).unwrap();
    assert!(result.is_success());
    let call_success = Word::from_be_slice(&result.output);
    assert_eq!(
        call_success,
        Word::ONE,
        "the caller can pay 183600 state gas; only the 2300 stipend reaches the child"
    );
}

#[test]
fn tcreate_call_refill_cannot_fund_callee_storage() {
    let mut host = host();
    let recipient = Address::repeat_byte(0x33);
    {
        let mut account = host.state.account(&recipient).unwrap();
        account.set_balance(Word::ONE);
        account.set_nonce(1);
        account.set_code_slow(legacy_bytecode(vec![op::PUSH1, 1, op::PUSH0, op::SSTORE, op::STOP]));
    }
    let mut init = value_call(recipient, 7, 30_000);
    return_top_word(&mut init);
    let caller = Address::repeat_byte(0x11);
    let salt = B256::ZERO;
    let destination = derive_create_destination(MessageKind::TCreate, &caller, &salt, &init, 0);
    let mut message = MessageExt {
        kind: MessageKind::TCreate,
        caller,
        destination,
        call_target: destination,
        code_address: destination,
        depth: 1,
        gas_limit: 1_000_000,
        reservoir: 0,
        value: Word::from(7),
        code: legacy_bytecode(init),
        salt,
        ..Default::default()
    };
    let result = Host::execute_message(&mut host, &mut message).unwrap();
    assert!(result.is_success());
    let call_success = Word::from_be_slice(&result.output);
    assert_eq!(
        call_success,
        Word::ZERO,
        "the callee has only 32300 execution gas and no reservoir; the 183600 refill belongs to its caller"
    );
}

#[test]
fn tcreate_warm_creation_keeps_flat_create2_access_price() {
    let params = Version::base(SpecId::BOGOTA).gas_params;
    let actual = params.tcreate_cost(32);
    let inherited = 100 + params.create2_cost(32);
    assert_eq!(actual, inherited, "EIP-8038 CREATE_ACCESS is flat regardless of target warmth");
}

#[test]
fn tcreate_failed_call_restores_parent_state_gas_pools() {
    for reservoir in [0, 100_000, 183_600, 200_000] {
        for runtime in [vec![op::PUSH0, op::PUSH0, op::REVERT], vec![op::INVALID]] {
            let mut host = host();
            let target = deploy(&mut host, &runtime_init(&runtime), 0, 0).created_address.unwrap();
            let factory = Address::repeat_byte(0x11);
            let mut code = value_call(target, 7, 30_000);
            return_top_word(&mut code);
            let mut message = MessageExt {
                destination: factory,
                code_address: factory,
                code: legacy_bytecode(code),
                gas_limit: 1_000_000,
                reservoir,
                ..Default::default()
            };
            let result = Host::execute_message(&mut host, &mut message).unwrap();
            assert!(result.is_success());
            assert_eq!(Word::from_be_slice(&result.output), Word::ZERO);
            assert_eq!(result.gas.state_gas_spent(), 0);
            assert_eq!(result.gas.state_gas_spilled(), 0);
            assert_eq!(result.gas.reservoir(), reservoir);
            assert_eq!(host.state.account(&target).unwrap().balance(), Word::ZERO);
        }
    }
}

#[test]
fn tcreate_native_call_charges_the_supplied_calling_budget() {
    let mut host = host();
    let target = deploy(&mut host, &[op::STOP], 0, 0).created_address.unwrap();
    let mut gas = GasTracker::new(1_000_000);
    let mut message = MessageExt {
        caller: Address::repeat_byte(0x11),
        destination: target,
        call_target: target,
        code_address: target,
        depth: 1,
        gas_limit: 0,
        value: Word::ONE,
        ..Default::default()
    };
    let result = Host::execute_call(&mut host, &mut gas, &mut message).unwrap();
    assert!(result.is_success());
    assert_eq!(gas.state_gas_spent(), 183_600);
    assert_eq!(gas.state_gas_spilled(), 183_600);
    assert_eq!(host.state.account(&target).unwrap().balance(), Word::ONE);
}

#[test]
fn tcreate_opcode_price_is_identical_for_warm_and_cold_destinations() {
    let init = [op::STOP; 32];
    let caller = Address::repeat_byte(0x11);
    let target = derive_create_destination(MessageKind::TCreate, &caller, &B256::ZERO, &init, 0);
    let mut spent = Vec::new();
    for warm in [false, true] {
        let mut host = host();
        if warm {
            Host::load_account(&mut host, &target, false, false).unwrap();
        }
        let mut message = MessageExt {
            destination: caller,
            code_address: caller,
            code: legacy_bytecode(create_opcode(&init, 0, &[op::STOP])),
            gas_limit: 1_000_000,
            reservoir: 1_000_000,
            ..Default::default()
        };
        let result = Host::execute_message(&mut host, &mut message).unwrap();
        assert!(result.is_success());
        spent.push(result.gas.spent());
    }
    assert_eq!(spent[0], spent[1]);
}

#[test]
fn tcreate_endowment_is_charged_before_the_child_gas_split() {
    let mut host = host();
    let mut init = Vec::new();
    push_address(&mut init, &Address::repeat_byte(0x44));
    init.extend([op::BALANCE, op::POP, op::STOP]);
    let caller = Address::repeat_byte(0x11);
    let mut code = create_opcode(&init, 1, &[]);
    return_top_word(&mut code);
    let mut message = MessageExt {
        destination: caller,
        code_address: caller,
        code: legacy_bytecode(code),
        gas_limit: 200_000,
        reservoir: 0,
        ..Default::default()
    };
    let result = Host::execute_message(&mut host, &mut message).unwrap();
    assert!(result.is_success());
    assert_ne!(Word::from_be_slice(&result.output), Word::ZERO);
    assert_eq!(result.gas.state_gas_spent(), 183_600);
}

#[test]
fn transient_balance_refill_can_pay_for_persistent_create_children() {
    for opcode in [op::CREATE, op::CREATE2] {
        let mut host = host();
        let mut init = create_opcode(&[op::STOP], 7, &[]);
        let position = init.iter().rposition(|byte| *byte == op::TCREATE).unwrap();
        init[position] = opcode;
        return_top_word(&mut init);
        let caller = Address::repeat_byte(0x11);
        let target =
            derive_create_destination(MessageKind::TCreate, &caller, &B256::ZERO, &init, 0);
        let mut message = MessageExt {
            kind: MessageKind::TCreate,
            caller,
            destination: target,
            call_target: target,
            code_address: target,
            depth: 1,
            gas_limit: 200_000,
            reservoir: 0,
            value: Word::from(7),
            code: legacy_bytecode(init),
            ..Default::default()
        };
        let result = Host::execute_message(&mut host, &mut message).unwrap();
        assert!(result.is_success(), "{opcode:#x}: {:?}", result.stop);
        let child = Address::from_slice(&result.output[12..]);
        assert_ne!(child, Address::ZERO);
        assert_eq!(host.state.account(&child).unwrap().balance(), Word::from(7));
        assert_eq!(host.state.account(&target).unwrap().balance(), Word::ZERO);
        assert_eq!(result.gas.state_gas_spent(), 183_600);
    }
}

#[test]
fn legacy_transaction_can_fund_transient_account_with_call_stipend() {
    let factory = Address::repeat_byte(0x11);
    let sender = Address::repeat_byte(0x22);
    let init = [op::STOP];
    let target = derive_create_destination(MessageKind::TCreate, &factory, &B256::ZERO, &init, 0);
    let mut code = create_opcode(&init, 0, &[op::POP]);
    code.extend(value_call(target, 1, 0));
    return_top_word(&mut code);
    for enabled in [false, true] {
        let mut version = Version::new(SpecId::BOGOTA);
        version.features.set(EvmFeatures::EIP8360, enabled);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &sender,
            AccountInfo::default().with_balance(Word::from(1_000_000_000)),
        );
        db.insert_account_info(
            &factory,
            AccountInfo::default()
                .with_balance(Word::from(1_000))
                .with_code(legacy_bytecode(code.clone())),
        );
        let mut evm = TestEvm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(SpecId::BOGOTA, version),
            SpecId::BOGOTA,
            BlockEnvExt::default(),
            ethereum_tx_registry(SpecId::BOGOTA),
            db,
            Precompiles::base(SpecId::BOGOTA),
        );
        // This ordinary gas limit is below the execution cap, so the transaction has no reservoir.
        let tx = Recovered::new_unchecked(
            TxEnvelope::Legacy(TxLegacy {
                gas_limit: 1_000_000,
                to: TxKind::Call(factory),
                ..Default::default()
            }),
            sender,
        );
        let result = evm.transact(&tx).unwrap().commit();
        assert_eq!(result.status, enabled);
        if enabled {
            assert_eq!(Word::from_be_slice(&result.output), Word::ONE);
            assert_eq!(result.state_gas_spent, 183_600);
            assert_eq!(evm.state.account(&target).unwrap().balance(), Word::ONE);
        } else {
            assert_eq!(result.stop, InstrStop::OpcodeNotFound);
        }
    }
}
