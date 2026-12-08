//! Static frame validation, nonce domains, and first-error ordering before database access.

mod common;

use alloy_consensus::TxEip8141;
use alloy_eips::eip8141::{EXPIRY_DATA_LENGTH, EXPIRY_VERIFIER, Frame, FrameLimits, FrameMode};
use alloy_primitives::{Address, B256, U256};
use common::{BODY, FailingDatabase, SENDER, recovered};
use evm2::{
    BaseEvmTypes, Evm, EvmFeatures, ExecutionConfig, Precompiles, SpecId, Version,
    env::BlockEnvExt,
    ethereum::{eip8141::FrameGas, ethereum_tx_registry},
    evm::Db,
    registry::{FrameTransactionError, HandlerError},
};
use p256::ecdsa::{
    Signature as P256Signature, SigningKey as P256SigningKey, signature::hazmat::PrehashSigner,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn frame(mode: FrameMode, target: Address, flags: u8) -> Frame {
    Frame { flags, ..common::frame(mode, target) }
}

fn payload() -> TxEip8141 {
    common::payload(vec![frame(FrameMode::Verify, SENDER, 3), frame(FrameMode::Sender, BODY, 0)])
}

fn evm(version: Version, block: BlockEnvExt) -> (Evm<'static, BaseEvmTypes>, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let evm = Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(SpecId::BOGOTA, version),
        SpecId::BOGOTA,
        block,
        ethereum_tx_registry(SpecId::BOGOTA),
        Db::new(FailingDatabase(reads.clone(), "validation performed a database read")),
        Precompiles::base(SpecId::BOGOTA),
    );
    (evm, reads)
}

const fn invalid(reason: FrameTransactionError) -> HandlerError {
    HandlerError::InvalidFrameTransaction(reason)
}

fn blob_hash() -> B256 {
    let mut hash = B256::ZERO;
    hash[0] = 1;
    hash
}

fn assert_static_error(name: &str, tx: TxEip8141, expected: HandlerError) {
    assert_static_error_with_env(
        name,
        tx,
        Version::new(SpecId::BOGOTA),
        BlockEnvExt::default(),
        expected,
    );
}

fn assert_static_error_with_env(
    name: &str,
    tx: TxEip8141,
    version: Version,
    block: BlockEnvExt,
    expected: HandlerError,
) {
    for entry in ["validate", "execute", "prefix"] {
        if entry == "prefix" && tx.frames.is_empty() {
            continue;
        }
        let (mut evm, reads) = evm(version, block.clone());
        let tx = recovered(tx.clone());
        let error = match entry {
            "validate" => evm.validate_tx(&tx).unwrap_err(),
            "execute" => evm.transact(&tx).unwrap_err(),
            _ => evm.validate_frame_prefix(&tx, 1).unwrap_err(),
        };
        assert_eq!(error, expected, "{name}, entry={entry}");
        assert_eq!(reads.load(Ordering::Relaxed), 0, "{name}, entry={entry}");
        assert!(evm.logs().is_empty());
    }
}

#[test]
fn malformed_frame_structure_and_nonce_schemas_are_rejected_without_reads() {
    type Case = (&'static str, fn(&mut TxEip8141), FrameTransactionError);
    let cases: &[Case] = &[
        ("no frames", |tx| tx.frames.clear(), FrameTransactionError::InvalidFrameCount),
        (
            "65 frames",
            |tx| tx.frames.resize(65, frame(FrameMode::Default, BODY, 0)),
            FrameTransactionError::InvalidFrameCount,
        ),
        (
            "assert suffix",
            |tx| tx.frames[0].mode = FrameMode::Assert,
            FrameTransactionError::AssertionsNotActive,
        ),
        (
            "reserved flags",
            |tx| tx.frames[1].flags = 0x80,
            FrameTransactionError::ReservedFrameFlag,
        ),
        (
            "verify value",
            |tx| tx.frames[0].value = U256::from(1),
            FrameTransactionError::ValueTransferNotAllowed,
        ),
        (
            "default value",
            |tx| {
                tx.frames[1].mode = FrameMode::Default;
                tx.frames[1].value = U256::from(1);
            },
            FrameTransactionError::ValueTransferNotAllowed,
        ),
        (
            "approval target",
            |tx| tx.frames[1].flags = 2,
            FrameTransactionError::InvalidExecutionApprovalTarget,
        ),
        ("verify atomic", |tx| tx.frames[0].flags |= 4, FrameTransactionError::AtomicVerify),
        ("atomic end", |tx| tx.frames[1].flags = 4, FrameTransactionError::InvalidAtomicBatchEnd),
        (
            "atomic before verify",
            |tx| {
                tx.frames[1].flags = 4;
                tx.frames.push(frame(FrameMode::Verify, SENDER, 0));
            },
            FrameTransactionError::InvalidAtomicBatchEnd,
        ),
        (
            "atomic approval",
            |tx| {
                tx.frames[1].flags = 5;
                tx.frames.push(frame(FrameMode::Sender, BODY, 0));
            },
            FrameTransactionError::AtomicBatchApproval,
        ),
        (
            "atomic successor approval",
            |tx| {
                tx.frames[1].flags = 4;
                tx.frames.push(frame(FrameMode::Default, BODY, 1));
            },
            FrameTransactionError::AtomicBatchApproval,
        ),
        (
            "atomic assert successor",
            |tx| {
                tx.frames[1].flags = 4;
                tx.frames.push(frame(FrameMode::Assert, BODY, 0));
            },
            FrameTransactionError::AssertionsNotActive,
        ),
        (
            "assert atomic",
            |tx| {
                tx.frames[1].mode = FrameMode::Assert;
                tx.frames[1].flags = 4;
            },
            FrameTransactionError::AssertionsNotActive,
        ),
        (
            "expiry fields",
            |tx| tx.frames.push(frame(FrameMode::Verify, EXPIRY_VERIFIER, 0)),
            FrameTransactionError::MalformedExpiryVerifier,
        ),
        (
            "expiry repeated",
            |tx| {
                let expiry = valid_expiry();
                tx.frames.extend([expiry.clone(), expiry]);
            },
            FrameTransactionError::MultipleExpiryVerifiers,
        ),
        (
            "expiry approval flags",
            |tx| {
                let mut expiry = valid_expiry();
                expiry.flags = 1;
                tx.frames.push(expiry);
            },
            FrameTransactionError::MalformedExpiryVerifier,
        ),
        (
            "expiry short data",
            |tx| {
                let mut expiry = valid_expiry();
                expiry.data = vec![0; EXPIRY_DATA_LENGTH - 1].into();
                tx.frames.push(expiry);
            },
            FrameTransactionError::MalformedExpiryVerifier,
        ),
        (
            "expiry long data",
            |tx| {
                let mut expiry = valid_expiry();
                expiry.data = vec![0; EXPIRY_DATA_LENGTH + 1].into();
                tx.frames.push(expiry);
            },
            FrameTransactionError::MalformedExpiryVerifier,
        ),
        (
            "expiry state budget",
            |tx| {
                let mut expiry = valid_expiry();
                expiry.limits.state = 1;
                tx.frames.push(expiry);
            },
            FrameTransactionError::MalformedExpiryVerifier,
        ),
        (
            "assert value",
            |tx| {
                tx.frames[1].mode = FrameMode::Assert;
                tx.frames[1].value = U256::from(1);
            },
            FrameTransactionError::AssertionsNotActive,
        ),
        (
            "17 nonce keys",
            |tx| tx.nonce_keys = Some((1..=17).map(U256::from).collect()),
            FrameTransactionError::NoncePayloadMismatch,
        ),
        (
            "duplicate keys",
            |tx| tx.nonce_keys = Some(vec![U256::from(1), U256::from(1)]),
            FrameTransactionError::NoncePayloadMismatch,
        ),
        (
            "descending keys",
            |tx| tx.nonce_keys = Some(vec![U256::from(2), U256::from(1)]),
            FrameTransactionError::NoncePayloadMismatch,
        ),
    ];
    for &(name, mutate, reason) in cases {
        let mut tx = payload();
        mutate(&mut tx);
        assert_static_error(name, tx, invalid(reason));
    }
    let mut tx = payload();
    tx.nonce = u64::MAX;
    assert_static_error("sequence overflow", tx, HandlerError::NonceOverflow);
    let mut tx = payload();
    tx.frames[1].limits.execution = u64::MAX;
    assert_static_error(
        "execution sum overflow",
        tx,
        invalid(FrameTransactionError::PaymentOverflow),
    );
    let mut tx = payload();
    tx.frames[1].limits.state = u64::MAX;
    assert_static_error("state sum overflow", tx, invalid(FrameTransactionError::PaymentOverflow));
    let mut tx = payload();
    tx.frames[0].limits.state = 0;
    tx.frames[1].limits.state = u64::MAX - 100_000;
    assert_static_error(
        "combined reservation overflow",
        tx,
        invalid(FrameTransactionError::PaymentOverflow),
    );
}

#[test]
fn proof_structure_is_validated_before_account_or_nonce_reads() {
    for case in 0..6 {
        let mut tx = payload();
        let mut proof = common::proof(BODY, B256::repeat_byte(1), B256::ZERO, &[]);
        match case {
            0 => proof.data = vec![1; 63].into(),
            1 => proof.data = vec![0; 64].into(),
            2 => proof.limits.state = 1,
            3 => proof.value = U256::ONE,
            4 => proof.flags = 8,
            _ => {}
        }
        if case == 5 {
            tx.frames.push(proof);
        } else {
            tx.frames.insert(0, proof);
        }
        assert_static_error(
            "proof structure before state",
            tx,
            invalid(if case == 4 {
                FrameTransactionError::ReservedFrameFlag
            } else {
                FrameTransactionError::InvalidProofFrame
            }),
        );
    }
}

#[test]
fn resource_fee_and_blob_validation_precedes_database_reads() {
    type Case = (&'static str, fn(&mut TxEip8141, &mut Version, &mut BlockEnvExt), HandlerError);
    let version = Version::new(SpecId::BOGOTA);
    let gas = FrameGas::calculate(&payload(), &version).unwrap();
    let cases: &[Case] = &[
        (
            "active execution cap",
            |tx, version, _| {
                version.tx_gas_limit_cap = FrameGas::calculate(tx, version).unwrap().execution - 1;
            },
            HandlerError::TxGasLimitGreaterThanCap {
                gas_limit: gas.execution,
                cap: gas.execution - 1,
            },
        ),
        (
            "independent block dimensions",
            |_, _, block| block.gas_limit = U256::from(1),
            HandlerError::GasLimitMoreThanBlock {
                gas_limit: gas.execution.max(gas.state),
                block_gas_limit: U256::from(1),
            },
        ),
        ("chain", |tx, _, _| tx.chain_id = 2, HandlerError::InvalidChainId { expected: 1, got: 2 }),
        (
            "base-fee budget",
            |_, _, block| block.basefee = U256::from(10),
            HandlerError::FrameFeeBudgetTooLow {
                required: U256::from(gas.maximum) * U256::from(10),
                got: payload().fees.max_fee,
            },
        ),
        (
            "blob count",
            |tx, version, _| {
                tx.blob_versioned_hashes = vec![blob_hash(); version.max_blobs_per_tx + 1];
                tx.fees.max_fee = U256::MAX;
            },
            HandlerError::TooManyBlobs {
                have: version.max_blobs_per_tx + 1,
                max: version.max_blobs_per_tx,
            },
        ),
        (
            "blob version",
            |tx, _, _| {
                tx.blob_versioned_hashes.push(B256::ZERO);
                tx.fees.max_fee = U256::MAX;
            },
            HandlerError::BlobVersionNotSupported,
        ),
        (
            "blob base-fee budget",
            |tx, _, block| {
                tx.blob_versioned_hashes.push(blob_hash());
                tx.fees.max_fee = U256::from(2 * 131_072 - 1);
                block.blob_basefee = U256::from(2);
            },
            HandlerError::FrameFeeBudgetTooLow {
                required: U256::from(2 * 131_072),
                got: U256::from(2 * 131_072 - 1),
            },
        ),
        (
            "base-fee charge overflow",
            |tx, _, block| {
                tx.fees.max_fee = U256::MAX;
                block.basefee = U256::MAX;
            },
            invalid(FrameTransactionError::BaseFeeOverflow),
        ),
        (
            "blob charge overflow",
            |tx, _, block| {
                tx.blob_versioned_hashes.push(blob_hash());
                tx.fees.max_fee = U256::MAX;
                block.blob_basefee = U256::MAX;
            },
            invalid(FrameTransactionError::BaseFeeOverflow),
        ),
    ];
    for (name, prepare, expected) in cases {
        let mut tx = payload();
        let mut version = version;
        let mut block = BlockEnvExt::default();
        prepare(&mut tx, &mut version, &mut block);
        assert_static_error_with_env(name, tx, version, block, expected.clone());
    }
}

#[test]
fn frame_transaction_total_gas_cap_includes_state_gas() {
    let version = Version::new(SpecId::BOGOTA);
    let (cap, execution_cap) = version.tx_gas_caps();
    let mut tx = payload();
    let gas = FrameGas::calculate(&tx, &version).unwrap();
    assert!(gas.execution < execution_cap);
    tx.frames[1].limits.state += cap - gas.maximum;
    let block = BlockEnvExt { gas_limit: U256::from(cap + 1), ..Default::default() };
    let (mut evm, reads) = evm(version, block);
    assert!(matches!(evm.validate_tx(&recovered(tx.clone())), Err(HandlerError::Database(_))));
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    tx.frames[1].limits.state += 1;
    assert_eq!(
        evm.validate_tx(&recovered(tx)),
        Err(HandlerError::TxGasLimitGreaterThanCap { gas_limit: cap + 1, cap })
    );
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn competing_errors_follow_static_preparation_order_and_valid_payload_reaches_db() {
    let mut tx = payload();
    tx.frames.clear();
    tx.nonce_keys = Some((1..=17).map(U256::from).collect());
    assert_static_error(
        "nonce keys before frame count",
        tx,
        invalid(FrameTransactionError::TooManyNonceKeys),
    );
    let mut tx = payload();
    tx.frames[1].flags = 0x80;
    tx.nonce_keys = Some((1..=17).map(U256::from).collect());
    assert_static_error(
        "nonce keys before structure",
        tx,
        invalid(FrameTransactionError::TooManyNonceKeys),
    );
    let mut tx = payload();
    tx.nonce_keys = Some((1..=17).map(U256::from).collect());
    tx.nonce = u64::MAX;
    assert_static_error(
        "keys before sequence",
        tx,
        invalid(FrameTransactionError::TooManyNonceKeys),
    );
    let mut tx = payload();
    tx.nonce = u64::MAX;
    tx.frames[1].limits.execution = u64::MAX;
    assert_static_error(
        "gas arithmetic before sequence",
        tx,
        invalid(FrameTransactionError::PaymentOverflow),
    );
    let mut tx = payload();
    tx.chain_id = 2;
    tx.fees.max_priority_fee_per_gas = U256::from(1);
    assert_static_error(
        "chain before priority",
        tx,
        HandlerError::InvalidChainId { expected: 1, got: 2 },
    );
    let mut tx = payload();
    tx.chain_id = 2;
    tx.frames.insert(0, Frame { mode: FrameMode::Proof, ..Default::default() });
    assert_static_error(
        "chain before signature shape",
        tx,
        HandlerError::InvalidChainId { expected: 1, got: 2 },
    );
    let (mut evm, reads) = evm(Version::new(SpecId::BOGOTA), BlockEnvExt::default());
    assert!(
        matches!(evm.validate_tx(&recovered(payload())), Err(HandlerError::Database(error)) if error.is_fatal())
    );
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn activation_and_signature_placeholder_controls_do_not_relax_static_shape() {
    let reads = Arc::new(AtomicUsize::new(0));
    let mut inactive = Evm::<BaseEvmTypes>::new(
        SpecId::AMSTERDAM,
        BlockEnvExt::default(),
        ethereum_tx_registry(SpecId::BOGOTA),
        Db::new(FailingDatabase(reads.clone(), "validation performed a database read")),
        Precompiles::base(SpecId::AMSTERDAM),
    );
    assert_eq!(
        inactive.validate_tx(&recovered(payload())).unwrap_err(),
        HandlerError::UnsupportedTransactionType(6)
    );
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    for (feature, mode, error) in [
        (EvmFeatures::EIP8141, FrameMode::Sender, HandlerError::UnsupportedTransactionType(6)),
        (
            EvmFeatures::EIP7906,
            FrameMode::Assert,
            invalid(FrameTransactionError::AssertionsNotActive),
        ),
    ] {
        let mut version = Version::new(SpecId::BOGOTA);
        version.features.remove(feature);
        let (mut evm, reads) = evm(version, BlockEnvExt::default());
        let mut tx = payload();
        tx.frames[1] = frame(mode, BODY, 0);
        assert_eq!(evm.validate_tx(&recovered(tx)).unwrap_err(), error);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }
    let mut version = Version::new(SpecId::BOGOTA);
    version.features.insert(EvmFeatures::FRAME_PROOF_PLACEHOLDERS);
    let (mut evm, reads) = evm(version, BlockEnvExt::default());
    let mut tx = payload();
    tx.frames.insert(
        0,
        common::proof(
            alloy_eips::eip8141::SECP256K1_VERIFIER,
            B256::repeat_byte(1),
            B256::ZERO,
            &[],
        ),
    );
    assert!(matches!(evm.validate_tx(&recovered(tx.clone())), Err(HandlerError::Database(_))));
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    tx.frames[0].flags = 8;
    assert_eq!(
        evm.validate_tx(&recovered(tx)).unwrap_err(),
        invalid(FrameTransactionError::ReservedFrameFlag)
    );
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn valid_structure_boundaries_reach_database_validation() {
    type Case = (&'static str, fn(&mut TxEip8141, &mut Version));
    let cases: &[Case] = &[
        ("baseline", |_, _| {}),
        ("one frame", |tx, _| tx.frames.truncate(1)),
        ("64 frames", |tx, _| tx.frames.resize(64, frame(FrameMode::Sender, BODY, 0))),
        ("implicit sender approval target", |tx, _| tx.frames[0].target = Default::default()),
        ("last incrementable sequence", |tx, _| tx.nonce = u64::MAX - 1),
        ("zero frame budgets", |tx, _| tx.frames[1].limits = FrameLimits::default()),
        ("constrained expiry", |tx, _| tx.frames.push(valid_expiry())),
        ("maximum blob count", |tx, version| {
            tx.blob_versioned_hashes = vec![blob_hash(); version.max_blobs_per_tx];
            tx.fees.max_fee = U256::MAX;
        }),
        ("maximum aggregate budget", |tx, _| tx.fees.max_fee = U256::MAX),
        ("maximum priority with zero budget", |tx, _| tx.fees.max_priority_fee_per_gas = U256::MAX),
    ];
    for (name, prepare) in cases {
        let mut tx = payload();
        let mut version = Version::new(SpecId::BOGOTA);
        prepare(&mut tx, &mut version);
        let (mut evm, reads) = evm(version, BlockEnvExt::default());
        assert!(
            matches!(evm.validate_tx(&recovered(tx)), Err(HandlerError::Database(error)) if error.is_fatal()),
            "{name}"
        );
        assert_eq!(reads.load(Ordering::Relaxed), 1, "{name}");
    }
}

#[test]
fn native_p256_verifier_authenticates_the_key_message_and_proof() {
    let key = P256SigningKey::from_slice(&[3; 32]).unwrap();
    let message = B256::repeat_byte(0x77);
    let signature: P256Signature = key.sign_prehash(message.as_slice()).unwrap();
    let signature = signature.normalize_s();
    let public = key.verifying_key().to_sec1_point(false);
    let signer = Address::from_raw_public_key(&public.as_bytes()[1..]);
    let mut input = signer.into_word().to_vec();
    input.extend_from_slice(message.as_slice());
    input.extend_from_slice(signature.to_bytes().as_slice());
    input.extend_from_slice(&public.as_bytes()[1..]);
    let mut gas = evm2::interpreter::GasTracker::new_isolated(7000, 0);
    assert!(evm2::precompiles::frame_verifiers::p256(&input, &mut gas).is_ok());
    assert_eq!(gas.remaining(), 100);
    input[0] = 1;
    let mut gas = evm2::interpreter::GasTracker::new_isolated(7000, 0);
    assert!(evm2::precompiles::frame_verifiers::p256(&input, &mut gas).is_err());
    assert_eq!(gas.remaining(), 0);
}

#[test]
fn prefix_bounds_are_checked_before_payload_preparation_or_database_access() {
    for (tx, boundary) in [
        (payload(), 0),
        (payload(), 3),
        (
            {
                let mut tx = payload();
                tx.frames.clear();
                tx
            },
            1,
        ),
    ] {
        let (mut evm, reads) = evm(Version::new(SpecId::BOGOTA), BlockEnvExt::default());
        assert_eq!(
            evm.validate_frame_prefix(&recovered(tx), boundary).unwrap_err(),
            invalid(FrameTransactionError::PrefixOutOfBounds)
        );
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }
}

fn valid_expiry() -> Frame {
    let mut expiry = frame(FrameMode::Verify, EXPIRY_VERIFIER, 0);
    expiry.limits.state = 0;
    expiry.data = vec![0; EXPIRY_DATA_LENGTH].into();
    expiry
}

#[test]
fn frame_environment_errors_follow_validation_order() {
    let version = Version::new(SpecId::BOGOTA);
    let mut tx = payload();
    tx.chain_id = 2;
    tx.frames[1].limits.execution = u64::MAX;
    assert_static_error(
        "chain before gas arithmetic",
        tx,
        HandlerError::InvalidChainId { expected: 1, got: 2 },
    );

    let mut tx = payload();
    tx.nonce = u64::MAX;
    tx.nonce_keys = None;
    assert_static_error("sequence before nonce schema", tx, HandlerError::NonceOverflow);

    let mut tx = payload();
    tx.frames[0].mode = FrameMode::Assert;
    tx.frames[1].flags = 0x80;
    assert_static_error(
        "reserved flags before assertion suffix",
        tx,
        invalid(FrameTransactionError::ReservedFrameFlag),
    );

    let mut tx = payload();
    tx.frames[1].mode = FrameMode::Assert;
    tx.frames[1].flags = 4;
    tx.frames[1].value = U256::from(1);
    assert_static_error(
        "value before assertion atomic flag",
        tx,
        invalid(FrameTransactionError::ValueTransferNotAllowed),
    );

    let mut tx = payload();
    tx.frames[1].flags = 0x80;
    let gas = FrameGas::calculate(&tx, &version).unwrap();
    let mut capped = version;
    capped.tx_gas_limit_cap = gas.execution - 1;
    assert_static_error_with_env(
        "cap before frame flags",
        tx,
        capped,
        BlockEnvExt::default(),
        HandlerError::TxGasLimitGreaterThanCap { gas_limit: gas.execution, cap: gas.execution - 1 },
    );

    let mut tx = payload();
    tx.blob_versioned_hashes = vec![B256::ZERO; version.max_blobs_per_tx + 1];
    tx.fees.max_fee = U256::MAX;
    tx.nonce = u64::MAX;
    tx.frames[1].flags = 0x80;
    assert_static_error(
        "blob version before count and nonce",
        tx.clone(),
        HandlerError::BlobVersionNotSupported,
    );
    tx.blob_versioned_hashes.fill(blob_hash());
    assert_static_error(
        "blob count before nonce and structure",
        tx,
        HandlerError::TooManyBlobs {
            have: version.max_blobs_per_tx + 1,
            max: version.max_blobs_per_tx,
        },
    );

    for blobs in [false, true] {
        let mut tx = payload();
        tx.nonce = u64::MAX;
        tx.frames[1].flags = 0x80;
        tx.frames.insert(0, Frame { mode: FrameMode::Proof, ..Default::default() });
        if blobs {
            tx.blob_versioned_hashes = vec![B256::ZERO; version.max_blobs_per_tx + 1];
        }
        let block = BlockEnvExt {
            basefee: U256::from(1),
            blob_basefee: U256::from(2),
            ..Default::default()
        };
        let gas = FrameGas::calculate(&tx, &version).unwrap();
        let required =
            U256::from(gas.maximum) + U256::from(tx.blob_versioned_hashes.len() * 131_072 * 2);
        assert_static_error_with_env(
            "fee before blobs, nonce, cap and structure",
            tx,
            capped,
            block,
            HandlerError::FrameFeeBudgetTooLow { required, got: U256::ZERO },
        );
    }
}

#[test]
fn frame_fee_boundary_includes_blob_reservations() {
    let version = Version::new(SpecId::BOGOTA);
    for keyed in [false] {
        for blobs in [false, true] {
            let mut tx = payload();
            if keyed {
                tx.nonce_keys = Some(vec![U256::from(1)]);
            }
            if blobs {
                tx.blob_versioned_hashes.push(blob_hash());
            }
            let gas = FrameGas::calculate(&tx, &version).unwrap();
            let required =
                U256::from(gas.maximum) + U256::from(tx.blob_versioned_hashes.len() * 131_072 * 2);
            let block = BlockEnvExt {
                basefee: U256::from(1),
                blob_basefee: U256::from(2),
                ..Default::default()
            };
            tx.fees.max_fee = required - U256::from(1);
            assert_static_error_with_env(
                "one wei short",
                tx.clone(),
                version,
                block.clone(),
                HandlerError::FrameFeeBudgetTooLow { required, got: tx.fees.max_fee },
            );
            tx.fees.max_fee = required;
            for entry in ["validate", "execute", "prefix"] {
                let (mut evm, reads) = evm(version, block.clone());
                let tx = recovered(tx.clone());
                let error = match entry {
                    "validate" => evm.validate_tx(&tx).unwrap_err(),
                    "execute" => evm.transact(&tx).unwrap_err(),
                    _ => evm.validate_frame_prefix(&tx, 1).unwrap_err(),
                };
                assert!(
                    matches!(error, HandlerError::Database(_)),
                    "keyed={keyed}, blobs={blobs}, entry={entry}: {error}"
                );
                assert_eq!(reads.load(Ordering::Relaxed), 1);
            }
        }
    }
}

#[test]
fn invalid_native_claims_are_rejected_before_any_prefix_state_access() {
    for target in [
        alloy_eips::eip8141::SECP256K1_VERIFIER,
        alloy_eips::eip8141::P256_VERIFIER,
        alloy_eips::eip8141::LEANSPHINCS_VERIFIER,
    ] {
        let mut tx = payload();
        tx.frames.insert(0, common::proof(target, B256::repeat_byte(1), B256::ZERO, &[0; 65]));
        let (mut evm, reads) = evm(Version::new(SpecId::BOGOTA), BlockEnvExt::default());
        assert_eq!(
            evm.validate_frame_prefix(&recovered(tx), 2).unwrap_err(),
            invalid(FrameTransactionError::ProofFrameFailed)
        );
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }
}
