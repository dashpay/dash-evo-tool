//! Compare DET's quote to the pinned wallet's signed, unbroadcast transaction.

use super::tests::{backend_without_wallets, fund_account};
use super::{
    AssetLockFundingPool, ChildIndex, DetSigner, SecretPlaintext, TransactionBuilder,
    asset_lock_max_amount_from_pool, credit_output_payload,
};
use dash_sdk::dpp::dashcore::{Network, OutPoint, Transaction, Txid};
use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
use platform_wallet::{AssetLockFundingType, PlatformWallet};
use zeroize::Zeroizing;

const COINS: [(StandardAccountType, u8, u64); 2] = [
    (StandardAccountType::BIP44Account, 1, 400_000),
    (StandardAccountType::BIP32Account, 2, 800_000),
];
const FUNDING_TYPES: [AssetLockFundingType; 5] = [
    AssetLockFundingType::IdentityRegistration,
    AssetLockFundingType::IdentityTopUp,
    AssetLockFundingType::IdentityTopUpNotBound,
    AssetLockFundingType::AssetLockAddressTopUp,
    AssetLockFundingType::AssetLockShieldedAddressTopUp,
];

async fn fixture(
    coins: &[(StandardAccountType, u8, u64)],
) -> (
    tempfile::TempDir,
    std::sync::Arc<PlatformWallet>,
    Zeroizing<[u8; 64]>,
    AssetLockFundingPool,
) {
    let (dir, _context, backend) = backend_without_wallets().await;
    let seed = Zeroizing::new(crate::test_support::keys::seed());
    let seed_hash =
        crate::model::wallet::Wallet::new_from_seed(*seed, Network::Testnet, None, None)
            .expect("test wallet")
            .seed_hash();
    backend
        .register_wallet_from_seed(&seed_hash, &seed, None)
        .await
        .expect("register");
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, 0)
        .await
        .expect("identity accounts");
    backend
        .ensure_unbound_topup_funding_account(&seed_hash, &seed)
        .await
        .expect("unbound top-up account");
    let wallet = backend.resolve_wallet(&seed_hash).await.expect("wallet");
    for &(standard_account_type, byte, value) in coins {
        fund_account(
            &wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type,
            },
            byte,
            &[value],
        )
        .await;
    }
    let pool = current_pool(&wallet, backend.asset_lock_input_cap()).await;
    (dir, wallet, seed, pool)
}

async fn current_pool(wallet: &PlatformWallet, cap: usize) -> AssetLockFundingPool {
    let manager = wallet.wallet_manager().read().await;
    let (keys, info) = manager
        .get_wallet_and_info(&wallet.wallet_id())
        .expect("wallet state");
    AssetLockFundingPool::from_wallet(keys, &info.core_wallet, cap)
}

fn previous_outputs(tx: &Transaction) -> Vec<OutPoint> {
    let mut outputs: Vec<_> = tx.input.iter().map(|input| input.previous_output).collect();
    outputs.sort_unstable();
    outputs
}

fn quote(pool: &AssetLockFundingPool, amount: u64) -> (Vec<OutPoint>, u64) {
    let (quoted_tx, _) = pool
        .dry_build(TransactionBuilder::new().set_special_payload(credit_output_payload(amount)))
        .expect("unsigned quote build");
    (
        previous_outputs(&quoted_tx),
        pool.quote_fee_duffs(amount).expect("quoted fee"),
    )
}

// The miner receives input value less all normal outputs, including the lock
// burn. The same locked value appears again in the special payload.
fn assert_signed_quote(
    tx: &Transaction,
    quote: (Vec<OutPoint>, u64),
    amount: u64,
    expected_inputs: &[u8],
) -> u64 {
    assert!(tx.input.iter().all(|input| !input.script_sig.is_empty()));
    assert_eq!(quote.0, previous_outputs(tx));
    let mut expected = expected_inputs
        .iter()
        .map(|&byte| OutPoint::new(Txid::from_byte_array([byte; 32]), 0))
        .collect::<Vec<_>>();
    expected.sort_unstable();
    assert_eq!(previous_outputs(tx), expected);
    let payload = tx
        .special_transaction_payload
        .clone()
        .expect("special payload")
        .to_asset_lock_payload()
        .expect("asset lock");
    assert_eq!(payload.credit_outputs.len(), 1);
    assert_eq!(payload.credit_outputs[0].value, amount);
    let input_value: u64 = COINS
        .iter()
        .filter(|(_, byte, _)| expected_inputs.contains(byte))
        .map(|(_, _, amount)| amount)
        .sum();
    let actual_fee = input_value - tx.output.iter().map(|output| output.value).sum::<u64>();
    assert_eq!(quote.1, actual_fee);
    actual_fee
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_lock_quote_max_matches_the_signed_wallet_boundary() {
    for funding_type in FUNDING_TYPES {
        let coins = [
            COINS[0],
            COINS[1],
            (StandardAccountType::BIP44Account, 3, 1),
        ];
        let (_dir, wallet, seed, pool) = fixture(&coins).await;
        let max = asset_lock_max_amount_from_pool(&pool).expect("pooled Max");
        let signer = DetSigner::from_held(SecretPlaintext::HdSeed(&seed), Network::Testnet);
        let manager = wallet.asset_locks();
        // This build-only method calls build_asset_lock_transaction_with_funding
        // with the upstream exact-amount semantics, funding sources and fee rate.
        let error = manager
            .build_asset_lock_transaction(max + 1, 0, funding_type, 0, &signer)
            .await
            .expect_err("one duff beyond the displayed Max must fail");
        assert!(
            matches!(
                error,
                platform_wallet::error::PlatformWalletError::AssetLockInsufficientFunds { .. }
            ),
            "{funding_type:?}: {error}"
        );
        let preview = quote(&pool, max);
        let (tx, _) = manager
            .build_asset_lock_transaction(max, 0, funding_type, 0, &signer)
            .await
            .unwrap_or_else(|e| panic!("quoted Max must build for {funding_type:?}: {e}"));
        let fee = assert_signed_quote(&tx, preview, max, &[1, 2]);
        assert_eq!(
            max + fee,
            COINS.iter().map(|(_, _, amount)| amount).sum::<u64>()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_lock_quote_matches_signed_inputs_and_fee_with_and_without_change() {
    for funding_type in FUNDING_TYPES {
        // Both account families fund the larger lock. The smaller lock is paid
        // by the BIP32 coin alone, with its remaining value folded into the fee.
        for (amount, expected_inputs, expected_outputs) in
            [(900_000, &[1, 2][..], 2), (775_000, &[2][..], 1)]
        {
            let (_dir, wallet, seed, pool) = fixture(&COINS).await;
            let preview = quote(&pool, amount);
            let signer = DetSigner::from_held(SecretPlaintext::HdSeed(&seed), Network::Testnet);
            let (tx, _) = wallet
                .asset_locks()
                .build_asset_lock_transaction(amount, 0, funding_type, 0, &signer)
                .await
                .expect("signed asset lock");
            assert_eq!(
                tx.output.len(),
                expected_outputs,
                "{funding_type:?} at {amount}"
            );
            assert_signed_quote(&tx, preview, amount, expected_inputs);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_lock_quote_reports_the_same_input_limit_as_the_signed_builder() {
    use platform_wallet::error::PlatformWalletError;

    let (_dir, wallet, seed, initial_pool) = fixture(&COINS).await;
    let cap = initial_pool.max_inputs;
    // The requested amount exceeds the value of even the largest cap inputs.
    // The extra confirmed coin covers the fee when all coins are available.
    let coin = 10_000_000;
    fund_account(
        &wallet,
        AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        },
        3,
        &vec![coin; cap + 1],
    )
    .await;
    let pool = current_pool(&wallet, cap).await;
    let amount = coin * cap as u64 + 1;
    let quoted = pool.quote_fee_duffs(amount).expect_err("over-cap quote");
    let signer = DetSigner::from_held(SecretPlaintext::HdSeed(&seed), Network::Testnet);
    let actual = wallet
        .asset_locks()
        .build_asset_lock_transaction(
            amount,
            0,
            AssetLockFundingType::IdentityRegistration,
            0,
            &signer,
        )
        .await
        .expect_err("over-cap build");
    let PlatformWalletError::AssetLockTooManyInputs { count, max, .. } = actual else {
        panic!("unexpected builder error: {actual}");
    };
    assert!(count > cap);
    assert_eq!(max, cap);
    assert!(
        matches!(quoted, super::BuilderError::TooManyInputs {count: quoted_count, max: quoted_max} if (quoted_count, quoted_max) == (count, max)),
        "{quoted}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asset_lock_quote_identity_deposit_minimum_matches_the_signed_builder() {
    use crate::model::fee_estimation::estimate_asset_lock_core_fee_duffs;
    use platform_wallet::error::PlatformWalletError;

    let amount = 1_200_000;
    for funding_type in [
        AssetLockFundingType::IdentityRegistration,
        AssetLockFundingType::IdentityTopUp,
    ] {
        for inputs in [1, 2] {
            let quoted_fee = estimate_asset_lock_core_fee_duffs(inputs);
            for short_by in [1, 0] {
                let deposit = amount + quoted_fee - short_by;
                let mut payments = vec![deposit / inputs as u64; inputs];
                payments[0] += deposit % inputs as u64;
                let (_dir, wallet, seed, _) = fixture(&[]).await;
                fund_account(
                    &wallet,
                    AccountType::Standard {
                        index: ChildIndex::ZERO,
                        standard_account_type: StandardAccountType::BIP44Account,
                    },
                    4,
                    &payments,
                )
                .await;
                let signer = DetSigner::from_held(SecretPlaintext::HdSeed(&seed), Network::Testnet);
                let result = wallet
                    .asset_locks()
                    .build_asset_lock_transaction(amount, 0, funding_type, 0, &signer)
                    .await;
                if short_by == 1 {
                    assert!(
                        matches!(
                            result,
                            Err(PlatformWalletError::AssetLockInsufficientFunds { .. })
                        ),
                        "one duff below {funding_type:?} deposit for {inputs} inputs: {result:?}"
                    );
                } else {
                    let (tx, _) = result.expect("the exact displayed deposit must fund the lock");
                    assert_eq!(tx.input.len(), inputs);
                    let [burn] = tx.output.as_slice() else {
                        panic!("the minimum deposit must leave no change")
                    };
                    assert!(burn.script_pubkey.is_op_return());
                    assert_eq!(burn.value, amount);
                    assert_eq!(deposit - burn.value, quoted_fee);
                }
            }
        }
    }
}
