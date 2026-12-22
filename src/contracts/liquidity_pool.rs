//! Liquidity Pool contract implementation for Stellar DeFi Toolkit.
//!
//! Provides an automated market maker (AMM) for constant-product pools between
//! two tokens. Swaps charge a fee in basis points; fees are attributed to LP
//! positions with per-unit fee growth accounting (issue #142).
//!
//! ## Fee growth accounting
//!
//! The pool tracks `fee_growth_global`, the cumulative fees earned per unit of
//! liquidity since deployment (scaled by [`FEE_GROWTH_SCALE`]). Each position
//! stores the global value it last settled against, plus any fees already
//! checkpointed into its claimable balance.
//!
//! Unclaimed fees for a position are:
//!
//! ```text
//! liquidity * (fee_growth_global - position_baseline) / FEE_GROWTH_SCALE
//! ```
//!
//! The baseline is reset whenever the position changes (deposit, withdraw,
//! claim), so newly added liquidity never earns fees that accrued before it
//! was deposited, and claimed fees are never paid twice.
//!
//! This is the constant-product equivalent of `fee_growth_outside` in
//! concentrated-liquidity pools: this pool has no tick ranges, so the
//! position's last-settled snapshot is the only "outside" value it needs.
//!
//! ## Access control
//! The contract is permissionless. Every state-changing entry point calls
//! `require_auth()` on the acting `provider`/`user`.

use soroban_sdk::{contract, contracterror, contractimpl, contracttype, log, Address, Env, Symbol};

use crate::types::pool::FeeGrowth;

// ─── Errors ──────────────────────────────────────────────────────────────────

/// Errors returned by the liquidity pool contract.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum PoolContractError {
    /// `initialize` was called on a pool that already exists.
    AlreadyInitialized = 1,
    /// An entry point was called before `initialize`.
    NotInitialized = 2,
    /// An amount was zero, or the resulting LP tokens were zero.
    InvalidAmount = 3,
    /// The pool cannot cover the requested liquidity.
    InsufficientLiquidity = 4,
    /// A swap would return less than the caller's `min_out`.
    SlippageExceeded = 5,
    /// The caller owns no LP position.
    NoPosition = 6,
}

// ─── Storage ─────────────────────────────────────────────────────────────────

/// Storage keys for pool state.
#[contracttype]
#[derive(Clone)]
pub enum PoolDataKey {
    /// Token A symbol
    TokenA,
    /// Token B symbol
    TokenB,
    /// Swap fee in basis points
    FeeBps,
    /// Reserve of token A
    ReserveA,
    /// Reserve of token B
    ReserveB,
    /// Total LP tokens issued
    TotalLiquidity,
    /// Global cumulative fee growth
    FeeGrowthGlobal,
    /// LP tokens owned by an address
    LpBalance(Address),
    /// Position fee-growth baseline for an address
    FeeBaseline(Address),
    /// Fees checkpointed for an address, token A
    ClaimableA(Address),
    /// Fees checkpointed for an address, token B
    ClaimableB(Address),
    /// Initialization marker
    Initialized,
}

// ─── Contract ────────────────────────────────────────────────────────────────

/// Constant-product liquidity pool with per-position fee growth tracking.
#[contract]
pub struct LiquidityPool;

#[contractimpl]
impl LiquidityPool {
    /// Create the pool for `token_a`/`token_b` with `fee_bps` swap fees.
    pub fn initialize(
        env: Env,
        token_a: Symbol,
        token_b: Symbol,
        fee_bps: u32,
    ) -> Result<(), PoolContractError> {
        if env.storage().instance().has(&PoolDataKey::Initialized) {
            return Err(PoolContractError::AlreadyInitialized);
        }
        if fee_bps > 10_000 {
            return Err(PoolContractError::InvalidAmount);
        }

        env.storage().instance().set(&PoolDataKey::TokenA, &token_a);
        env.storage().instance().set(&PoolDataKey::TokenB, &token_b);
        env.storage().instance().set(&PoolDataKey::FeeBps, &fee_bps);
        env.storage().instance().set(&PoolDataKey::ReserveA, &0u64);
        env.storage().instance().set(&PoolDataKey::ReserveB, &0u64);
        env.storage()
            .instance()
            .set(&PoolDataKey::TotalLiquidity, &0u64);
        env.storage()
            .instance()
            .set(&PoolDataKey::FeeGrowthGlobal, &FeeGrowth::zero());
        env.storage().instance().set(&PoolDataKey::Initialized, &true);

        log!(&env, "LiquidityPool: initialized fee_bps={}", fee_bps);
        Ok(())
    }

    /// Add liquidity and mint LP tokens.
    ///
    /// Any fees earned by the existing position are checkpointed before the
    /// balance grows, so the new liquidity starts from the current fee growth.
    pub fn add_liquidity(
        env: Env,
        provider: Address,
        amount_a: u64,
        amount_b: u64,
    ) -> Result<u64, PoolContractError> {
        provider.require_auth();
        Self::require_initialized(&env)?;
        if amount_a == 0 || amount_b == 0 {
            return Err(PoolContractError::InvalidAmount);
        }

        let reserve_a = Self::reserve_a(&env);
        let reserve_b = Self::reserve_b(&env);
        let total_liq = Self::total_liquidity(&env);

        let lp_tokens = if total_liq == 0 {
            (amount_a.checked_mul(amount_b).unwrap_or(0) as f64).sqrt() as u64
        } else {
            let la = amount_a
                .checked_mul(total_liq)
                .ok_or(PoolContractError::InvalidAmount)?
                / reserve_a;
            let lb = amount_b
                .checked_mul(total_liq)
                .ok_or(PoolContractError::InvalidAmount)?
                / reserve_b;
            la.min(lb)
        };

        if lp_tokens == 0 {
            return Err(PoolContractError::InvalidAmount);
        }

        // Settle fees for the existing balance before it changes.
        Self::checkpoint(&env, &provider);

        Self::set_reserve_a(&env, reserve_a + amount_a);
        Self::set_reserve_b(&env, reserve_b + amount_b);
        Self::set_total_liquidity(&env, total_liq + lp_tokens);

        let prev = Self::lp_balance(&env, &provider);
        env.storage()
            .instance()
            .set(&PoolDataKey::LpBalance(provider.clone()), &(prev + lp_tokens));

        log!(
            &env,
            "LiquidityPool: add_liquidity provider={}, lp_tokens={}",
            provider,
            lp_tokens
        );
        Ok(lp_tokens)
    }

    /// Burn LP tokens and return the underlying assets.
    pub fn remove_liquidity(
        env: Env,
        provider: Address,
        lp_tokens: u64,
    ) -> Result<(u64, u64), PoolContractError> {
        provider.require_auth();
        Self::require_initialized(&env)?;
        if lp_tokens == 0 {
            return Err(PoolContractError::InvalidAmount);
        }

        let reserve_a = Self::reserve_a(&env);
        let reserve_b = Self::reserve_b(&env);
        let total_liq = Self::total_liquidity(&env);
        let balance = Self::lp_balance(&env, &provider);

        if lp_tokens > balance || lp_tokens > total_liq {
            return Err(PoolContractError::InsufficientLiquidity);
        }

        let amount_a = lp_tokens
            .checked_mul(reserve_a)
            .ok_or(PoolContractError::InvalidAmount)?
            / total_liq;
        let amount_b = lp_tokens
            .checked_mul(reserve_b)
            .ok_or(PoolContractError::InvalidAmount)?
            / total_liq;

        // Settle fees for the current balance before it shrinks.
        Self::checkpoint(&env, &provider);

        Self::set_reserve_a(&env, reserve_a - amount_a);
        Self::set_reserve_b(&env, reserve_b - amount_b);
        Self::set_total_liquidity(&env, total_liq - lp_tokens);
        env.storage().instance().set(
            &PoolDataKey::LpBalance(provider.clone()),
            &(balance - lp_tokens),
        );

        log!(
            &env,
            "LiquidityPool: remove_liquidity provider={}, amount_a={}, amount_b={}",
            provider,
            amount_a,
            amount_b
        );
        Ok((amount_a, amount_b))
    }

    /// Swap token A for token B, paying `min_out` at minimum.
    pub fn swap_a_for_b(
        env: Env,
        user: Address,
        amount_in: u64,
        min_out: u64,
    ) -> Result<u64, PoolContractError> {
        user.require_auth();
        Self::require_initialized(&env)?;
        if amount_in == 0 {
            return Err(PoolContractError::InvalidAmount);
        }

        let reserve_a = Self::reserve_a(&env);
        let reserve_b = Self::reserve_b(&env);
        let fee_bps = Self::fee_bps(&env);

        let (amount_out, fee) = Self::compute_swap(amount_in, reserve_a, reserve_b, fee_bps);
        if amount_out == 0 {
            return Err(PoolContractError::InsufficientLiquidity);
        }
        if amount_out < min_out {
            return Err(PoolContractError::SlippageExceeded);
        }

        Self::set_reserve_a(&env, reserve_a + amount_in);
        Self::set_reserve_b(&env, reserve_b - amount_out);
        Self::accrue_fees(&env, fee, 0);

        Ok(amount_out)
    }

    /// Swap token B for token A, paying `min_out` at minimum.
    pub fn swap_b_for_a(
        env: Env,
        user: Address,
        amount_in: u64,
        min_out: u64,
    ) -> Result<u64, PoolContractError> {
        user.require_auth();
        Self::require_initialized(&env)?;
        if amount_in == 0 {
            return Err(PoolContractError::InvalidAmount);
        }

        let reserve_a = Self::reserve_a(&env);
        let reserve_b = Self::reserve_b(&env);
        let fee_bps = Self::fee_bps(&env);

        let (amount_out, fee) = Self::compute_swap(amount_in, reserve_b, reserve_a, fee_bps);
        if amount_out == 0 {
            return Err(PoolContractError::InsufficientLiquidity);
        }
        if amount_out < min_out {
            return Err(PoolContractError::SlippageExceeded);
        }

        Self::set_reserve_b(&env, reserve_b + amount_in);
        Self::set_reserve_a(&env, reserve_a - amount_out);
        Self::accrue_fees(&env, 0, fee);

        Ok(amount_out)
    }

    /// Claim all fees earned by the caller's position.
    ///
    /// Fees accrued since the last settle are added to the position's
    /// claimable balance, paid out, and the growth baseline is reset. A second
    /// call with no intervening swaps returns `(0, 0)`.
    pub fn claim_fees(env: Env, provider: Address) -> Result<(u64, u64), PoolContractError> {
        provider.require_auth();
        Self::require_initialized(&env)?;

        let balance = Self::lp_balance(&env, &provider);
        if balance == 0 && Self::claimable_a(&env, &provider) == 0 {
            return Err(PoolContractError::NoPosition);
        }

        // Settle pending growth, then pay out and reset the baseline.
        Self::checkpoint(&env, &provider);
        let owed_a = Self::claimable_a(&env, &provider);
        let owed_b = Self::claimable_b(&env, &provider);
        env.storage()
            .instance()
            .set(&PoolDataKey::ClaimableA(provider.clone()), &0u64);
        env.storage()
            .instance()
            .set(&PoolDataKey::ClaimableB(provider.clone()), &0u64);

        log!(
            &env,
            "LiquidityPool: claim_fees provider={}, fee_a={}, fee_b={}",
            provider,
            owed_a,
            owed_b
        );
        Ok((owed_a, owed_b))
    }

    // ─── Views ───────────────────────────────────────────────────────────────

    /// LP tokens owned by `provider`.
    pub fn get_position(env: Env, provider: Address) -> u64 {
        Self::lp_balance(&env, &provider)
    }

    /// Fees `provider` can claim right now, without changing state.
    pub fn claimable_fees(env: Env, provider: Address) -> (u64, u64) {
        let balance = Self::lp_balance(&env, &provider);
        let baseline = Self::baseline(&env, &provider);
        let global = Self::global_fee_growth(&env);
        let (pending_a, pending_b) = global.delta_since(&baseline, balance);
        (
            Self::claimable_a(&env, &provider) + pending_a,
            Self::claimable_b(&env, &provider) + pending_b,
        )
    }

    /// Pool-wide cumulative fee growth.
    pub fn fee_growth_global(env: Env) -> FeeGrowth {
        Self::global_fee_growth(&env)
    }

    /// Growth baseline last recorded for `provider`.
    pub fn position_fee_growth(env: Env, provider: Address) -> FeeGrowth {
        Self::baseline(&env, &provider)
    }

    /// Current reserves and total liquidity.
    pub fn get_pool_state(env: Env) -> (u64, u64, u64, u32) {
        (
            Self::reserve_a(&env),
            Self::reserve_b(&env),
            Self::total_liquidity(&env),
            Self::fee_bps(&env),
        )
    }

    // ─── Internal helpers ────────────────────────────────────────────────────

    /// Move the caller's pending fee growth into the claimable balance and
    /// reset its baseline to the current global value.
    fn checkpoint(env: &Env, provider: &Address) {
        let balance = Self::lp_balance(env, provider);
        let global = Self::global_fee_growth(env);
        let baseline = Self::baseline(env, provider);
        let (pending_a, pending_b) = global.delta_since(&baseline, balance);

        if pending_a > 0 || pending_b > 0 {
            env.storage().instance().set(
                &PoolDataKey::ClaimableA(provider.clone()),
                &(Self::claimable_a(env, provider) + pending_a),
            );
            env.storage().instance().set(
                &PoolDataKey::ClaimableB(provider.clone()),
                &(Self::claimable_b(env, provider) + pending_b),
            );
        }
        env.storage()
            .instance()
            .set(&PoolDataKey::FeeBaseline(provider.clone()), &global);
    }

    /// Add swap fees to the global accumulator, attributed to current holders.
    fn accrue_fees(env: &Env, fee_a: u64, fee_b: u64) {
        if fee_a == 0 && fee_b == 0 {
            return;
        }
        let total_liq = Self::total_liquidity(env);
        if total_liq == 0 {
            return;
        }
        let mut global = Self::global_fee_growth(env);
        global.accrue(total_liq, fee_a, fee_b);
        env.storage()
            .instance()
            .set(&PoolDataKey::FeeGrowthGlobal, &global);
    }

    fn compute_swap(
        amount_in: u64,
        reserve_in: u64,
        reserve_out: u64,
        fee_bps: u32,
    ) -> (u64, u64) {
        if reserve_in == 0 || reserve_out == 0 {
            return (0, 0);
        }
        let fee = amount_in.saturating_mul(fee_bps as u64) / 10_000;
        let after_fee = amount_in - fee;
        let out = (reserve_out as u128)
            .saturating_mul(after_fee as u128)
            .checked_div(reserve_in as u128 + after_fee as u128)
            .unwrap_or(0) as u64;
        (out, fee)
    }

    fn require_initialized(env: &Env) -> Result<(), PoolContractError> {
        if env.storage().instance().has(&PoolDataKey::Initialized) {
            Ok(())
        } else {
            Err(PoolContractError::NotInitialized)
        }
    }

    fn lp_balance(env: &Env, provider: &Address) -> u64 {
        env.storage()
            .instance()
            .get(&PoolDataKey::LpBalance(provider.clone()))
            .unwrap_or(0)
    }

    fn baseline(env: &Env, provider: &Address) -> FeeGrowth {
        env.storage()
            .instance()
            .get(&PoolDataKey::FeeBaseline(provider.clone()))
            .unwrap_or_else(FeeGrowth::zero)
    }

    fn claimable_a(env: &Env, provider: &Address) -> u64 {
        env.storage()
            .instance()
            .get(&PoolDataKey::ClaimableA(provider.clone()))
            .unwrap_or(0)
    }

    fn claimable_b(env: &Env, provider: &Address) -> u64 {
        env.storage()
            .instance()
            .get(&PoolDataKey::ClaimableB(provider.clone()))
            .unwrap_or(0)
    }

    fn global_fee_growth(env: &Env) -> FeeGrowth {
        env.storage()
            .instance()
            .get(&PoolDataKey::FeeGrowthGlobal)
            .unwrap_or_else(FeeGrowth::zero)
    }

    fn reserve_a(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&PoolDataKey::ReserveA)
            .unwrap_or(0)
    }

    fn reserve_b(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&PoolDataKey::ReserveB)
            .unwrap_or(0)
    }

    fn set_reserve_a(env: &Env, value: u64) {
        env.storage().instance().set(&PoolDataKey::ReserveA, &value);
    }

    fn set_reserve_b(env: &Env, value: u64) {
        env.storage().instance().set(&PoolDataKey::ReserveB, &value);
    }

    fn total_liquidity(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&PoolDataKey::TotalLiquidity)
            .unwrap_or(0)
    }

    fn set_total_liquidity(env: &Env, value: u64) {
        env.storage()
            .instance()
            .set(&PoolDataKey::TotalLiquidity, &value);
    }

    fn fee_bps(env: &Env) -> u32 {
        env.storage()
            .instance()
            .get(&PoolDataKey::FeeBps)
            .unwrap_or(30)
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::pool::FEE_GROWTH_SCALE;
    use soroban_sdk::testutils::Address as _;

    fn register(env: &Env) -> Address {
        env.register_contract(None, LiquidityPool)
    }

    fn call<R>(env: &Env, id: &Address, f: impl FnOnce() -> R) -> R {
        env.as_contract(id, f)
    }

    fn setup(env: &Env) -> (Address, Address) {
        let id = register(env);
        let provider = Address::generate(env);
        call(env, &id, || {
            LiquidityPool::initialize(
                env.clone(),
                Symbol::new(env, "A"),
                Symbol::new(env, "B"),
                30,
            )
        })
        .unwrap();
        (id, provider)
    }

    #[test]
    fn initialize_twice_fails() {
        let env = Env::default();
        let (id, _) = setup(&env);
        let result = call(&env, &id, || {
            LiquidityPool::initialize(
                env.clone(),
                Symbol::new(&env, "A"),
                Symbol::new(&env, "B"),
                30,
            )
        });
        assert_eq!(result, Err(PoolContractError::AlreadyInitialized));
    }

    #[test]
    fn operations_before_initialize_fail() {
        let env = Env::default();
        env.mock_all_auths();
        let id = register(&env);
        let provider = Address::generate(&env);
        let result = call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), provider, 1_000, 1_000)
        });
        assert_eq!(result, Err(PoolContractError::NotInitialized));
    }

    #[test]
    fn first_liquidity_mints_sqrt() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, provider) = setup(&env);

        let lp = call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), provider.clone(), 1_000_000, 4_000_000)
        })
        .unwrap();
        assert_eq!(lp, 2_000_000); // sqrt(1e6 * 4e6)
        let stored = call(&env, &id, || {
            LiquidityPool::get_position(env.clone(), provider)
        });
        assert_eq!(stored, lp);
    }

    #[test]
    fn swap_accrues_global_fee_growth() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, provider) = setup(&env);
        let lp = call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), provider, 1_000_000, 1_000_000)
        })
        .unwrap();

        let before = call(&env, &id, || {
            LiquidityPool::fee_growth_global(env.clone())
        });
        assert_eq!(before, FeeGrowth::zero());

        let user = Address::generate(&env);
        call(&env, &id, || {
            LiquidityPool::swap_a_for_b(env.clone(), user, 10_000, 0)
        })
        .unwrap();

        let after = call(&env, &id, || {
            LiquidityPool::fee_growth_global(env.clone())
        });
        assert!(after.token_a > 0, "fee growth must accrue on token A");
        assert_eq!(after.token_b, 0);

        // Fee = 30 bps of 10_000 = 30, per unit of LP liquidity.
        let expected = (30u128 * FEE_GROWTH_SCALE) / lp as u128;
        assert_eq!(after.token_a, expected);
    }

    #[test]
    fn claim_resets_position_baseline() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, provider) = setup(&env);
        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), provider.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();

        let user = Address::generate(&env);
        call(&env, &id, || {
            LiquidityPool::swap_a_for_b(env.clone(), user, 10_000, 0)
        })
        .unwrap();

        let (fee_a, fee_b) = call(&env, &id, || {
            LiquidityPool::claim_fees(env.clone(), provider.clone())
        })
        .unwrap();
        assert_eq!(fee_a, 30, "sole LP earns the whole 30 fee");
        assert_eq!(fee_b, 0);

        // Baseline now equals global growth: nothing left to claim.
        let claimable = call(&env, &id, || {
            LiquidityPool::claimable_fees(env.clone(), provider.clone())
        });
        assert_eq!(claimable, (0, 0));

        let baseline = call(&env, &id, || {
            LiquidityPool::position_fee_growth(env.clone(), provider.clone())
        });
        let global = call(&env, &id, || {
            LiquidityPool::fee_growth_global(env.clone())
        });
        assert_eq!(baseline, global);

        // A caller with no position cannot claim.
        let stranger = Address::generate(&env);
        let result = call(&env, &id, || {
            LiquidityPool::claim_fees(env.clone(), stranger)
        });
        assert_eq!(result, Err(PoolContractError::NoPosition));
    }

    #[test]
    fn fees_split_pro_rata_between_lps() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, alice) = setup(&env);
        let bob = Address::generate(&env);

        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), alice.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();
        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), bob.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();

        let user = Address::generate(&env);
        call(&env, &id, || {
            LiquidityPool::swap_a_for_b(env.clone(), user.clone(), 10_000, 0)
        })
        .unwrap();
        call(&env, &id, || {
            LiquidityPool::swap_b_for_a(env.clone(), user, 10_000, 0)
        })
        .unwrap();

        let (alice_a, alice_b) = call(&env, &id, || {
            LiquidityPool::claim_fees(env.clone(), alice)
        })
        .unwrap();
        let (bob_a, bob_b) = call(&env, &id, || {
            LiquidityPool::claim_fees(env.clone(), bob)
        })
        .unwrap();

        // Each swap charged 30, split evenly: ~15 per LP per token.
        assert_eq!(alice_a, 15);
        assert_eq!(bob_a, 15);
        assert_eq!(alice_b, 15);
        assert_eq!(bob_b, 15);
    }

    #[test]
    fn late_lp_does_not_earn_earlier_fees() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, alice) = setup(&env);
        let bob = Address::generate(&env);

        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), alice.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();
        let user = Address::generate(&env);
        call(&env, &id, || {
            LiquidityPool::swap_a_for_b(env.clone(), user, 10_000, 0)
        })
        .unwrap();

        // Bob joins after the fee accrued.
        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), bob.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();

        let bob_claimable = call(&env, &id, || {
            LiquidityPool::claimable_fees(env.clone(), bob)
        });
        assert_eq!(bob_claimable, (0, 0), "new liquidity must start from the current growth");

        let (alice_a, _) = call(&env, &id, || {
            LiquidityPool::claimable_fees(env.clone(), alice)
        });
        assert_eq!(alice_a, 30);
    }

    #[test]
    fn add_liquidity_checkpoints_existing_fees() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, alice) = setup(&env);

        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), alice.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();
        let user = Address::generate(&env);
        call(&env, &id, || {
            LiquidityPool::swap_a_for_b(env.clone(), user, 10_000, 0)
        })
        .unwrap();

        // Topping up must not lose the fee Alice already earned.
        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), alice.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();

        let (fee_a, _) = call(&env, &id, || {
            LiquidityPool::claim_fees(env.clone(), alice)
        })
        .unwrap();
        assert_eq!(fee_a, 30);
    }

    #[test]
    fn removing_liquidity_keeps_earned_fees() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, alice) = setup(&env);

        let lp = call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), alice.clone(), 1_000_000, 1_000_000)
        })
        .unwrap();
        let user = Address::generate(&env);
        call(&env, &id, || {
            LiquidityPool::swap_a_for_b(env.clone(), user, 10_000, 0)
        })
        .unwrap();

        call(&env, &id, || {
            LiquidityPool::remove_liquidity(env.clone(), alice.clone(), lp)
        })
        .unwrap();

        let (fee_a, _) = call(&env, &id, || {
            LiquidityPool::claim_fees(env.clone(), alice)
        })
        .unwrap();
        assert_eq!(fee_a, 30);
    }

    #[test]
    fn swap_respects_slippage_limit() {
        let env = Env::default();
        env.mock_all_auths();
        let (id, provider) = setup(&env);
        call(&env, &id, || {
            LiquidityPool::add_liquidity(env.clone(), provider, 1_000_000, 1_000_000)
        })
        .unwrap();

        let user = Address::generate(&env);
        let result = call(&env, &id, || {
            LiquidityPool::swap_a_for_b(env.clone(), user, 10_000, 100_000)
        });
        assert_eq!(result, Err(PoolContractError::SlippageExceeded));
    }
}
