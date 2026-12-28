use super::{
    execution::{BUILDER_PQ_REGISTRATION_REQUEST_TYPE, VALIDATOR_PQ_REGISTRATION_REQUEST_TYPE},
    *,
};
use crate::{
    BaseEvmTypes, ExecutionConfig, Precompiles, SpecId, Version,
    block::BlockExecutionError,
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::{TxEnvelope, ethereum_tx_registry},
    evm::{
        AccountInfo, BEACON_ROOTS_ADDRESS, BUILDER_DEPOSIT_REQUEST_ADDRESS,
        BUILDER_EXIT_REQUEST_ADDRESS, BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS,
        CONSOLIDATION_REQUEST_ADDRESS, HISTORY_STORAGE_ADDRESS, InMemoryDB,
        VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, WITHDRAWAL_REQUEST_ADDRESS,
    },
    interpreter::{Host, MessageExt, opcode::op},
    registry::{HandlerResult, TxRegistry, TxRequest, handler},
    utils::b256_to_word,
};
use alloc::{string::ToString, vec};
use alloy_consensus::{
    SignableTransaction, TxEip8141, TxLegacy, constants::ETH_TO_WEI, transaction::Recovered,
};
use alloy_eips::{
    eip2935::HISTORY_STORAGE_CODE,
    eip4788::BEACON_ROOTS_CODE,
    eip7002::WITHDRAWAL_REQUEST_PREDEPLOY_CODE,
    eip7251::CONSOLIDATION_REQUEST_PREDEPLOY_CODE,
    eip8141::{Frame, FrameLimits, FrameMode, FrameStatus, TransactionFees},
};
use alloy_primitives::{Bytes, Sealable, Signature, TxKind, U256};

const SENDER: Address = Address::repeat_byte(0x01);
const RECIPIENT: Address = Address::repeat_byte(0x02);
const BENEFICIARY: Address = Address::repeat_byte(0x03);
const PARENT_HASH: B256 = B256::repeat_byte(0x11);
const PARENT_BEACON_BLOCK_ROOT: B256 = B256::repeat_byte(0x22);

fn database() -> InMemoryDB {
    let mut database = InMemoryDB::default();
    let sender = AccountInfo { balance: U256::from(ETH_TO_WEI), ..AccountInfo::default() };
    database.insert_account_info(&SENDER, sender);
    for (address, code) in [
        (HISTORY_STORAGE_ADDRESS, &HISTORY_STORAGE_CODE),
        (BEACON_ROOTS_ADDRESS, &BEACON_ROOTS_CODE),
        (WITHDRAWAL_REQUEST_ADDRESS, &WITHDRAWAL_REQUEST_PREDEPLOY_CODE),
        (CONSOLIDATION_REQUEST_ADDRESS, &CONSOLIDATION_REQUEST_PREDEPLOY_CODE),
    ] {
        let code = Bytecode::new_legacy(code.clone());
        database.insert_account_info(&address, AccountInfo::default().with_code(code));
    }
    for address in [
        BUILDER_DEPOSIT_REQUEST_ADDRESS,
        BUILDER_EXIT_REQUEST_ADDRESS,
        VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS,
        BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS,
    ] {
        database.insert_account_info(
            &address,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0x00]))),
        );
    }
    database
}

fn evm(spec: SpecId, gas_limit: u64) -> Evm<'static, BaseEvmTypes> {
    evm_with(spec, gas_limit, database())
}

fn evm_with(spec: SpecId, gas_limit: u64, database: InMemoryDB) -> Evm<'static, BaseEvmTypes> {
    let block = BlockEnvExt {
        number: U256::ONE,
        timestamp: U256::from(12),
        beneficiary: BENEFICIARY,
        gas_limit: U256::from(gas_limit),
        ..BlockEnvExt::default()
    };
    Evm::new(spec, block, ethereum_tx_registry(spec), database, Precompiles::base(spec))
}

fn ctx<'a>() -> EthBlockExecutionCtx<'a> {
    EthBlockExecutionCtx {
        parent_hash: PARENT_HASH,
        parent_beacon_block_root: Some(PARENT_BEACON_BLOCK_ROOT),
        ..EthBlockExecutionCtx::default()
    }
}

fn executor<'a>(
    spec: SpecId,
    gas_limit: u64,
    ctx: EthBlockExecutionCtx<'a>,
    rules: EthBlockRules,
) -> EthBlockExecutor<'a> {
    let evm = evm(spec, gas_limit);
    EthBlockExecutor::new(evm, ctx, rules, EthReceiptBuilder)
}

fn transfer(gas_limit: u64) -> Recovered<EthereumTxEnvelope<TxEip4844>> {
    let tx = TxLegacy {
        nonce: 0,
        gas_price: 1,
        gas_limit,
        to: TxKind::Call(RECIPIENT),
        value: U256::ONE,
        ..TxLegacy::default()
    };
    let signature = Signature::new(U256::ONE, U256::ONE, false);
    Recovered::new_unchecked(EthereumTxEnvelope::Legacy(tx.into_signed(signature)), SENDER)
}

fn blob_transfer() -> Recovered<EthereumTxEnvelope<TxEip4844>> {
    let tx = TxEip4844 {
        gas_limit: 21_000,
        to: RECIPIENT,
        blob_versioned_hashes: vec![B256::ZERO],
        ..TxEip4844::default()
    };
    let signature = Signature::new(U256::ONE, U256::ONE, false);
    Recovered::new_unchecked(EthereumTxEnvelope::Eip4844(tx.into_signed(signature)), SENDER)
}

fn balance(state: &BundleState, address: Address) -> Option<U256> {
    state.account(&address).and_then(|account| account.info.as_ref()).map(|info| info.balance)
}

fn storage(state: &BundleState, address: Address, slot: U256) -> Option<U256> {
    state.storage(&address, slot)
}

#[test]
fn executes_prague_block() {
    let mut executor = executor(SpecId::PRAGUE, 30_000_000, ctx(), EthBlockRules::default());
    executor.apply_pre_execution_changes().unwrap();
    let gas = executor.execute_transaction(&transfer(21_000)).unwrap();
    assert_eq!(gas.tx_gas_used(), 21_000);

    let output = executor.finish().unwrap();
    let [receipt] = output.result.receipts.as_slice() else { panic!("expected one receipt") };
    assert!(receipt.is_success());
    assert_eq!(receipt.cumulative_gas_used(), 21_000);
    assert_eq!(output.result.gas_used, 21_000);
    assert!(output.result.requests.is_empty());

    let state = &output.state;
    assert_eq!(balance(state, RECIPIENT), Some(U256::ONE));
    // EIP-2935 stores the parent hash at slot `(number - 1) % 8191`.
    let parent_hash = b256_to_word(PARENT_HASH);
    assert_eq!(storage(state, HISTORY_STORAGE_ADDRESS, U256::ZERO), Some(parent_hash));
    // EIP-4788 stores the timestamp at `timestamp % 8191` and the root 8191 slots later.
    let root = b256_to_word(PARENT_BEACON_BLOCK_ROOT);
    assert_eq!(storage(state, BEACON_ROOTS_ADDRESS, U256::from(12)), Some(U256::from(12)));
    assert_eq!(storage(state, BEACON_ROOTS_ADDRESS, U256::from(12 + 8191)), Some(root));
}

#[test]
fn rejects_cancun_block_without_beacon_root() {
    let ctx = EthBlockExecutionCtx { parent_beacon_block_root: None, ..ctx() };
    let mut executor = executor(SpecId::CANCUN, 30_000_000, ctx, EthBlockRules::default());
    let error = executor.apply_pre_execution_changes().unwrap_err();
    assert!(matches!(
        error,
        BlockExecutionError::Validation(BlockValidationError::MissingParentBeaconBlockRoot)
    ));
}

#[test]
fn rejects_transaction_over_block_gas() {
    let mut executor = executor(SpecId::PRAGUE, 30_000, ctx(), EthBlockRules::default());
    executor.apply_pre_execution_changes().unwrap();
    executor.execute_transaction(&transfer(21_000)).unwrap();
    let error = executor.execute_transaction(&transfer(21_000)).unwrap_err();
    assert!(matches!(
        error,
        BlockExecutionError::Validation(
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: 21_000,
                block_available_gas: 9_000,
            }
        )
    ));
}

#[test]
fn rejects_transaction_over_block_gas_when_handler_skips_tx_gas_limit_cap() {
    // A custom handler that skips EIP-7825 runs the full gas limit, so block admission must
    // compare the uncapped gas limit with the remaining block gas.
    fn prepare(req: &mut TxRequest<'_, '_, BaseEvmTypes, TxLegacy>) -> HandlerResult<MessageExt> {
        Ok(MessageExt {
            gas_limit: req.tx.gas_limit,
            destination: RECIPIENT,
            code_address: RECIPIENT,
            caller: req.tx.signer(),
            // JUMPDEST PUSH1 0 JUMP: burns all gas.
            code: Bytecode::new_legacy(vec![0x5b, 0x60, 0x00, 0x56].into()),
            ..MessageExt::default()
        })
    }
    fn execute(
        req: TxRequest<'_, '_, BaseEvmTypes, TxLegacy>,
        mut message: MessageExt,
    ) -> HandlerResult<TxResult<BaseEvmTypes>> {
        let result = req.host.execute_message(&mut message)?;
        Ok(TxResult::<BaseEvmTypes> {
            status: result.is_success(),
            total_gas_spent: req.tx.gas_limit - result.gas.remaining(),
            ..Default::default()
        })
    }

    let spec = SpecId::OSAKA;
    let block = BlockEnvExt { gas_limit: U256::from(30_000_000), ..BlockEnvExt::default() };
    let registry =
        TxRegistry::new().with_handler(0, TxEnvelope::as_legacy, handler(prepare, execute));
    let evm = Evm::new(spec, block, registry, database(), Precompiles::base(spec));
    let mut executor =
        EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
    let error = executor.execute_transaction(&transfer(100_000_000)).unwrap_err();
    assert!(matches!(
        error,
        BlockExecutionError::Validation(
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: 100_000_000,
                block_available_gas: 30_000_000,
            }
        )
    ));
    assert!(executor.receipts().is_empty());
}

#[test]
fn discards_uncommitted_transaction() {
    let mut executor = executor(SpecId::PRAGUE, 30_000_000, ctx(), EthBlockRules::default());
    executor.apply_pre_execution_changes().unwrap();
    let gas = executor
        .execute_transaction_with_commit_condition(&transfer(21_000), |_, _| CommitChanges::No)
        .unwrap();
    assert_eq!(gas, None);

    let output = executor.finish().unwrap();
    assert!(output.result.receipts.is_empty());
    assert_eq!(balance(&output.state, RECIPIENT), None);
}

#[test]
fn pays_block_and_ommer_rewards() {
    let ommer_beneficiary = Address::repeat_byte(0x04);
    let ommers = [Header { beneficiary: ommer_beneficiary, number: 0, ..Header::default() }];
    let ctx = EthBlockExecutionCtx { ommers: Cow::Borrowed(&ommers), ..ctx() };
    let reward = 2 * ETH_TO_WEI;
    let rules = EthBlockRules { base_block_reward: Some(reward), ..EthBlockRules::default() };
    let mut executor = executor(SpecId::PETERSBURG, 30_000_000, ctx, rules);
    executor.apply_pre_execution_changes().unwrap();

    let output = executor.finish().unwrap();
    assert_eq!(balance(&output.state, BENEFICIARY), Some(U256::from(reward + reward / 32)));
    // An ommer one block back earns 7/8 of the block reward.
    assert_eq!(balance(&output.state, ommer_beneficiary), Some(U256::from(reward * 7 / 8)));
}

#[test]
fn applies_withdrawals_from_shanghai() {
    let withdrawals = [Withdrawal { address: RECIPIENT, amount: 5, ..Withdrawal::default() }];
    let ctx = EthBlockExecutionCtx { withdrawals: Some(Cow::Borrowed(&withdrawals)), ..ctx() };
    let mut shanghai =
        executor(SpecId::SHANGHAI, 30_000_000, ctx.clone(), EthBlockRules::default());
    shanghai.apply_pre_execution_changes().unwrap();
    let output = shanghai.finish().unwrap();
    assert_eq!(balance(&output.state, RECIPIENT), Some(U256::from(5_000_000_000u64)));

    let mut merge = executor(SpecId::MERGE, 30_000_000, ctx, EthBlockRules::default());
    merge.apply_pre_execution_changes().unwrap();
    let output = merge.finish().unwrap();
    assert_eq!(balance(&output.state, RECIPIENT), None);
}

#[test]
fn reads_rules_from_hardforks() {
    let mainnet = alloy_hardforks::EthereumChainHardforks::mainnet();
    let dao = EthBlockRules::new(&mainnet, 1_920_000, None);
    assert_eq!(dao.base_block_reward, Some(5 * ETH_TO_WEI));
    assert!(dao.dao_fork_transition);
    let merged = EthBlockRules::new(&mainnet, 15_537_394, None);
    assert_eq!(merged, EthBlockRules::default());
}

#[test]
fn request_contract_without_code_produces_no_requests() {
    let mut database = database();
    database.insert_account_info(&WITHDRAWAL_REQUEST_ADDRESS, AccountInfo::default());
    database.insert_account_info(&CONSOLIDATION_REQUEST_ADDRESS, AccountInfo::default());
    let evm = evm_with(SpecId::PRAGUE, 30_000_000, database);
    let mut executor =
        EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
    executor.apply_pre_execution_changes().unwrap();
    let output = executor.finish().unwrap();
    assert!(output.result.requests.is_empty());
}

#[test]
fn required_request_contracts_are_checked_in_call_order() {
    let contracts = [BUILDER_DEPOSIT_REQUEST_ADDRESS, BUILDER_EXIT_REQUEST_ADDRESS];
    for missing in [Some(contracts[0]), Some(contracts[1]), None] {
        let mut database = database();
        for address in contracts {
            if Some(address) == missing {
                database.insert_account_info(&address, AccountInfo::default());
            }
        }
        let evm = evm_with(SpecId::AMSTERDAM, 30_000_000, database);
        let mut executor =
            EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
        executor.apply_pre_execution_changes().unwrap();
        let output = executor.finish();
        if let Some(expected) = missing {
            assert!(matches!(output, Err(BlockExecutionError::Validation(
                BlockValidationError::SystemContractEmpty { address }
            )) if address == expected));
        } else {
            assert!(output.unwrap().result.requests.is_empty());
        }
    }
    for (spec, missing) in [
        (SpecId::AMSTERDAM, contracts),
        (
            SpecId::BOGOTA,
            [VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS],
        ),
    ] {
        let mut database = database();
        for address in missing {
            database.insert_account_info(&address, AccountInfo::default());
        }
        database.insert_account_info(
            &WITHDRAWAL_REQUEST_ADDRESS,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[
                op::PUSH0,
                op::PUSH0,
                op::REVERT,
            ]))),
        );
        let executor = EthBlockExecutor::new(
            evm_with(spec, 30_000_000, database),
            ctx(),
            EthBlockRules::default(),
            EthReceiptBuilder,
        );
        assert!(matches!(
            executor.finish(),
            Err(BlockExecutionError::Validation(
                BlockValidationError::WithdrawalRequestsContractCall { message }
            )) if message == "Revert"
        ));
    }
}

#[test]
fn rejects_transaction_over_block_blob_gas() {
    let rules = EthBlockRules { max_blob_gas_per_block: Some(0), ..EthBlockRules::default() };
    let mut executor = executor(SpecId::CANCUN, 30_000_000, ctx(), rules);
    executor.apply_pre_execution_changes().unwrap();
    let error = executor.execute_transaction(&blob_transfer()).unwrap_err();
    assert!(matches!(
        error,
        BlockExecutionError::Validation(
            BlockValidationError::TransactionBlobGasMoreThanAvailableBlockBlobGas {
                transaction_blob_gas: 131_072,
                block_available_blob_gas: 0,
            }
        )
    ));
}

#[test]
fn drains_dao_accounts_before_transactions() {
    let drained = dao_fork::DAO_HARDFORK_ACCOUNTS[0];
    let mut database = database();
    let balance_before = AccountInfo { balance: U256::from(7), nonce: 1, ..AccountInfo::default() };
    database.insert_account_info(&drained, balance_before);
    let evm = evm_with(SpecId::HOMESTEAD, 30_000_000, database);
    let rules = EthBlockRules { dao_fork_transition: true, ..EthBlockRules::default() };
    let mut executor = EthBlockExecutor::new(evm, ctx(), rules, EthReceiptBuilder);
    executor.apply_pre_execution_changes().unwrap();

    let state = executor.into_state();
    assert_eq!(balance(&state, drained), Some(U256::ZERO));
    assert_eq!(balance(&state, dao_fork::DAO_HARDFORK_BENEFICIARY), Some(U256::from(7)));
    // Drained accounts stay, empty ones and absent ones included.
    assert_eq!(balance(&state, dao_fork::DAO_HARDFORK_ACCOUNTS[1]), Some(U256::ZERO));
}

#[test]
fn zero_reward_removes_empty_account_from_spurious_dragon() {
    let mut database = database();
    database.insert_account_info(&BENEFICIARY, AccountInfo::default());
    let rules = EthBlockRules { base_block_reward: Some(0), ..EthBlockRules::default() };
    let run = |spec| {
        let evm = evm_with(spec, 30_000_000, database.clone());
        let mut executor = EthBlockExecutor::new(evm, ctx(), rules, EthReceiptBuilder);
        executor.apply_pre_execution_changes().unwrap();
        executor.finish().unwrap().state
    };
    assert!(run(SpecId::SPURIOUS_DRAGON).account(&BENEFICIARY).unwrap().info.is_none());
    assert!(run(SpecId::TANGERINE).account(&BENEFICIARY).is_none());
}

#[test]
fn block_execution_preserves_frame_receipt_payload() {
    let mut db = database();
    for address in [BUILDER_DEPOSIT_REQUEST_ADDRESS, BUILDER_EXIT_REQUEST_ADDRESS] {
        db.insert_account_info(
            &address,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[0]))),
        );
    }
    db.insert_account_info(
        &SENDER,
        AccountInfo::default().with_balance(U256::from(ETH_TO_WEI)).with_code(
            Bytecode::new_legacy(Bytes::from_static(&[0x60, 3, 0x5f, 0x5f, 0xaa, 0x00])),
        ),
    );
    let tx = TxEip8141 {
        chain_id: 1,
        sender: SENDER,
        nonce_keys: Some(vec![]),
        frames: vec![Frame {
            mode: FrameMode::Verify,
            flags: 3,
            limits: FrameLimits { execution: 20_000, state: 200_000 },
            ..Default::default()
        }],
        fees: TransactionFees { max_fee: U256::from(1_000_000), ..Default::default() },
        ..Default::default()
    };
    let tx = Recovered::new_unchecked(EthereumTxEnvelope::Eip8141(tx.seal_slow()), SENDER);
    let mut combined_evm = evm_with(SpecId::BOGOTA, 300_000, db.clone());
    let mut version = Version::new(SpecId::BOGOTA);
    version.features.remove(EvmFeatures::EIP8037);
    combined_evm.set_execution_config(
        ExecutionConfig::for_spec_and_version(SpecId::BOGOTA, version),
        SpecId::BOGOTA,
        ethereum_tx_registry(SpecId::BOGOTA),
        Precompiles::base(SpecId::BOGOTA),
    );
    let mut combined =
        EthBlockExecutor::new(combined_evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
    combined.cumulative_gas_used = 240_000;
    assert!(matches!(
        combined.execute_transaction_without_commit(&tx),
        Err(BlockExecutionError::Validation(
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                block_available_gas: 60_000,
                ..
            }
        ))
    ));
    let mut executor = EthBlockExecutor::new(
        evm_with(SpecId::BOGOTA, 300_000, db),
        ctx(),
        EthBlockRules::default(),
        EthReceiptBuilder,
    );
    executor.apply_pre_execution_changes().unwrap();
    executor.block_regular_gas_used = 240_000;
    executor.block_state_gas_used = 100_001;
    assert!(matches!(
        executor.execute_transaction_without_commit(&tx),
        Err(BlockExecutionError::Validation(
            BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: 200_000,
                block_available_gas: 199_999,
            }
        ))
    ));
    executor.block_state_gas_used = 50_000;
    assert!(executor.execute_transaction_without_commit(&tx).is_ok());
    let gas = executor.execute_transaction(&tx).unwrap();
    let output = executor.finish().unwrap();
    let [ReceiptEnvelope::Eip8141(receipt)] = output.result.receipts.as_slice() else {
        panic!("expected a frame receipt")
    };
    let receipt = receipt.payload();
    assert_eq!(receipt.payer, SENDER);
    assert_eq!(receipt.cumulative_gas_used, gas.tx_gas_used());
    assert_eq!(receipt.frame_receipts.len(), 1);
    assert_eq!(receipt.frame_receipts[0].status, FrameStatus::Success);
}

#[test]
fn pq_registration_calls_are_bogota_only() {
    for spec in [SpecId::AMSTERDAM, SpecId::BOGOTA] {
        let mut database = database();
        for (address, value) in [
            (BUILDER_DEPOSIT_REQUEST_ADDRESS, 3),
            (BUILDER_EXIT_REQUEST_ADDRESS, 4),
            (VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, 5),
            (BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS, 6),
        ] {
            let code = Bytecode::new_legacy(Bytes::from(vec![
                op::PUSH1,
                value,
                op::PUSH0,
                op::MSTORE8,
                op::PUSH1,
                1,
                op::PUSH0,
                op::RETURN,
            ]));
            database.insert_account_info(&address, AccountInfo::default().with_code(code));
        }
        let evm = evm_with(spec, 0, database);
        let executor =
            EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
        let output = executor.finish().unwrap();
        let expected = if spec == SpecId::BOGOTA { 6 } else { 4 };
        assert_eq!(output.result.requests.len(), expected - 2);
        for (request, value) in output.result.requests.iter().zip(3..=expected as u8) {
            assert_eq!(request.as_ref(), &[value, value]);
        }
        assert_eq!(output.result.gas_used, 0);
        assert!(output.result.receipts.is_empty());
    }
}

#[test]
fn pq_registration_requires_contract_code() {
    for address in
        [VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS]
    {
        for present in [false, true] {
            let mut database = database();
            for contract in
                [VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS]
            {
                if contract != address {
                    database.insert_account_info(
                        &contract,
                        AccountInfo::default()
                            .with_code(Bytecode::new_legacy(Bytes::from_static(&[op::STOP]))),
                    );
                }
            }
            database.insert_account_info(&address, AccountInfo::default());
            if present {
                database.insert_account_info(&address, AccountInfo::default().with_nonce(1));
            }
            let evm = evm_with(SpecId::BOGOTA, 30_000_000, database);
            let executor =
                EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
            let error = executor.finish().unwrap_err();
            assert_eq!(error.to_string(), alloc::format!("system contract {address} has no code"));
            assert!(matches!(error,
                BlockExecutionError::Validation(BlockValidationError::MissingPqRegistrationContractCode { address: missing })
                if missing == address
            ));
        }
    }
}

#[test]
fn pq_registration_rejects_reverts_halts_and_out_of_gas() {
    for address in
        [VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS]
    {
        for (code, reason) in [
            (Bytes::from_static(&[op::PUSH0, op::PUSH0, op::REVERT]), "Revert"),
            (Bytes::from_static(&[op::INVALID]), "InvalidFEOpcode"),
            (Bytes::from_static(&[op::JUMPDEST, op::PUSH0, op::JUMP]), "OutOfGas"),
        ] {
            let mut database = database();
            for contract in
                [VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS]
            {
                database.insert_account_info(
                    &contract,
                    AccountInfo::default().with_code(Bytecode::new_legacy(
                        if contract == address {
                            code.clone()
                        } else {
                            Bytes::from_static(&[op::STOP])
                        },
                    )),
                );
            }
            let evm = evm_with(SpecId::BOGOTA, 30_000_000, database);
            let executor =
                EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
            let error = executor.finish().unwrap_err();
            let BlockExecutionError::Validation(error) = error else {
                panic!("expected validation error")
            };
            assert_eq!(
                error.to_string(),
                alloc::format!("EVM system call to {address} failed: {reason}")
            );
        }
    }
}

#[test]
fn pq_registration_checks_overlay_code_and_omits_empty_requests() {
    let evm = evm_with(SpecId::BOGOTA, 0, InMemoryDB::default());
    let mut executor =
        EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
    // Simulate contracts deployed by an earlier accepted transaction, absent in the backing DB.
    for address in [
        BUILDER_DEPOSIT_REQUEST_ADDRESS,
        BUILDER_EXIT_REQUEST_ADDRESS,
        VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS,
        BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS,
    ] {
        executor.evm.overlay_db_mut().insert_account_info(
            &address,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[op::STOP]))),
        );
    }
    let output = executor.finish().unwrap();
    assert!(output.result.requests.is_empty());
    assert_eq!(output.result.gas_used, 0);
}

#[test]
fn pq_registration_system_call_context() {
    let mut database = database();
    let code = Bytecode::new_legacy(Bytes::from(vec![
        op::GAS,
        op::PUSH0,
        op::MSTORE,
        op::CALLER,
        op::PUSH1,
        32,
        op::MSTORE,
        op::ORIGIN,
        op::PUSH1,
        64,
        op::MSTORE,
        op::CALLVALUE,
        op::PUSH1,
        96,
        op::MSTORE,
        op::CALLDATASIZE,
        op::PUSH1,
        128,
        op::MSTORE,
        op::PUSH1,
        160,
        op::PUSH0,
        op::RETURN,
    ]));
    for address in
        [VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS, BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS]
    {
        database.insert_account_info(&address, AccountInfo::default().with_code(code.clone()));
    }
    let evm = evm_with(SpecId::BOGOTA, 0, database);
    let executor = EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
    let output = executor.finish().unwrap();
    assert_eq!(output.result.requests.len(), 2);
    for (request, kind) in output
        .result
        .requests
        .iter()
        .zip([VALIDATOR_PQ_REGISTRATION_REQUEST_TYPE, BUILDER_PQ_REGISTRATION_REQUEST_TYPE])
    {
        assert_eq!(request[0], kind);
        assert_eq!(request.len(), 161);
        assert_eq!(
            U256::from_be_slice(&request[1..33]),
            U256::from(crate::evm::SYSTEM_CALL_GAS_LIMIT - 2)
        );
        assert_eq!(
            U256::from_be_slice(&request[33..65]),
            U256::from_be_slice(crate::evm::SYSTEM_ADDRESS.as_slice())
        );
        assert_eq!(&request[33..65], &request[65..97]);
        assert_eq!(&request[97..], &[0; 64]);
    }
    assert_eq!(output.result.gas_used, 0);
    assert!(output.result.receipts.is_empty());
    assert!(output.state.account(&crate::evm::SYSTEM_ADDRESS).is_none());
    assert!(output.state.account(&BENEFICIARY).is_none());
}

#[test]
fn pq_registration_clears_transient_storage_between_calls() {
    let mut database = database();
    // Transient storage is fresh for each system call, including the PQ registration calls.
    let validator = Bytecode::new_legacy(Bytes::from(vec![
        op::CALLDATASIZE,
        op::PUSH1,
        9,
        op::JUMPI,
        op::PUSH1,
        7,
        op::PUSH0,
        op::TSTORE,
        op::STOP,
        op::JUMPDEST,
        op::PUSH0,
        op::TLOAD,
        op::PUSH0,
        op::MSTORE,
        op::PUSH1,
        32,
        op::PUSH0,
        op::RETURN,
    ]));
    let mut builder = vec![op::PUSH1, 32, op::PUSH1, 32, op::PUSH1, 1, op::PUSH0, op::PUSH20];
    builder.extend_from_slice(VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS.as_slice());
    builder.extend_from_slice(&[
        op::GAS,
        op::STATICCALL,
        op::PUSH0,
        op::MSTORE,
        op::PUSH1,
        64,
        op::PUSH0,
        op::RETURN,
    ]);
    database.insert_account_info(
        &VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS,
        AccountInfo::default().with_code(validator),
    );
    database.insert_account_info(
        &BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS,
        AccountInfo::default().with_code(Bytecode::new_legacy(builder.into())),
    );
    let evm = evm_with(SpecId::BOGOTA, 0, database);
    let executor = EthBlockExecutor::new(evm, ctx(), EthBlockRules::default(), EthReceiptBuilder);
    let output = executor.finish().unwrap();
    assert_eq!(output.result.requests.len(), 1);
    assert_eq!(output.result.requests[0][0], BUILDER_PQ_REGISTRATION_REQUEST_TYPE);
    assert_eq!(output.result.requests[0].len(), 65);
    assert_eq!(U256::from_be_slice(&output.result.requests[0][1..33]), U256::ONE);
    assert_eq!(U256::from_be_slice(&output.result.requests[0][33..]), U256::ZERO);
}
