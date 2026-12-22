//! Integration tests for per-position fee growth tracking (issue #142).

use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, Env, Symbol};
use stellar_defi_toolkit::contracts::liquidity_pool::{LiquidityPool, PoolContractError};
use stellar_defi_toolkit::types::pool::FeeGrowth;

fn setup() -> (Env, Address, Address) {
    let env = Env::default();
    env.mock_all_auths();
    let id = env.register_contract(None, LiquidityPool);
    let provider = Address::generate(&env);
    env.as_contract(&id, || {
        LiquidityPool::initialize(
            env.clone(),
            Symbol::new(&env, "XLM"),
            Symbol::new(&env, "USDC"),
            30,
        )
    })
    .unwrap();
    (env, id, provider)
}

fn add(env: &Env, id: &Address, provider: &Address, a: u64, b: u64) -> u64 {
    env.as_contract(id, || {
        LiquidityPool::add_liquidity(env.clone(), provider.clone(), a, b)
    })
    .unwrap()
}

#[test]
fn fee_growth_global_tracks_both_tokens() {
    let (env, id, alice) = setup();
    add(&env, &id, &alice, 1_000_000, 1_000_000);

    let trader = Address::generate(&env);
    env.as_contract(&id, || {
        LiquidityPool::swap_a_for_b(env.clone(), trader.clone(), 10_000, 0)
    })
    .unwrap();
    env.as_contract(&id, || {
        LiquidityPool::swap_b_for_a(env.clone(), trader, 10_000, 0)
    })
    .unwrap();

    let growth = env.as_contract(&id, || LiquidityPool::fee_growth_global(env.clone()));
    assert!(growth.token_a > 0);
    assert!(growth.token_b > 0);
    assert_ne!(growth, FeeGrowth::zero());
}

#[test]
fn position_claim_resets_baseline() {
    let (env, id, alice) = setup();
    add(&env, &id, &alice, 1_000_000, 1_000_000);

    let trader = Address::generate(&env);
    env.as_contract(&id, || {
        LiquidityPool::swap_a_for_b(env.clone(), trader, 10_000, 0)
    })
    .unwrap();

    let claimed = env.as_contract(&id, || LiquidityPool::claim_fees(env.clone(), alice.clone()));
    assert_eq!(claimed, Ok((30, 0)));

    let after = env.as_contract(&id, || LiquidityPool::claimable_fees(env.clone(), alice.clone()));
    assert_eq!(after, (0, 0));

    let baseline = env.as_contract(&id, || {
        LiquidityPool::position_fee_growth(env.clone(), alice)
    });
    let global = env.as_contract(&id, || LiquidityPool::fee_growth_global(env.clone()));
    assert_eq!(baseline, global);
}

#[test]
fn positions_earn_only_after_joining() {
    let (env, id, alice) = setup();
    let bob = Address::generate(&env);
    add(&env, &id, &alice, 1_000_000, 1_000_000);

    let trader = Address::generate(&env);
    env.as_contract(&id, || {
        LiquidityPool::swap_a_for_b(env.clone(), trader, 10_000, 0)
    })
    .unwrap();

    // Bob deposits after the fee was accrued.
    add(&env, &id, &bob, 1_000_000, 1_000_000);

    let bob_fees = env.as_contract(&id, || LiquidityPool::claimable_fees(env.clone(), bob.clone()));
    assert_eq!(bob_fees, (0, 0));

    let alice_fees = env.as_contract(&id, || LiquidityPool::claimable_fees(env.clone(), alice));
    assert_eq!(alice_fees.0, 30);
}

#[test]
fn claim_without_position_fails() {
    let (env, id, _) = setup();
    let stranger = Address::generate(&env);
    let result = env.as_contract(&id, || LiquidityPool::claim_fees(env.clone(), stranger));
    assert_eq!(result, Err(PoolContractError::NoPosition));
}
