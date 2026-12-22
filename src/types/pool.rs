//! Liquidity pool related type definitions

use serde::{Deserialize, Serialize};
use soroban_sdk::{contracttype, Address};

/// Scale applied to cumulative fee growth so integer division keeps precision.
pub const FEE_GROWTH_SCALE: u128 = 1u128 << 64;

/// Cumulative fees earned per unit of liquidity, scaled by
/// [`FEE_GROWTH_SCALE`].
///
/// The pool keeps one instance of this type as the global accumulator and one
/// per LP position as the position's last-settled baseline. A position's
/// unclaimed fees are `liquidity * (global - baseline) / FEE_GROWTH_SCALE`.
#[contracttype]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeeGrowth {
    /// Fees accrued in token A, per unit of liquidity
    pub token_a: u128,
    /// Fees accrued in token B, per unit of liquidity
    pub token_b: u128,
}

impl FeeGrowth {
    /// A zeroed accumulator, used before the first fee accrues.
    pub const fn zero() -> Self {
        Self {
            token_a: 0,
            token_b: 0,
        }
    }

    /// Fees earned by `liquidity` units since the `baseline` was recorded.
    ///
    /// Rounds each side up by less than one unit so a position never loses the
    /// last fraction of a unit to integer division.
    pub fn delta_since(&self, baseline: &FeeGrowth, liquidity: u64) -> (u64, u64) {
        let a = self.token_a.saturating_sub(baseline.token_a);
        let b = self.token_b.saturating_sub(baseline.token_b);
        (
            Self::div_ceil((liquidity as u128).saturating_mul(a), FEE_GROWTH_SCALE) as u64,
            Self::div_ceil((liquidity as u128).saturating_mul(b), FEE_GROWTH_SCALE) as u64,
        )
    }

    fn div_ceil(numerator: u128, denominator: u128) -> u128 {
        if numerator == 0 {
            0
        } else {
            (numerator - 1) / denominator + 1
        }
    }

    /// Add `fee` earned by `liquidity` units to the accumulator.
    pub fn accrue(&mut self, liquidity: u64, fee_a: u64, fee_b: u64) {
        if liquidity == 0 {
            return;
        }
        self.token_a = self.token_a.saturating_add(
            (fee_a as u128).saturating_mul(FEE_GROWTH_SCALE) / liquidity as u128,
        );
        self.token_b = self.token_b.saturating_add(
            (fee_b as u128).saturating_mul(FEE_GROWTH_SCALE) / liquidity as u128,
        );
    }
}

/// Liquidity pool information
#[derive(Debug, Clone)]
pub struct PoolInfo {
    /// Token A contract address
    pub token_a: String,
    /// Token B contract address
    pub token_b: String,
    /// Reserve of token A
    pub reserve_a: u64,
    /// Reserve of token B
    pub reserve_b: u64,
    /// Total liquidity tokens
    pub total_liquidity: u64,
    /// Fee percentage in basis points (e.g., 30 = 0.3%)
    pub fee_percentage: u32,
    /// Flash loan fee in basis points (e.g., 9 = 0.09%)
    pub flash_loan_fee_bps: u32,
    /// Price oracle contract address
    pub oracle_address: Option<Address>,
    /// Whether the pool is in emergency mode
    pub is_emergency_mode: bool,
}

/// Liquidity position for a user
#[derive(Debug, Clone)]
pub struct LiquidityPosition {
    /// User address
    pub user: Address,
    /// Amount of liquidity tokens
    pub liquidity_tokens: u64,
    /// Share percentage of the pool
    pub share_percentage: f64,
}

/// Swap parameters
#[derive(Debug, Clone)]
pub struct SwapParams {
    /// Input token contract address
    pub token_in: String,
    /// Output token contract address
    pub token_out: String,
    /// Amount to swap in
    pub amount_in: u64,
    /// Minimum amount out (slippage protection)
    pub min_amount_out: u64,
    /// Recipient address
    pub recipient: Address,
    /// Deadline timestamp
    pub deadline: u64,
}

/// Swap result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapResult {
    /// Amount received
    pub amount_out: u64,
    /// Fee paid
    pub fee_amount: u64,
    /// Price impact percentage
    pub price_impact: f64,
    /// Transaction hash
    pub tx_hash: String,
}

/// Add liquidity parameters
#[derive(Debug, Clone)]
pub struct AddLiquidityParams {
    /// Token A contract address
    pub token_a: String,
    /// Token B contract address
    pub token_b: String,
    /// Amount of token A to add
    pub amount_a: u64,
    /// Amount of token B to add
    pub amount_b: u64,
    /// Minimum amount of token A (slippage protection)
    pub min_amount_a: u64,
    /// Minimum amount of token B (slippage protection)
    pub min_amount_b: u64,
    /// Recipient address
    pub recipient: Address,
    /// Deadline timestamp
    pub deadline: u64,
}

/// Add liquidity result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddLiquidityResult {
    /// Amount of liquidity tokens received
    pub liquidity_tokens: u64,
    /// Amount of token A actually used
    pub amount_a_used: u64,
    /// Amount of token B actually used
    pub amount_b_used: u64,
    /// Transaction hash
    pub tx_hash: String,
}

/// Remove liquidity parameters
#[derive(Debug, Clone)]
pub struct RemoveLiquidityParams {
    /// Token A contract address
    pub token_a: String,
    /// Token B contract address
    pub token_b: String,
    /// Amount of liquidity tokens to remove
    pub liquidity_tokens: u64,
    /// Minimum amount of token A (slippage protection)
    pub min_amount_a: u64,
    /// Minimum amount of token B (slippage protection)
    pub min_amount_b: u64,
    /// Recipient address
    pub recipient: Address,
    /// Deadline timestamp
    pub deadline: u64,
}

/// Remove liquidity result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveLiquidityResult {
    /// Amount of token A received
    pub amount_a: u64,
    /// Amount of token B received
    pub amount_b: u64,
    /// Transaction hash
    pub tx_hash: String,
}

/// Pool statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolStats {
    /// Pool contract address
    pub pool_address: String,
    /// Total volume in the last 24 hours
    pub volume_24h: u64,
    /// Total fees collected in the last 24 hours
    pub fees_24h: u64,
    /// Annual percentage yield for liquidity providers
    pub apr: f64,
    /// Total value locked in the pool
    pub tvl: u64,
    /// Number of liquidity providers
    pub lp_count: u32,
    /// Current price of token A in terms of token B
    pub price_a_to_b: f64,
    /// Current price of token B in terms of token A
    pub price_b_to_a: f64,
}

/// Pool event types
#[derive(Debug, Clone)]
pub enum PoolEvent {
    /// Liquidity added event
    LiquidityAdded(AddLiquidityEvent),
    /// Liquidity removed event
    LiquidityRemoved(RemoveLiquidityEvent),
    /// Swap executed event
    SwapExecuted(SwapEvent),
}

/// Liquidity added event
#[derive(Debug, Clone)]
pub struct AddLiquidityEvent {
    /// Provider address
    pub provider: Address,
    /// Amount of token A added
    pub amount_a: u64,
    /// Amount of token B added
    pub amount_b: u64,
    /// Liquidity tokens received
    pub liquidity_tokens: u64,
    /// Transaction hash
    pub tx_hash: String,
    /// Block number
    pub block_number: u64,
    /// Timestamp
    pub timestamp: u64,
}

/// Liquidity removed event
#[derive(Debug, Clone)]
pub struct RemoveLiquidityEvent {
    /// Provider address
    pub provider: Address,
    /// Amount of token A received
    pub amount_a: u64,
    /// Amount of token B received
    pub amount_b: u64,
    /// Liquidity tokens burned
    pub liquidity_tokens: u64,
    /// Transaction hash
    pub tx_hash: String,
    /// Block number
    pub block_number: u64,
    /// Timestamp
    pub timestamp: u64,
}

/// Swap executed event
#[derive(Debug, Clone)]
pub struct SwapEvent {
    /// Swapper address
    pub swapper: Address,
    /// Token in contract address
    pub token_in: String,
    /// Token out contract address
    pub token_out: String,
    /// Amount in
    pub amount_in: u64,
    /// Amount out
    pub amount_out: u64,
    /// Fee paid
    pub fee_amount: u64,
    /// Transaction hash
    pub tx_hash: String,
    /// Block number
    pub block_number: u64,
    /// Timestamp
    pub timestamp: u64,
}

impl Default for PoolInfo {
    fn default() -> Self {
        Self {
            token_a: String::new(),
            token_b: String::new(),
            reserve_a: 0,
            reserve_b: 0,
            total_liquidity: 0,
            fee_percentage: 30, // 0.3% standard fee
            flash_loan_fee_bps: 9, // 0.09% default flash loan fee
            oracle_address: None,
            is_emergency_mode: false,
        }
    }
}

impl PoolInfo {
    /// Create new pool info
    pub fn new(token_a: String, token_b: String, fee_percentage: u32) -> Self {
        Self {
            token_a,
            token_b,
            reserve_a: 0,
            reserve_b: 0,
            total_liquidity: 0,
            fee_percentage,
            flash_loan_fee_bps: 9,
            oracle_address: None,
            is_emergency_mode: false,
        }
    }

    /// Get the current price of token A in terms of token B
    pub fn get_price_a_to_b(&self) -> f64 {
        if self.reserve_a == 0 {
            return 0.0;
        }
        self.reserve_b as f64 / self.reserve_a as f64
    }

    /// Get the current price of token B in terms of token A
    pub fn get_price_b_to_a(&self) -> f64 {
        if self.reserve_b == 0 {
            return 0.0;
        }
        self.reserve_a as f64 / self.reserve_b as f64
    }

    /// Check if the pool has liquidity
    pub fn has_liquidity(&self) -> bool {
        self.reserve_a > 0 && self.reserve_b > 0
    }

    /// Get total value locked (TVL) - simplified calculation
    pub fn get_tvl(&self, price_a_usd: f64, price_b_usd: f64) -> f64 {
        let value_a = self.reserve_a as f64 * price_a_usd;
        let value_b = self.reserve_b as f64 * price_b_usd;
        value_a + value_b
    }
}
