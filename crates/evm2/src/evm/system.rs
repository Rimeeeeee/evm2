//! System transaction execution.
//!
//! System calls execute bytecode already present at the target system contract address. The EVM
//! does not install or inject protocol system contract bytecode; callers that use these hooks are
//! responsible for making the target account and code available in the backing database or overlay
//! before calling [`Evm::system_call`]. Calling an address without code succeeds as an empty call
//! and produces no state changes.

use super::{Evm, ExecutedTx, TxResult, TxResultExt};
#[cfg(feature = "async")]
use super::{SendEvmRef, r#async};
#[cfg(feature = "async")]
use crate::registry::HandlerError;
use crate::{
    EvmTypes,
    env::TxEnvExt,
    ethereum::{execute_initial_frame, gas_spent_breakdown, prepare_initial_frame},
    interpreter::GasTracker,
    registry::HandlerResult,
    version::{EvmFeatures, GasId},
};
use alloc::vec::Vec;
use alloy_primitives::{Address, Bytes, TxKind, U256, address};
#[cfg(feature = "async")]
use core::future::Future;
use core::mem::DropGuard;

/// Caller address used by execution-layer system calls.
pub const SYSTEM_ADDRESS: Address = address!("0xfffffffffffffffffffffffffffffffffffffffe");

/// Default gas limit used by execution-layer system calls.
pub const SYSTEM_CALL_GAS_LIMIT: u64 = 30_000_000;

/// Upper bound on the number of new storage slots a single system call is expected to write.
///
/// EIP-8037 (Amsterdam) sizes the system-call state-gas reservoir as this many `SSTORE` new-slot
/// state charges; state gas beyond the reservoir spills into the execution gas budget.
pub const SYSTEM_MAX_SSTORES_PER_CALL: u64 = 16;

/// EIP-4788 beacon roots system contract address.
pub const BEACON_ROOTS_ADDRESS: Address = address!("0x000F3df6D732807Ef1319fB7B8bB8522d0Beac02");

/// EIP-2935 historical block hashes system contract address.
pub const HISTORY_STORAGE_ADDRESS: Address = address!("0x0000F90827F1C53a10cb7A02335B175320002935");

/// EIP-7002 withdrawal request system contract address.
pub const WITHDRAWAL_REQUEST_ADDRESS: Address =
    address!("0x00000961Ef480Eb55e80D19ad83579A64c007002");

/// EIP-7251 consolidation request system contract address.
pub const CONSOLIDATION_REQUEST_ADDRESS: Address =
    address!("0x0000BBdDc7CE488642fb579F8B00f3a590007251");

/// EIP-8282 builder deposit request system contract address (request type `0x03`).
pub const BUILDER_DEPOSIT_REQUEST_ADDRESS: Address =
    address!("0x0000BFF46984E3725691FA540A8C7589300D8282");

/// EIP-8282 builder exit request system contract address (request type `0x04`).
pub const BUILDER_EXIT_REQUEST_ADDRESS: Address =
    address!("0x000064D678505AD48F8CCB093BC65613800E8282");

/// EIP-8483 validator PQ registration contract address (provisional).
///
/// Matches execution-specs at `125ebfd7f1801e2b6d9ca3a5f3928ff56dd05fb1`.
pub const VALIDATOR_PQ_REGISTRATION_REQUEST_ADDRESS: Address =
    address!("0x0000cb477fCdAFcE22307A89f990BFF8f87795Aa");

/// EIP-8483 builder PQ registration contract address (provisional).
///
/// Matches execution-specs at `125ebfd7f1801e2b6d9ca3a5f3928ff56dd05fb1`.
pub const BUILDER_PQ_REGISTRATION_REQUEST_ADDRESS: Address =
    address!("0x000018973c6adDcd2AbdDE521F97BC7Bc5F4B9a3");

/// System transaction input for [`Evm::system_call`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemTx {
    /// Caller address.
    pub caller: Address,
    /// Target system contract address.
    pub system_contract_address: Address,
    /// Calldata.
    pub data: Bytes,
    /// Execution gas limit. Defaults to [`SYSTEM_CALL_GAS_LIMIT`].
    pub gas_limit: u64,
    #[doc(hidden)] // Not public API. Please use an existing constructor.
    pub _non_exhaustive: (),
}

impl Default for SystemTx {
    #[inline]
    fn default() -> Self {
        Self {
            caller: SYSTEM_ADDRESS,
            system_contract_address: Address::ZERO,
            data: Bytes::new(),
            gas_limit: SYSTEM_CALL_GAS_LIMIT,
            _non_exhaustive: (),
        }
    }
}

impl SystemTx {
    /// Creates a new system transaction from [`SYSTEM_ADDRESS`].
    #[inline]
    pub fn new(system_contract_address: Address, data: Bytes) -> Self {
        Self { system_contract_address, data, ..Default::default() }
    }

    /// Sets the caller address.
    #[inline]
    pub const fn with_caller(mut self, caller: Address) -> Self {
        self.caller = caller;
        self
    }

    /// Sets the execution gas limit without changing the EIP-8037 state-gas reservoir.
    #[inline]
    pub const fn with_gas_limit(mut self, gas_limit: u64) -> Self {
        self.gas_limit = gas_limit;
        self
    }
}

impl<'a, T: EvmTypes> Evm<'a, T> {
    /// Executes a system call.
    ///
    /// System calls bypass normal transaction validation, nonce updates, fee charging, and
    /// beneficiary rewards. They execute a top-level `CALL` with zero value and
    /// [`SystemTx::gas_limit`] gas, then finalize and return an executed transaction handle. A
    /// successful call reports its raw gas refund, without the EIP-3529 cap.
    ///
    /// The target system contract bytecode must already be present in state. This method does not
    /// deploy protocol system contracts or synthesize their bytecode.
    ///
    /// The active inspector observes the call only when [`Evm::set_inspect_system_calls`] is set.
    pub fn system_call(&mut self, tx: SystemTx) -> HandlerResult<ExecutedTx<'_, 'a, T>> {
        let result = if self.inspect_system_calls {
            self.execute_system_call(tx)
        } else {
            // Restores the inspector also when the call unwinds, so a borrowed inspector's scope
            // still finds it installed.
            let inspector = self.inspector.take();
            let mut guard = DropGuard::new((&mut *self, inspector), |(evm, inspector)| {
                evm.inspector = inspector
            });
            guard.0.execute_system_call(tx)
        };
        match result {
            Ok(outcome) => self.finish_executed_tx(outcome),
            Err(error) => {
                self.state.clear_transaction_state();
                Err(error)
            }
        }
    }

    /// Executes a system call without finalizing transaction state.
    ///
    /// This is the handler-level counterpart to [`Self::system_call`]. It allows a transaction
    /// registry handler to execute system-call semantics and return the outcome to the outer
    /// transaction lifecycle for finalization.
    pub fn execute_system_call(&mut self, tx: SystemTx) -> HandlerResult<TxResult<T>> {
        self.execute_system_call_frame(tx)
    }

    /// Executes protocol calls at one block access index, finalizing their shared state once.
    ///
    /// Each call has its own gas and revert scope. Code adoption is applied after each call;
    /// creation identity and SELFDESTRUCT deletion follow one transaction lifetime (EIP-8298).
    /// The vector contains individual outcomes; the executed handle owns the group state.
    pub fn system_call_group(
        &mut self,
        txs: impl IntoIterator<Item = SystemTx>,
    ) -> HandlerResult<(Vec<TxResult<T>>, ExecutedTx<'_, 'a, T>)> {
        assert!(!self.running, "system-call groups cannot interrupt active execution");
        let results = {
            let mut execution = self.enter_execution();
            execution.discard_on_drop = true;
            let results = if execution.evm.inspect_system_calls {
                execution.evm.execute_system_calls(txs)
            } else {
                let inspector = execution.evm.inspector.take();
                let mut guard =
                    DropGuard::new((&mut *execution.evm, inspector), |(evm, inspector)| {
                        evm.inspector = inspector
                    });
                guard.0.execute_system_calls(txs)
            }?;
            execution.discard_on_drop = false;
            results
        };
        let executed = self.finish_executed_tx(TxResultExt {
            status: results.iter().all(TxResultExt::is_success),
            ..TxResultExt::default()
        })?;
        Ok((results, executed))
    }

    fn execute_system_calls(
        &mut self,
        txs: impl IntoIterator<Item = SystemTx>,
    ) -> HandlerResult<Vec<TxResult<T>>> {
        txs.into_iter()
            .map(|tx| {
                let mut result = self.execute_system_call_frame(tx)?;
                result.logs = self.state.take_logs();
                self.state.clear_transient_storage();
                Ok(result)
            })
            .collect()
    }

    /// Runs the top-level call of a system transaction.
    fn execute_system_call_frame(&mut self, tx: SystemTx) -> HandlerResult<TxResult<T>> {
        let SystemTx { caller, system_contract_address, data, gas_limit, .. } = tx;
        self.state.prewarm(&system_contract_address);
        self.tx_env = TxEnvExt {
            origin: caller,
            gas_price: U256::ZERO,
            chain_id: U256::from(self.version().chain_id),
            blob_hashes: Vec::new(),
            ext: T::TxEnvExt::default(),
            _non_exhaustive: (),
        };
        // EIP-8037: system calls start with a state-gas reservoir sized for
        // `SYSTEM_MAX_SSTORES_PER_CALL` new-slot writes (execution-specs
        // `process_unchecked_system_transaction`).
        let reservoir = if self.feature(EvmFeatures::EIP8037) {
            self.version().gas_params.get(GasId::SstoreSetState) * SYSTEM_MAX_SSTORES_PER_CALL
        } else {
            0
        };
        // The call's total budget is `gas_limit + reservoir` and must fit in a `u64`.
        let gas_limit = gas_limit.min(u64::MAX - reservoir);
        let mut tx_gas = GasTracker::new_with_execution_gas_and_reservoir(gas_limit, reservoir);
        let frame = prepare_initial_frame(
            self,
            caller,
            0,
            TxKind::Call(system_contract_address),
            &data,
            U256::ZERO,
            &mut tx_gas,
        )?;
        let result = execute_initial_frame(self, frame, &mut tx_gas, gas_limit, reservoir)?;
        // The reservoir is funded on top of `gas_limit`, so the transaction gas limit includes it.
        let (total_gas_spent, state_gas_spent) =
            gas_spent_breakdown(gas_limit + reservoir, &result.gas, 0);
        let gas_refunded = if result.is_success() && result.gas.refunded() > 0 {
            result.gas.refunded() as u64
        } else {
            0
        };
        Ok(TxResultExt {
            status: result.is_success(),
            total_gas_spent,
            state_gas_spent,
            refunded: gas_refunded,
            floor_gas: 0,
            stop: result.stop,
            output: result.output,
            ..TxResultExt::default()
        })
    }

    /// Executes a system call on an async fiber.
    ///
    /// This must be used with an async database adapter such as
    /// [`evm::async::AsyncDb`](crate::evm::async::AsyncDb) to take
    /// advantage of yielding database I/O. With a synchronous database this is mostly equivalent to
    /// running the synchronous system call on a fiber.
    ///
    /// This returns a local future and does not require the erased database, precompile provider,
    /// or optional inspector to be `Send`. Use [`Evm::system_call_async_send`] when the returned
    /// future must be `Send`.
    #[cfg(feature = "async")]
    #[inline]
    pub fn system_call_async(
        &mut self,
        tx: SystemTx,
    ) -> impl Future<Output = r#async::AsyncResult<ExecutedTx<'_, 'a, T>, HandlerError>> + '_ {
        let stack = self.async_stack();
        // SAFETY: The returned future owns the exclusive `&mut self` borrow, so nothing else can
        // access the EVM stack slot until that future is dropped.
        unsafe { r#async::on_local_fiber_result_with_stack(stack, move || self.system_call(tx)) }
    }

    /// Executes a system call on an async fiber and returns a `Send` future.
    ///
    /// Before calling it, the current erased database, precompile provider, and optional inspector
    /// must be verified with [`Evm::evm_is_send`] or [`Evm::evm_is_send_with_inspector`].
    #[cfg(feature = "async")]
    #[inline]
    pub fn system_call_async_send(
        &mut self,
        tx: SystemTx,
    ) -> impl Future<Output = r#async::AsyncResult<ExecutedTx<'_, 'a, T>, HandlerError>> + Send + '_
    where
        T::SpecId: Send,
        T::Tx: Send,
        T::EvmExt: Send,
        T::MessageExt: Send,
        T::MessageResultExt: Send,
        T::TxEnvExt: Send,
        T::TxResultExt: Send,
        T::BlockEnvExt: Send,
        'a: 'static,
    {
        self.assert_erased_send();
        let stack = self.async_stack();
        let evm = SendEvmRef { evm: self };
        // SAFETY: The returned future owns the exclusive `&mut self` borrow, so nothing else can
        // access the EVM stack slot until that future is dropped. The send marker checked above
        // requires all erased EVM fields to have been verified by `Evm::evm_is_send`.
        unsafe {
            r#async::on_fiber_result_with_stack(stack, move || {
                // `{ evm }` captures the whole wrapper rather than only its inner field.
                let SendEvmRef { evm } = { evm };
                evm.system_call(tx)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BaseEvmTypes, Inspector, Precompiles, SpecId,
        bytecode::Bytecode,
        env::BlockEnvExt,
        evm::{AccountInfo, InMemoryDB},
        interpreter::{GasTracker, InstrStop, Interpreter, Message, MessageResult, op},
        precompiles::{Precompile, PrecompileError, PrecompileId, PrecompileResult},
        registry::{HandlerError, TxRegistry},
        utils::address_to_word,
    };
    use alloc::vec;
    use alloy_primitives::{KECCAK256_EMPTY, keccak256};

    type TestEvm = Evm<'static, BaseEvmTypes>;

    #[test]
    fn system_call_group_defers_selfdestruct_and_can_be_discarded() {
        let factory = Address::repeat_byte(0x41);
        let observer = Address::repeat_byte(0x42);
        let initcode = [
            op::PUSH2,
            op::PUSH0,
            op::SELFDESTRUCT,
            op::PUSH0,
            op::MSTORE,
            op::PUSH1,
            2,
            op::PUSH1,
            30,
            op::RETURN,
        ];
        let created = factory.create2([0; 32], keccak256(initcode));
        let mut factory_code = vec![op::PUSH10];
        factory_code.extend_from_slice(&initcode);
        factory_code.extend_from_slice(&[
            op::PUSH0,
            op::MSTORE,
            op::PUSH0,
            op::PUSH1,
            10,
            op::PUSH1,
            22,
            op::PUSH0,
            op::CREATE2,
            op::POP,
            op::STOP,
        ]);
        let mut observer_code = vec![op::PUSH20];
        observer_code.extend_from_slice(created.as_slice());
        observer_code.extend_from_slice(&[op::EXTCODESIZE, op::PUSH0, op::SSTORE]);
        for commit in [false, true] {
            let mut db = InMemoryDB::default();
            for (address, code) in [(factory, &factory_code), (observer, &observer_code)] {
                db.insert_account_info(
                    &address,
                    AccountInfo::default()
                        .with_code(Bytecode::new_legacy(Bytes::copy_from_slice(code))),
                );
            }
            let mut evm = TestEvm::new(
                SpecId::BOGOTA,
                BlockEnvExt::default(),
                TxRegistry::new(),
                db,
                Precompiles::base(SpecId::BOGOTA),
            );
            let (results, executed) = evm
                .system_call_group(
                    [factory, created, observer]
                        .map(|address| SystemTx::new(address, Bytes::new())),
                )
                .unwrap();
            assert!(results.iter().all(TxResultExt::is_success));
            // The third call still saw the destroyed account's two-byte runtime.
            assert_eq!(
                executed.changes().account_changes_for(&observer).unwrap().storage.slots
                    [&U256::ZERO]
                    .value
                    .current,
                U256::from(2)
            );
            if commit {
                let _ = executed.commit();
            } else {
                let _ = executed.discard();
            }
            assert!(!evm.state.account(&created).unwrap().exists());
            assert_eq!(
                evm.state.storage_slot_untracked(&observer, &U256::ZERO).unwrap(),
                U256::from(if commit { 2 } else { 0 })
            );
        }
    }

    #[test]
    fn system_call_rejects_setcodefrom_source_created_by_earlier_system_call() {
        // EIP-8298 treats the system calls at one block access index as one transaction.
        // An account created by one of them counts as created in each of them.
        //
        // Fixture state:
        //
        //     factory : CREATE2 deploys a one-byte STOP contract at a fixed address
        //     adopter : SETCODEFROM(that address), then stores the pushed result in slot 0
        let factory = Address::repeat_byte(0x41);
        let adopter = Address::repeat_byte(0x42);
        // Initcode returning one zero byte of memory, so the runtime code is a single STOP.
        let initcode = [op::PUSH1, 1, op::PUSH1, 0, op::RETURN];
        let created = factory.create2([0; 32], keccak256(initcode));
        // The initcode sits right-aligned in the first memory word, at offset 32 - 5 = 27.
        let mut factory_code = vec![op::PUSH5];
        factory_code.extend_from_slice(&initcode);
        factory_code.extend_from_slice(&[op::PUSH1, 0, op::MSTORE]);
        // CREATE2(value 0, offset 27, size 5, salt 0), pushed salt first.
        factory_code.extend_from_slice(&[op::PUSH1, 0, op::PUSH1, 5, op::PUSH1, 27, op::PUSH1, 0]);
        factory_code.extend_from_slice(&[op::CREATE2, op::POP, op::STOP]);
        let mut adopter_code = vec![op::PUSH20];
        adopter_code.extend_from_slice(created.as_slice());
        adopter_code.extend_from_slice(&[op::SETCODEFROM, op::PUSH1, 0, op::SSTORE, op::STOP]);

        // Two system calls, with or without a new index between them:
        //
        //     same index : [create source, adopt source] -> source counts as created -> push 0
        //     next index : [create source] | [adopt source] -> source is deployed code -> push 1
        for same_index in [true, false] {
            let mut database = InMemoryDB::default();
            for (address, code) in [(factory, &factory_code), (adopter, &adopter_code)] {
                let code = Bytecode::new_legacy(Bytes::copy_from_slice(code));
                database.insert_account_info(&address, AccountInfo::default().with_code(code));
            }
            let mut evm = TestEvm::new(
                SpecId::BOGOTA,
                BlockEnvExt::default(),
                TxRegistry::new(),
                database,
                Precompiles::base(SpecId::BOGOTA),
            );

            if same_index {
                let (results, executed) = evm
                    .system_call_group([
                        SystemTx::new(factory, Bytes::new()),
                        SystemTx::new(adopter, Bytes::new()),
                    ])
                    .unwrap();
                assert!(results.iter().all(TxResultExt::is_success));
                let _ = executed.commit();
            } else {
                assert!(
                    evm.system_call(SystemTx::new(factory, Bytes::new()))
                        .unwrap()
                        .commit()
                        .is_success()
                );
                assert!(
                    evm.system_call(SystemTx::new(adopter, Bytes::new()))
                        .unwrap()
                        .commit()
                        .is_success()
                );
            }
            // The source exists as deployed code in both cases.
            assert_ne!(evm.state.account(&created).unwrap().code_hash(), KECCAK256_EMPTY);
            // Slot 0 holds what SETCODEFROM pushed.
            let pushed = evm.state.storage_slot_untracked(&adopter, &U256::ZERO).unwrap();
            assert_eq!(pushed, U256::from(!same_index), "same index: {same_index}");
        }
    }

    #[test]
    fn system_call_uses_system_sender_without_fee_accounting() {
        let contract = Address::repeat_byte(0x42);
        let beneficiary = Address::repeat_byte(0x99);
        let code = Bytecode::new_legacy(Bytes::from_static(&[
            op::CALLER,
            op::PUSH1,
            0,
            op::SSTORE,
            op::ORIGIN,
            op::PUSH1,
            1,
            op::SSTORE,
            op::STOP,
        ]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let block = BlockEnvExt { beneficiary, basefee: U256::from(7), ..BlockEnvExt::default() };
        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            block,
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::OSAKA),
        );

        let result = evm.system_call(SystemTx::new(contract, Bytes::new())).unwrap().detach();

        assert!(result.result.is_success());
        assert!(result.result.tx_gas_used() < SYSTEM_CALL_GAS_LIMIT);
        let unchanged = |address| {
            result.pending_state.accounts.get(address).is_none_or(|entry| !entry.is_changed())
        };
        assert!(unchanged(&SYSTEM_ADDRESS));
        assert!(unchanged(&beneficiary));
        let storage =
            &result.pending_state.accounts.get(&contract).expect("storage changed").storage.slots;
        let system_address = address_to_word(&SYSTEM_ADDRESS);
        assert_eq!(storage.get(&U256::ZERO).map(|slot| slot.value.current), Some(system_address));
        assert_eq!(storage.get(&U256::ONE).map(|slot| slot.value.current), Some(system_address));
    }

    #[test]
    fn system_call_uses_custom_caller() {
        let caller = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0x42);
        let code = Bytecode::new_legacy(Bytes::from_static(&[
            op::CALLER,
            op::PUSH1,
            0,
            op::SSTORE,
            op::ORIGIN,
            op::PUSH1,
            1,
            op::SSTORE,
            op::STOP,
        ]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::OSAKA),
        );

        let result = evm
            .system_call(SystemTx::new(contract, Bytes::new()).with_caller(caller))
            .unwrap()
            .detach();

        assert!(result.result.is_success());
        let storage =
            &result.pending_state.accounts.get(&contract).expect("storage changed").storage.slots;
        let caller = address_to_word(&caller);
        assert_eq!(storage.get(&U256::ZERO).map(|slot| slot.value.current), Some(caller));
        assert_eq!(storage.get(&U256::ONE).map(|slot| slot.value.current), Some(caller));
    }

    #[test]
    fn system_call_starts_with_warm_system_contract() {
        let contract = Address::repeat_byte(0x42);
        let code =
            Bytecode::new_legacy(Bytes::from_static(&[op::ADDRESS, op::EXTCODESIZE, op::STOP]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::OSAKA),
        );

        let outcome = evm.system_call(SystemTx::new(contract, Bytes::new())).unwrap().discard();

        assert!(outcome.is_success());
        assert!(
            outcome.tx_gas_used() < 1_000,
            "system contract should be warm before execution, got {} gas used",
            outcome.tx_gas_used()
        );
    }

    #[test]
    fn system_call_to_missing_code_is_noop() {
        let contract = Address::repeat_byte(0x42);
        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            BlockEnvExt::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            Precompiles::base(SpecId::OSAKA),
        );

        let result = evm.system_call(SystemTx::new(contract, Bytes::new())).unwrap().detach();

        assert!(result.result.is_success());
        assert_eq!(result.result.tx_gas_used(), 0);
        assert!(!result.pending_state.is_changed());
    }

    #[test]
    fn system_call_reverts_state_changes() {
        let contract = Address::repeat_byte(0x42);
        let code = Bytecode::new_legacy(Bytes::from_static(&[
            op::PUSH1,
            1,
            op::PUSH1,
            0,
            op::SSTORE,
            op::PUSH1,
            0,
            op::PUSH1,
            0,
            op::REVERT,
        ]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::OSAKA),
        );

        let result = evm.system_call(SystemTx::new(contract, Bytes::new())).unwrap().detach();

        assert!(!result.result.is_success());
        assert_eq!(result.result.stop, InstrStop::Revert);
        assert!(!result.pending_state.is_changed());
    }

    #[test]
    fn system_call_reports_fatal_precompile_error() {
        const FATAL_PRECOMPILE_ADDRESS: Address = Address::with_last_byte(0x43);

        #[derive(Debug)]
        struct TestPrecompileError;

        impl core::fmt::Display for TestPrecompileError {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("test precompile error")
            }
        }

        impl core::error::Error for TestPrecompileError {}

        fn fatal_precompile(
            _evm: &mut Evm<'_, BaseEvmTypes>,
            _message: &Message,
            _gas: &mut GasTracker,
        ) -> PrecompileResult {
            Err(PrecompileError::fatal(TestPrecompileError))
        }

        let mut precompiles = Precompiles::base(SpecId::OSAKA);
        precompiles.as_map_mut().insert(Precompile::new(
            FATAL_PRECOMPILE_ADDRESS,
            PrecompileId::custom("fatal-test"),
            fatal_precompile,
        ));

        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            BlockEnvExt::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            precompiles,
        );

        let result = evm.system_call(SystemTx::new(FATAL_PRECOMPILE_ADDRESS, Bytes::new()));

        let error = result.map(ExecutedTx::discard).unwrap_err();
        let HandlerError::Fatal(error) = error else { panic!("expected fatal precompile error") };
        assert!(error.downcast_ref::<TestPrecompileError>().is_some());

        let writer = Address::repeat_byte(0x44);
        evm.overlay_db_mut().insert_account_info(
            &writer,
            AccountInfo::default().with_code(Bytecode::new_legacy(Bytes::from_static(&[
                op::PUSH1,
                1,
                op::PUSH0,
                op::SSTORE,
            ]))),
        );
        evm.set_inspector(CountingInspector::default());
        let error = evm
            .system_call_group(
                [writer, FATAL_PRECOMPILE_ADDRESS]
                    .map(|address| SystemTx::new(address, Bytes::new())),
            )
            .map(|(_, executed)| executed.discard())
            .unwrap_err();
        assert!(matches!(error, HandlerError::Fatal(_)));
        assert_eq!(evm.state.storage_slot_untracked(&writer, &U256::ZERO).unwrap(), U256::ZERO);
        assert_eq!(evm.clear_inspector_as::<CountingInspector>().unwrap().calls, 0);
    }

    #[rstest::rstest]
    #[case(None, SYSTEM_CALL_GAS_LIMIT)]
    #[case(Some(100), 100)]
    #[case(Some(250_000_000), 250_000_000)]
    fn system_call_uses_configured_gas_limit(
        #[values(SpecId::OSAKA, SpecId::AMSTERDAM)] spec: SpecId,
        #[case] gas_limit: Option<u64>,
        #[case] expected_limit: u64,
    ) {
        let contract = Address::repeat_byte(0x42);
        // Return the gas available at the start of execution (after GAS charges its own cost).
        let code = Bytecode::new_legacy(Bytes::from_static(&[
            op::GAS,
            op::PUSH0,
            op::MSTORE,
            op::PUSH1,
            32,
            op::PUSH0,
            op::RETURN,
        ]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            spec,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(spec),
        );
        let mut tx = SystemTx::new(contract, Bytes::new());
        if let Some(gas_limit) = gas_limit {
            tx = tx.with_gas_limit(gas_limit);
        }

        let result = evm.system_call(tx).unwrap().discard();

        assert!(result.is_success());
        assert_eq!(U256::from_be_slice(&result.output), U256::from(expected_limit - 2));
        assert_eq!(result.total_gas_spent, 15);
        assert_eq!(result.state_gas_spent(), 0);
    }

    #[test]
    fn system_call_exhausts_configured_gas_limit() {
        let contract = Address::repeat_byte(0x42);
        let code = Bytecode::new_legacy(Bytes::from_static(&[
            op::PUSH1,
            1,
            op::PUSH0,
            op::SSTORE,
            op::STOP,
        ]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::OSAKA),
        );

        let result = evm
            .system_call(SystemTx::new(contract, Bytes::new()).with_gas_limit(3_000))
            .unwrap()
            .detach();

        assert!(!result.result.is_success());
        assert_eq!(result.result.stop, InstrStop::OutOfGas);
        assert_eq!(result.result.total_gas_spent, 3_000);
        assert!(!result.pending_state.is_changed());
    }

    #[test]
    fn system_call_total_includes_reservoir_funded_state_gas() {
        let contract = Address::repeat_byte(0x42);
        let code = Bytecode::new_legacy(Bytes::from_static(&[
            op::PUSH1,
            1,
            op::PUSH0,
            op::SSTORE,
            op::STOP,
        ]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            SpecId::AMSTERDAM,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::AMSTERDAM),
        );

        let result = evm.system_call(SystemTx::new(contract, Bytes::new())).unwrap().discard();

        // One new slot: its state gas comes from the system call's reservoir, the regular gas
        // (PUSH1, PUSH0, cold SSTORE) from `gas_limit`.
        let state_gas = evm.version().gas_params.get(GasId::SstoreSetState);
        let regular_gas = 3 + 2 + 2_100 + 10_000;
        assert!(result.is_success());
        assert_eq!(result.state_gas_spent(), state_gas);
        assert_eq!(result.total_gas_spent, regular_gas + state_gas);
        assert_eq!(result.execution_gas_spent(), regular_gas);
    }

    #[test]
    fn system_call_total_covers_state_gas_with_unbounded_gas_limit() {
        let contract = Address::repeat_byte(0x42);
        let code = Bytecode::new_legacy(Bytes::from_static(&[
            op::PUSH1,
            1,
            op::PUSH0,
            op::SSTORE,
            op::STOP,
        ]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            SpecId::AMSTERDAM,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::AMSTERDAM),
        );

        let tx = SystemTx::new(contract, Bytes::new()).with_gas_limit(u64::MAX);
        let result = evm.system_call(tx).unwrap().discard();

        assert!(result.is_success());
        assert!(result.total_gas_spent >= result.state_gas_spent());
        assert_eq!(result.execution_gas_spent(), 3 + 2 + 2_100 + 10_000);
    }

    #[derive(Debug, Default)]
    struct CountingInspector {
        calls: usize,
        call_ends: usize,
        steps: usize,
    }

    impl Inspector<BaseEvmTypes> for CountingInspector {
        fn step(&mut self, _interp: &mut Interpreter<'_, '_, BaseEvmTypes>) {
            self.steps += 1;
        }

        fn call(
            &mut self,
            _interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
            _message: &mut Message<BaseEvmTypes>,
        ) -> Option<MessageResult<BaseEvmTypes>> {
            self.calls += 1;
            None
        }

        fn call_end(
            &mut self,
            _interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
            _message: &Message<BaseEvmTypes>,
            _result: &mut MessageResult<BaseEvmTypes>,
        ) {
            self.call_ends += 1;
        }
    }

    #[rstest::rstest]
    #[case(false, 0, 0)]
    #[case(true, 1, 3)]
    fn system_call_inspection_is_opt_in(
        #[case] inspect: bool,
        #[case] expected_calls: usize,
        #[case] expected_steps: usize,
    ) {
        let contract = Address::repeat_byte(0x42);
        let code = Bytecode::new_legacy(Bytes::from_static(&[op::PUSH1, 1, op::PUSH0, op::STOP]));
        let mut database = InMemoryDB::default();
        database.insert_account_info(&contract, AccountInfo::default().with_code(code));
        let mut evm = TestEvm::new(
            SpecId::OSAKA,
            BlockEnvExt::default(),
            TxRegistry::new(),
            database,
            Precompiles::base(SpecId::OSAKA),
        );
        evm.set_inspector(CountingInspector::default());
        evm.set_inspect_system_calls(inspect);

        let result = evm.system_call(SystemTx::new(contract, Bytes::new())).unwrap().detach();
        assert!(result.result.is_success());

        let inspector = evm.clear_inspector_as::<CountingInspector>().expect("inspector kept");
        assert_eq!(inspector.calls, expected_calls);
        assert_eq!(inspector.call_ends, expected_calls);
        assert_eq!(inspector.steps, expected_steps);
    }
}
