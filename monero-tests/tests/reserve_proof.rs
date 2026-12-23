use monero_harness::Cli;
use monero_sys::WalletHandle;
use monero_wallet_ng::reserve_proof::{
    InvalidReserveProof, Reserve, ReserveProofError, check_reserve_proof,
};
use testcontainers::Container;

const ONE_XMR: u64 = 1_000_000_000_000;

type TestSetup<'a> = (
    WalletHandle,
    u64,
    monero_address::MoneroAddress,
    WalletHandle,
    Container<'a, monero_harness::image::Monerod>,
    Vec<Container<'a, monero_harness::image::MoneroWalletRpc>>,
);

async fn setup(cli: &Cli) -> anyhow::Result<TestSetup<'_>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            "info,test=debug,monero_harness=debug,monero_sys=trace,reserve_proof=trace",
        )
        .try_init()
        .ok();

    let wallets = vec!["alice", "bob"];
    let (monero, container, wallet_containers) =
        monero_harness::Monero::new_with_sync_specified(cli, wallets, false).await?;

    monero.init_and_start_miner().await?;

    let miner = monero.wallet("miner")?;
    let alice = monero.wallet("alice")?;
    let bob = monero.wallet("bob")?;

    // Fund alice's wallet
    miner.sweep(&alice.address().await?).await?;
    monero.generate_blocks().await?;
    alice.refresh().await?;

    let alice_balance = alice.balance().await?;
    assert!(alice_balance > 0, "Alice should have received funds");

    let alice_address = alice.address().await?;
    let alice_wallet = alice.wallet().clone();
    let bob_wallet = bob.wallet().clone();

    Ok((
        alice_wallet,
        alice_balance,
        alice_address,
        bob_wallet,
        container,
        wallet_containers,
    ))
}

#[tokio::test]
async fn reserve_proof_full_balance() -> anyhow::Result<()> {
    let cli = Cli::default();
    let (alice_wallet, _, alice_address, bob_wallet, _c, _wc) = setup(&cli).await?;

    let message = "test reserve proof";

    // Alice generates a reserve proof for the full balance
    let proof = alice_wallet.get_reserve_proof(0, None, message).await?;

    assert!(!proof.is_empty(), "Proof should not be empty");

    // Bob verifies Alice's proof
    let status = bob_wallet
        .check_reserve_proof(&alice_address, message, &proof)
        .await?;

    assert!(status.good, "Reserve proof should be valid");
    assert!(status.total.as_pico() > 0, "Total should be non-zero");

    Ok(())
}

#[tokio::test]
async fn reserve_proof_specific_amount() -> anyhow::Result<()> {
    let cli = Cli::default();
    let (alice_wallet, alice_balance, alice_address, bob_wallet, _c, _wc) = setup(&cli).await?;

    let message = "proving specific amount";

    // Alice generates a reserve proof for a specific amount (half of balance)
    let prove_amount = monero_oxide_ext::Amount::from_pico(alice_balance / 2);
    let proof = alice_wallet
        .get_reserve_proof(0, Some(prove_amount), message)
        .await?;

    assert!(!proof.is_empty(), "Proof should not be empty");

    // Bob verifies Alice's proof
    let status = bob_wallet
        .check_reserve_proof(&alice_address, message, &proof)
        .await?;

    assert!(status.good, "Reserve proof should be valid");
    assert!(
        status.total >= prove_amount,
        "Total should be at least the proven amount"
    );

    Ok(())
}

#[tokio::test]
async fn reserve_proof_wrong_message() -> anyhow::Result<()> {
    let cli = Cli::default();
    let (alice_wallet, _, alice_address, bob_wallet, _c, _wc) = setup(&cli).await?;

    // Alice generates proof with one message
    let proof = alice_wallet
        .get_reserve_proof(0, None, "original message")
        .await?;

    // Bob verifies with a different message - should fail
    let status = bob_wallet
        .check_reserve_proof(&alice_address, "wrong message", &proof)
        .await?;

    assert!(
        !status.good,
        "Reserve proof should be invalid with wrong message"
    );

    Ok(())
}

#[tokio::test]
async fn reserve_proof_invalid_signature() -> anyhow::Result<()> {
    let cli = Cli::default();
    let (_, _, alice_address, bob_wallet, _c, _wc) = setup(&cli).await?;

    // Bob tries to verify a garbage proof string
    let result = bob_wallet
        .check_reserve_proof(&alice_address, "some message", "not_a_valid_proof_string")
        .await;

    assert!(
        result.is_err() || !result.unwrap().good,
        "Invalid proof should fail verification"
    );

    Ok(())
}

#[tokio::test]
async fn oxide_verifier_accepts_wallet2_proofs_and_rejects_manipulated_ones() -> anyhow::Result<()>
{
    let cli = Cli::default();
    let (monero, _c, _wc) =
        monero_harness::Monero::new_with_sync_specified(&cli, vec!["alice"], false).await?;
    monero.init_and_start_miner().await?;
    let miner = monero.wallet("miner")?;
    let alice = monero.wallet("alice")?;

    let subaddress = {
        alice.create_subaddress(0, "sub").await?;
        alice.address_at(0, 1).await?
    };
    let address = alice.address().await?;
    miner.transfer(&address, 3 * ONE_XMR).await?;
    miner.transfer(&subaddress, 2 * ONE_XMR).await?;
    monero.monerod().stop_miner().await;
    monero.generate_blocks().await?;
    alice.refresh().await?;

    let node = monero.monerod().client();
    let proof = alice.wallet().get_reserve_proof(0, None, "maker").await?;

    let reserve = check_reserve_proof(node, &address, "maker", &proof).await?;
    assert_eq!(
        reserve,
        Reserve {
            total: 5 * ONE_XMR,
            spent: 0
        }
    );

    let invalid = |result: Result<Reserve, ReserveProofError>| match result {
        Err(ReserveProofError::Invalid(reason)) => reason,
        other => panic!("Expected an invalid proof but got {other:?}"),
    };

    assert_eq!(
        invalid(check_reserve_proof(node, &address, "other maker", &proof).await),
        InvalidReserveProof::SpendKeySignature
    );
    assert_eq!(
        invalid(check_reserve_proof(node, &miner.address().await?, "maker", &proof).await),
        InvalidReserveProof::SpendKeySignature
    );
    assert_eq!(
        invalid(
            check_reserve_proof(node, &address, "maker", &list_first_output_twice(&proof)).await
        ),
        InvalidReserveProof::DuplicateOutput
    );

    alice.sweep(&miner.address().await?).await?;
    let in_pool = check_reserve_proof(node, &address, "maker", &proof).await?;
    assert_eq!(in_pool.unspent(), 0);
    monero.generate_blocks().await?;
    let confirmed = check_reserve_proof(node, &address, "maker", &proof).await?;
    assert_eq!(
        confirmed,
        Reserve {
            total: 5 * ONE_XMR,
            spent: 5 * ONE_XMR
        }
    );

    Ok(())
}

fn list_first_output_twice(proof: &str) -> String {
    const HEADER: &str = "ReserveProofV2";
    let bytes = monero_base58::decode(proof.strip_prefix(HEADER).unwrap()).unwrap();
    let entry_length = 1 + 32 + 1 + 32 + 32 + 64 + 64;
    let (count, entries) = bytes.split_first().unwrap();
    let manipulated = [&[count + 1], &entries[..entry_length], entries].concat();

    format!("{HEADER}{}", monero_base58::encode(&manipulated))
}
