//! Frame transaction runtime, scoped approvals, and executable-prefix validation.

use super::{
    ExecutionGuard, InterpreterRunner, ScopedInspector, inspector::Inspector, state::PendingCode,
};
use crate::{
    Evm, EvmFeatures, EvmTypes, EvmTypesHost, HostError,
    bytecode::Bytecode,
    ethereum::eip8141::FrameValidationResult,
    interpreter::{GasTracker, InstrStop, Message, MessageResult, MessageResultExt},
    registry::HandlerResult,
    version::GasId,
};
use alloc::{sync::Arc, vec::Vec};
use alloy_consensus::{TxEip8141, transaction::Recovered};
use alloy_eips::{
    Typed2718,
    eip8141::{
        FrameMode, FrameStatus, PROOF_CLAIM_LENGTH, SET_DELEGATE_DATA_LENGTH, SET_DELEGATE_SELECTOR,
    },
};
use alloy_primitives::{
    Address, B256, Bytes, KECCAK256_EMPTY, U256,
    map::{HashMap, HashSet},
};

#[cfg(feature = "async")]
use super::{SendEvmRef, r#async};
#[cfg(feature = "async")]
use crate::registry::HandlerError;
#[cfg(feature = "async")]
use core::future::Future;

/// Payment and execution approvals committed by a call or top-level frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct FrameApprovalState {
    pub(crate) payer: Option<Address>,
    /// Amount actually deducted from the payer at payment approval.
    pub(crate) gas_pre_charge: U256,
    pub(crate) sender_approved: bool,
}

/// Transaction-wide frame progress, scoped approvals, and introspection state.
#[derive(Debug)]
pub(crate) struct FrameTransactionRuntime {
    pub(crate) payload: Arc<TxEip8141>,
    pub(crate) signature_hash: B256,
    pub(crate) max_cost: U256,
    pub(crate) current_frame_index: usize,
    pub(crate) resolved_target: Address,
    pub(crate) statuses: Vec<FrameStatus>,
    pub(crate) execution_gas_used: Vec<u64>,
    pub(crate) state_gas_used: Vec<u64>,
    pub(crate) approval: FrameApprovalState,
    /// Approval scopes corresponding to active interpreter call frames.
    scopes: Vec<FrameScope>,
    /// Approval produced by the completed top-level interpreter frame.
    root_approval: Option<FrameApprovalState>,
    /// Revertible state-gas attribution across top-level frames.
    state_gas: FrameStateGas,
    /// Resolved claims, indexed once so HASCLAIM has constant-time queries.
    claims: HashSet<(U256, U256, U256)>,
}

#[derive(Clone, Copy, Debug)]
struct FrameScope {
    approval: FrameApprovalState,
    state_gas_checkpoint: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FrameStateGas {
    /// Top-level frame owning each outstanding storage charge.
    owners: HashMap<(Address, U256), usize>,
    journal: Vec<FrameStateGasJournalEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FrameStateGasJournalEntry {
    Owner { slot: (Address, U256), previous: Option<usize> },
    GasUsed { frame_index: usize, previous: u64 },
}

impl FrameTransactionRuntime {
    pub(crate) fn new(payload: Arc<TxEip8141>, signature_hash: B256, max_cost: U256) -> Self {
        let frame_count = payload.frames.len();
        let claims = payload
            .frames
            .iter()
            .take_while(|frame| frame.mode == FrameMode::Proof)
            .filter_map(|frame| {
                frame.proof().map(|claim| {
                    (
                        U256::from_be_bytes(frame.resolved_target(payload.sender).into_word().0),
                        U256::from_be_bytes(claim.key.0),
                        U256::from_be_bytes(claim.resolved_message(signature_hash).0),
                    )
                })
            })
            .collect();
        Self {
            resolved_target: payload.sender,
            payload,
            signature_hash,
            max_cost,
            current_frame_index: 0,
            statuses: Vec::with_capacity(frame_count),
            execution_gas_used: Vec::with_capacity(frame_count),
            state_gas_used: Vec::with_capacity(frame_count),
            approval: FrameApprovalState::default(),
            scopes: Vec::new(),
            root_approval: None,
            state_gas: FrameStateGas::default(),
            claims,
        }
    }

    pub(super) fn tx_param(&self, param: U256, state_left: u64) -> Option<U256> {
        let tx = &self.payload;
        Some(match u8::try_from(param).ok()? {
            0 => U256::from(6),
            1 => U256::from(tx.nonce),
            2 => U256::from_be_slice(tx.sender.as_slice()),
            3 => tx.fees.max_priority_fee_per_gas,
            4 => tx.fees.max_fee,
            7 => U256::from(tx.blob_versioned_hashes.len()),
            8 => U256::from_be_bytes(self.signature_hash.0),
            9 => U256::from(tx.frames.len()),
            10 => U256::from(self.current_frame_index),
            11 => U256::from(state_left),
            _ => return None,
        })
    }

    pub(super) fn param(&self, index: U256, param: U256) -> Option<U256> {
        let index = usize::try_from(index).ok()?;
        let f = self.payload.frames.get(index)?;
        Some(match u8::try_from(param).ok()? {
            0 => U256::from_be_slice(f.resolved_target(self.payload.sender).as_slice()),
            1 => U256::from(f.limits.execution),
            2 => U256::from(u8::from(f.mode)),
            3 => U256::from(f.flags),
            // A proof frame's input is its claim followed by its proof, see <https://github.com/ethereum/EIPs/blob/f3d69cfabc2c65607c8d8dd6847bf38418073f4b/EIPS/eip-8141.md#L975>.
            4 => U256::from(
                f.proof()
                    .map_or(f.data.len(), |claim| PROOF_CLAIM_LENGTH + claim.proof_len as usize),
            ),
            5 if index < self.current_frame_index => {
                U256::from(u8::from(*self.statuses.get(index)?))
            }
            6 => U256::from(u8::from(f.allowed_scope())),
            7 => U256::from(f.is_atomic_batch() as u8),
            8 => f.value,
            9 => U256::from(f.limits.state),
            10 if index < self.current_frame_index => {
                U256::from(*self.execution_gas_used.get(index)?)
            }
            11 if index < self.current_frame_index => U256::from(*self.state_gas_used.get(index)?),
            _ => return None,
        })
    }

    pub(super) fn has_claim(&self, verifier: U256, key: U256, msg: U256) -> U256 {
        U256::from(self.claims.contains(&(verifier, key, msg)))
    }

    pub(super) fn is_proof(&self) -> bool {
        self.payload
            .frames
            .get(self.current_frame_index)
            .is_some_and(|frame| frame.mode == FrameMode::Proof)
    }

    pub(super) fn enter_scope(&mut self) {
        self.scopes.push(FrameScope {
            approval: self.current_approval(),
            state_gas_checkpoint: self.state_gas_checkpoint(),
        });
    }

    /// Exits an interpreter call frame, committing approvals only on success.
    pub(super) fn exit_scope(&mut self, success: bool) {
        let Some(scope) = self.scopes.pop() else {
            return;
        };
        if success {
            self.set_scoped_approval(scope.approval);
        } else {
            self.revert_state_gas(scope.state_gas_checkpoint);
        }
    }

    /// Restores committed approvals after a top-level frame group rolls back.
    pub(crate) fn restore_approval(&mut self, approval: FrameApprovalState) {
        self.approval = approval;
        self.root_approval = None;
        self.scopes.clear();
    }

    pub(crate) const fn commit_root_approval(&mut self) {
        if let Some(state) = self.root_approval.take() {
            self.approval = state;
        }
    }

    pub(crate) const fn state_gas_checkpoint(&self) -> usize {
        self.state_gas.journal.len()
    }

    pub(crate) fn revert_state_gas(&mut self, checkpoint: usize) {
        while self.state_gas.journal.len() > checkpoint {
            match self.state_gas.journal.pop().expect("length checked") {
                FrameStateGasJournalEntry::Owner { slot, previous } => {
                    if let Some(owner) = previous {
                        self.state_gas.owners.insert(slot, owner);
                    } else {
                        self.state_gas.owners.remove(&slot);
                    }
                }
                FrameStateGasJournalEntry::GasUsed { frame_index, previous } => {
                    if let Some(gas_used) = self.state_gas_used.get_mut(frame_index) {
                        *gas_used = previous;
                    }
                }
            }
        }
    }

    /// Attributes a successful storage-creation state-gas charge to the current frame.
    fn record_sstore_state_gas(&mut self, address: Address, key: U256, amount: u64) {
        if amount == 0 {
            return;
        }
        let slot = (address, key);
        let previous_owner = self.state_gas.owners.insert(slot, self.current_frame_index);
        self.state_gas
            .journal
            .push(FrameStateGasJournalEntry::Owner { slot, previous: previous_owner });
        let gas_used = self
            .state_gas_used
            .get_mut(self.current_frame_index)
            .expect("current frame receipt initialized");
        let previous = *gas_used;
        self.state_gas.journal.push(FrameStateGasJournalEntry::GasUsed {
            frame_index: self.current_frame_index,
            previous,
        });
        *gas_used =
            gas_used.checked_add(amount).expect("frame state gas is bounded by its u64 limit");
    }

    /// Applies a storage-restoration refill and returns the amount spendable by this frame.
    fn refill_sstore_state_gas(&mut self, address: Address, key: U256, amount: u64) -> u64 {
        if amount == 0 {
            return 0;
        }
        let slot = (address, key);
        let Some(owner) = self.state_gas.owners.remove(&slot) else {
            return 0;
        };
        self.state_gas
            .journal
            .push(FrameStateGasJournalEntry::Owner { slot, previous: Some(owner) });
        let gas_used =
            self.state_gas_used.get_mut(owner).expect("outstanding charge owner has a receipt");
        let previous = *gas_used;
        self.state_gas
            .journal
            .push(FrameStateGasJournalEntry::GasUsed { frame_index: owner, previous });
        *gas_used = gas_used
            .checked_sub(amount)
            .expect("refill cannot exceed its outstanding state-gas charge");
        if owner == self.current_frame_index { amount } else { 0 }
    }

    pub(super) fn data(&self, index: U256) -> Option<Bytes> {
        let current = self.payload.frames.get(self.current_frame_index)?;
        let frame = self.payload.frames.get(usize::try_from(index).ok()?)?;
        if current.mode == FrameMode::Proof || frame.mode == FrameMode::Proof {
            return None;
        }
        Some(frame.data.clone())
    }

    pub(super) fn sstore_gas(
        &mut self,
        address: Address,
        key: U256,
        charge: u64,
        refill: u64,
    ) -> u64 {
        self.record_sstore_state_gas(address, key, charge);
        self.refill_sstore_state_gas(address, key, refill)
    }

    fn current_approval(&self) -> FrameApprovalState {
        self.scopes.last().map_or(self.approval, |scope| scope.approval)
    }

    fn set_scoped_approval(&mut self, approval: FrameApprovalState) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.approval = approval;
        } else {
            self.root_approval = Some(approval);
        }
    }
}

impl<T: EvmTypes> Evm<'_, T> {
    pub(super) fn apply_frame_approval(
        &mut self,
        address: Address,
        scope: U256,
        state_left: u64,
    ) -> Result<u64, HostError> {
        let rt = self.frame_tx.as_ref().ok_or(InstrStop::OpcodeNotFound)?;
        let f = &rt.payload.frames[rt.current_frame_index];
        let scope = u8::try_from(scope).map_err(|_| InstrStop::Revert)?;
        if address != rt.resolved_target || scope == 0 || scope & !(f.flags & 3) != 0 {
            return Err(InstrStop::Revert.into());
        }
        let old = rt.current_approval();
        let sender = rt.payload.sender;
        let execution = scope & 2 != 0;
        let payment = scope & 1 != 0;
        if execution && (old.sender_approved || address != sender) {
            return Err(InstrStop::Revert.into());
        }
        if payment && (old.payer.is_some() || (!old.sender_approved && !execution)) {
            return Err(InstrStop::Revert.into());
        }
        let maximum = rt.max_cost;
        let mut charged = 0u64;
        let mut precharge = old.gas_pre_charge;
        if payment {
            let empty = {
                let account = self.state.account(&sender)?;
                if account.nonce() == u64::MAX {
                    return Err(InstrStop::OutOfGas.into());
                }
                account.get().is_none_or(super::AccountInfo::is_empty)
            };
            if empty {
                charged = self.version().gas_params.new_account_state_gas();
            }
            let balance = self.state.account(&address)?.balance();
            if self.feature(EvmFeatures::BALANCE_CHECK) && balance < maximum {
                return Err(InstrStop::Revert.into());
            }
            if charged > state_left {
                return Err(InstrStop::OutOfGas.into());
            }
            self.state.account(&sender)?.bump_nonce();
            let fees = self.feature(EvmFeatures::FEE_CHARGE);
            let top_up = !self.feature(EvmFeatures::BALANCE_CHECK)
                && self.feature(EvmFeatures::BALANCE_TOP_UP);
            let funded_balance = if top_up { balance.max(maximum) } else { balance };
            if fees {
                self.state.account(&address)?.set_balance(funded_balance.saturating_sub(maximum));
            } else if funded_balance != balance {
                self.state.account(&address)?.set_balance(funded_balance);
            }
            precharge = if fees { funded_balance.min(maximum) } else { U256::ZERO };
        }
        let rt = self.frame_tx.as_mut().unwrap();
        let next = FrameApprovalState {
            payer: if payment { Some(address) } else { old.payer },
            gas_pre_charge: precharge,
            sender_approved: old.sender_approved || execution,
        };
        rt.set_scoped_approval(next);
        Ok(charged)
    }

    pub(super) fn execute_default_frame(
        &mut self,
        message: &Message<T>,
    ) -> Result<Option<MessageResult<T>>, crate::ExecutionError> {
        let Some(rt) = &self.frame_tx else {
            return Ok(None);
        };
        if message.depth != self.initial_call_depth()
            || self.precompiles().contains(&message.call_target)
            || alloy_eips::eip8141::is_protocol_verifier(message.call_target)
            || self.state.account(&message.destination)?.code_hash() != KECCAK256_EMPTY
        {
            return Ok(None);
        }
        let f = &rt.payload.frames[rt.current_frame_index];
        let scope = f.flags & 3;
        let migration = f.mode == FrameMode::Sender
            && message.destination == rt.payload.sender
            && f.data.starts_with(&SET_DELEGATE_SELECTOR);
        if f.mode != FrameMode::Verify && !migration {
            return Ok(None);
        }
        let delegate = (migration && f.data.len() == SET_DELEGATE_DATA_LENGTH)
            .then(|| Address::from_slice(&f.data[4..]));
        let valid = if migration {
            delegate.is_some_and(|address| !address.is_zero())
        } else {
            scope != 0 && f.data.is_empty()
        } && rt.has_claim(
            U256::from_be_bytes(alloy_eips::eip8141::SECP256K1_VERIFIER.into_word().0),
            U256::from_be_bytes(message.destination.into_word().0),
            U256::from_be_bytes(rt.signature_hash.0),
        ) == U256::ONE;
        let mut gas = GasTracker::new_isolated(message.gas_limit, message.reservoir);
        let stop = if valid {
            let result = if let Some(delegate) = delegate {
                self.set_default_delegate(message.destination, delegate, &mut gas)
            } else {
                self.apply_frame_approval(message.destination, U256::from(scope), gas.reservoir())
                    .map(|cost| {
                        gas.spend_state(cost).expect("approval checked state budget");
                    })
            };
            match result {
                Ok(()) => InstrStop::Return,
                Err(HostError::Halt(stop)) => stop,
                Err(HostError::Execution(error)) => return Err(error),
            }
        } else {
            InstrStop::Revert
        };
        gas.settle_gas(stop);
        Ok(Some(MessageResultExt { stop, gas, output: Bytes::new(), ..Default::default() }))
    }

    fn set_default_delegate(
        &mut self,
        sender: Address,
        delegate: Address,
        gas: &mut GasTracker,
    ) -> Result<(), HostError> {
        let empty = self.state.account(&sender)?.get().is_none_or(super::AccountInfo::is_empty);
        let params = &self.version().gas_params;
        if empty {
            gas.spend_state(params.new_account_state_gas())?;
        }
        gas.spend(params.get(GasId::SetSelfDelegate))?;
        gas.spend_state(params.get(GasId::TxEip7702PerAuthState))?;
        let code = Bytecode::new_eip7851(delegate);
        self.state.record_pending_code(sender, PendingCode { hash: code.hash_slow(), code })?;
        Ok(())
    }

    /// Invokes a frame lifecycle hook while preventing inspector mutation.
    pub(crate) fn inspect_frame(&mut self, f: impl FnOnce(&mut dyn Inspector<T>, &mut Self)) {
        let guard = self.enter_execution();
        if let Some(inspector) = guard.evm.active_inspector() {
            // SAFETY: the execution guard prevents replacing the active inspector.
            let inspector = unsafe { &mut *(inspector as *mut dyn Inspector<T>) };
            f(inspector, guard.evm);
        }
    }

    /// Keeps the frame runtime alive through all lifecycle hooks, including direct handler calls.
    pub(crate) fn with_frame_execution<R>(
        &mut self,
        execute: impl FnOnce(&mut Self) -> HandlerResult<R>,
    ) -> HandlerResult<R> {
        let mut guard = self.enter_execution();
        guard.discard_on_drop = true;
        let result = execute(guard.evm);
        guard.evm.frame_tx = None;
        guard.discard_on_drop = result.is_err();
        result
    }

    fn simulate_frames<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        assert!(!self.running, "prefix validation cannot interrupt active execution");
        let runner = self.interpreter_runner.take();
        let mut execution = self.enter_execution();
        execution.discard_on_drop = true;
        let guard = FrameSimulationGuard { execution, runner };
        f(guard.execution.evm)
    }
}

struct FrameSimulationGuard<'guard, 'evm, T: EvmTypesHost> {
    execution: ExecutionGuard<'guard, 'evm, T>,
    runner: Option<Arc<dyn InterpreterRunner<T>>>,
}

impl<T: EvmTypesHost> Drop for FrameSimulationGuard<'_, '_, T> {
    fn drop(&mut self) {
        self.execution.evm.interpreter_runner = self.runner.take();
    }
}

impl<'a, T: EvmTypes<Tx: Typed2718>> Evm<'a, T> {
    /// Validates all signatures, executes only the payable prefix, and discards all effects.
    ///
    /// Prefix execution always uses the interpreter, including when full transactions use a
    /// compiled runner. This preserves per-opcode admission observations in reverted calls.
    pub fn validate_frame_prefix(
        &mut self,
        tx: &Recovered<T::Tx>,
        prefix_end: usize,
    ) -> HandlerResult<FrameValidationResult> {
        let handler = self.registry.try_get_by_type(tx.ty())?;
        self.simulate_frames(|host| {
            handler.validate_frame_prefix(tx.as_recovered_ref(), host, prefix_end)
        })
    }

    /// Executes a discarded frame prefix using a borrowed inspector.
    ///
    /// Restores the previous inspector on success, error, or unwind.
    pub fn validate_frame_prefix_with_inspector(
        &mut self,
        tx: &Recovered<T::Tx>,
        prefix_end: usize,
        inspector: &mut (dyn Inspector<T> + '_),
    ) -> HandlerResult<FrameValidationResult> {
        self.assert_inspector_mutable();
        let mut scope = ScopedInspector::install(self, inspector);
        let result = scope.evm.validate_frame_prefix(tx, prefix_end);
        scope.completed = true;
        result
    }

    /// Executes and discards a frame validation prefix on an async host fiber.
    ///
    /// Dropping the future cancels execution and discards all prefix effects.
    #[cfg(feature = "async")]
    pub fn validate_frame_prefix_async<'fut>(
        &'fut mut self,
        tx: &'fut Recovered<T::Tx>,
        prefix_end: usize,
    ) -> impl Future<Output = r#async::AsyncResult<FrameValidationResult, HandlerError>> + 'fut
    {
        let stack = self.async_stack();
        // SAFETY: The future exclusively borrows the EVM and its stack slot until dropped.
        unsafe {
            r#async::on_local_fiber_result_with_stack(stack, move || {
                self.validate_frame_prefix(tx, prefix_end)
            })
        }
    }

    /// Executes a frame validation prefix on an async host fiber with a `Send` future.
    ///
    /// As with [`Self::transact_async_send`], first verify the current erased database,
    /// precompiles, and optional inspector using [`Self::evm_is_send`] or
    /// [`Self::evm_is_send_with_inspector`]. Cancellation discards all prefix effects.
    #[cfg(feature = "async")]
    pub fn validate_frame_prefix_async_send<'fut>(
        &'fut mut self,
        tx: &'fut Recovered<T::Tx>,
        prefix_end: usize,
    ) -> impl Future<Output = r#async::AsyncResult<FrameValidationResult, HandlerError>> + Send + 'fut
    where
        T::SpecId: Send,
        T::Tx: Send + Sync,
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
        // SAFETY: The future owns the exclusive EVM borrow and its erased fields were
        // checked above. The reusable stack remains borrowed until the future is dropped.
        unsafe {
            r#async::on_fiber_result_with_stack(stack, move || {
                // Capture the verified wrapper rather than its non-Send inner field.
                let SendEvmRef { evm } = { evm };
                evm.validate_frame_prefix(tx, prefix_end)
            })
        }
    }
}

/// A proof-only instruction guard for code requiring per-instruction checks.
pub(super) struct PureInspector<'a, T: EvmTypes> {
    inner: Option<&'a mut dyn Inspector<T>>,
}

impl<'a, T: EvmTypes> PureInspector<'a, T> {
    pub(super) fn new(inner: Option<&'a mut dyn Inspector<T>>) -> Self {
        Self { inner }
    }
}

impl<T: EvmTypes> Inspector<T> for PureInspector<'_, T> {
    fn step(&mut self, interp: &mut crate::interpreter::Interpreter<'_, '_, T>) {
        if let Some(inner) = &mut self.inner {
            inner.step(interp);
        }
        let opcode = interp.opcode();
        let allowed = is_pure_opcode(opcode);
        if !allowed {
            interp.set_stop(InstrStop::OpcodeNotFound);
        }
    }

    fn step_end(&mut self, interp: &mut crate::interpreter::Interpreter<'_, '_, T>) {
        if let Some(inner) = &mut self.inner {
            inner.step_end(interp);
        }
    }
}

/// Whether every instruction can run without the pure-context inspector.
/// Scan immediates as data; code with forbidden instructions retains the interpreter guard,
/// including when those instructions are unreachable. STATICCALL targets are checked by the host.
pub(super) fn can_run_pure_uninspected(code: &[u8]) -> bool {
    let mut pc = 0;
    while let Some(&opcode) = code.get(pc) {
        if !is_pure_opcode(opcode) {
            return false;
        }
        pc += 1 + usize::from(
            crate::interpreter::opcode::OpCode::new_or_unknown(opcode).immediate_size(),
        );
    }
    true
}

const fn is_pure_opcode(opcode: u8) -> bool {
    matches!(opcode,
        0x00..=0x0b | 0x10..=0x1e | 0x20 | 0x34..=0x39 | 0x3d..=0x3e
        | 0x50..=0x53 | 0x56..=0x5b | 0x5e..=0x9f | 0xe6..=0xe8 | 0xf3 | 0xfa | 0xfd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip8141::Frame;

    #[test]
    fn claims_match_full_words_and_resolve_the_encoded_zero_message() {
        let key = B256::repeat_byte(1);
        let hash = B256::repeat_byte(2);
        let verifier = alloy_eips::eip8141::SECP256K1_VERIFIER;
        let mut data = key.to_vec();
        data.extend_from_slice(&[0; 32 + 4]);
        let proof = Frame {
            mode: FrameMode::Proof,
            target: verifier,
            data: data.into(),
            ..Default::default()
        };
        let runtime = FrameTransactionRuntime::new(
            Arc::new(TxEip8141 {
                frames: alloc::vec![proof.clone(), proof, Frame::default()],
                ..Default::default()
            }),
            hash,
            U256::ZERO,
        );
        let verifier = U256::from_be_bytes(verifier.into_word().0);
        let key = U256::from_be_bytes(key.0);
        let hash = U256::from_be_bytes(hash.0);
        assert_eq!(runtime.claims.len(), 1);
        assert_eq!(runtime.has_claim(verifier, key, hash), U256::ONE);
        assert_eq!(runtime.has_claim(verifier, key, U256::ZERO), U256::ZERO);
        assert_eq!(runtime.has_claim(verifier | (U256::ONE << 160), key, hash), U256::ZERO);
        assert_eq!(runtime.has_claim(verifier, key + U256::ONE, hash), U256::ZERO);
        assert_eq!(runtime.tx_param(U256::from(11), 77), Some(U256::from(77)));
    }

    #[test]
    fn proof_frame_data_length_counts_the_claim_and_proof() {
        let mut data = B256::repeat_byte(1).to_vec();
        data.extend_from_slice(&[0; 32]);
        data.extend_from_slice(&65u32.to_be_bytes());
        let proof = Frame { mode: FrameMode::Proof, data: data.into(), ..Default::default() };
        let body = Frame { data: alloc::vec![7; 3].into(), ..Default::default() };
        let runtime = FrameTransactionRuntime::new(
            Arc::new(TxEip8141 { frames: alloc::vec![proof, body], ..Default::default() }),
            B256::ZERO,
            U256::ZERO,
        );
        assert_eq!(runtime.param(U256::ZERO, U256::from(4)), Some(U256::from(64 + 65)));
        assert_eq!(runtime.param(U256::ONE, U256::from(4)), Some(U256::from(3)));
    }

    #[test]
    fn txparam_exposes_signed_fee_budget_and_rejects_removed_fee_selectors() {
        let mut tx = TxEip8141::default();
        tx.fees.max_priority_fee_per_gas = U256::from(7);
        tx.fees.max_fee = U256::MAX;
        let runtime = FrameTransactionRuntime::new(Arc::new(tx), B256::ZERO, U256::from(19));
        assert_eq!(runtime.tx_param(U256::from(3), 0), Some(U256::from(7)));
        assert_eq!(runtime.tx_param(U256::from(4), 0), Some(U256::MAX));
        for removed in [5, 6, 12, 13, 14, 15] {
            assert_eq!(runtime.tx_param(U256::from(removed), 0), None);
        }
        assert_eq!(runtime.tx_param(U256::from(7), 0), Some(U256::ZERO));
    }
}
