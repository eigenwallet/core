use super::*;
use ::bitcoin::Amount;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const BALANCE: Amount = Amount::from_sat(100_000);
const MAX_LOCK: (Amount, Amount) = (Amount::from_sat(99_000), Amount::from_sat(1_000));

const KNOWN: WalletFunds = WalletFunds {
    balance: Some(BALANCE),
    max_lock: Some(MAX_LOCK),
    is_sync_attempted: true,
};

const A_WHILE: Duration = Duration::from_secs(60);

#[tokio::test(start_paused = true)]
async fn funds_are_known_while_the_first_sync_hangs() {
    let (task, funds) = refresh_wallet_task(
        || async { Ok(MAX_LOCK) },
        || async { Ok(BALANCE) },
        std::future::pending::<Result<()>>,
    );
    let _task = AbortOnDropHandle::new(task);

    tokio::time::sleep(A_WHILE).await;

    assert_eq!(
        *funds.borrow(),
        WalletFunds {
            is_sync_attempted: false,
            ..KNOWN
        }
    );
}

#[tokio::test(start_paused = true)]
async fn balance_is_known_while_the_fee_estimate_fails() {
    let (task, funds) = refresh_wallet_task(
        || async { bail!("no fee estimate") },
        || async { Ok(BALANCE) },
        || async { Ok(()) },
    );
    let _task = AbortOnDropHandle::new(task);

    tokio::time::sleep(A_WHILE).await;

    assert_eq!(
        *funds.borrow(),
        WalletFunds {
            balance: Some(BALANCE),
            max_lock: None,
            is_sync_attempted: true,
        }
    );
}

#[tokio::test(start_paused = true)]
async fn empty_wallet_is_unknown_until_a_sync_succeeds() {
    let syncs = Arc::new(AtomicU64::new(0));
    let (task, mut funds) = refresh_wallet_task(
        || async { Ok((Amount::ZERO, MAX_LOCK.1)) },
        || async { Ok(Amount::ZERO) },
        move || {
            let failed = syncs.fetch_add(1, Ordering::SeqCst) < 3;
            async move {
                match failed {
                    true => bail!("no server"),
                    false => Ok(()),
                }
            }
        },
    );
    let _task = AbortOnDropHandle::new(task);

    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(funds.borrow_and_update().balance, None);

    funds.changed().await.unwrap();
    assert_eq!(funds.borrow().balance, Some(Amount::ZERO));
}

#[tokio::test(start_paused = true)]
async fn maximum_of_an_old_balance_is_withdrawn_after_a_deposit() {
    let balance = Arc::new(AtomicU64::new(BALANCE.to_sat()));
    let (task, mut funds) = refresh_wallet_task(
        {
            let balance = balance.clone();
            move || {
                let deposited = balance.load(Ordering::SeqCst) != BALANCE.to_sat();
                async move {
                    match deposited {
                        true => bail!("no fee estimate"),
                        false => Ok(MAX_LOCK),
                    }
                }
            }
        },
        {
            let balance = balance.clone();
            move || {
                let balance = Amount::from_sat(balance.load(Ordering::SeqCst));
                async move { Ok(balance) }
            }
        },
        || async { Ok(()) },
    );
    let _task = AbortOnDropHandle::new(task);

    tokio::time::sleep(A_WHILE).await;
    assert_eq!(*funds.borrow_and_update(), KNOWN);

    tokio::time::sleep(A_WHILE).await;
    assert!(!funds.has_changed().unwrap());

    balance.store(250_000, Ordering::SeqCst);
    tokio::time::sleep(A_WHILE).await;
    assert_eq!(
        *funds.borrow(),
        WalletFunds {
            balance: Some(Amount::from_sat(250_000)),
            max_lock: None,
            is_sync_attempted: true,
        }
    );
}

#[tokio::test(start_paused = true)]
async fn deposit_is_known_while_the_fee_estimate_hangs() {
    let balance = Arc::new(AtomicU64::new(0));
    let (task, funds) = refresh_wallet_task(
        std::future::pending::<Result<(Amount, Amount)>>,
        {
            let balance = balance.clone();
            move || {
                let balance = Amount::from_sat(balance.load(Ordering::SeqCst));
                async move { Ok(balance) }
            }
        },
        || async { Ok(()) },
    );
    let _task = AbortOnDropHandle::new(task);

    tokio::time::sleep(A_WHILE).await;
    assert_eq!(funds.borrow().balance, Some(Amount::ZERO));

    balance.store(BALANCE.to_sat(), Ordering::SeqCst);
    tokio::time::sleep(A_WHILE).await;
    assert_eq!(funds.borrow().balance, Some(BALANCE));
}

#[tokio::test(start_paused = true)]
async fn funds_that_were_spent_before_the_first_sync_are_withdrawn() {
    let balance = Arc::new(AtomicU64::new(BALANCE.to_sat()));
    let (task, funds) = refresh_wallet_task(
        || async { Ok(MAX_LOCK) },
        {
            let balance = balance.clone();
            move || {
                let balance = Amount::from_sat(balance.load(Ordering::SeqCst));
                async move { Ok(balance) }
            }
        },
        || async { bail!("no server") },
    );
    let _task = AbortOnDropHandle::new(task);

    tokio::time::sleep(A_WHILE).await;
    assert_eq!(*funds.borrow(), KNOWN);

    balance.store(0, Ordering::SeqCst);
    tokio::time::sleep(A_WHILE).await;
    assert_eq!(
        *funds.borrow(),
        WalletFunds {
            is_sync_attempted: true,
            ..WalletFunds::default()
        }
    );
}
