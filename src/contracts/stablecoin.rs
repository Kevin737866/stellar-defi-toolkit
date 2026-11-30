//! Decentralized Stablecoin Contract for Stellar DeFi Toolkit
//!
//! Implements an over-collateralized stablecoin pegged to USD using Soroban smart contracts.
//! This contract follows SEP-41 standards and includes advanced stability mechanisms.
//!
//! ## Features
//! - SEP-41 compliant token implementation
//! - Over-collateralized minting with multiple collateral types
//! - Dynamic collateral ratio adjustments
//! - Stability pool for liquidation protection
//! - Oracle integration for price feeds
//! - Governance controls for parameter management
//! - Market-driven stability fee auctions
//! - Emergency shutdown functionality
//!
//! ## Access Control
//! - **Admin**: `add_collateral`, `pause`, `unpause`, `emergency_shutdown`,
//!   `set_minting_fee`, `set_redemption_fee` — gated by a broken `require_admin()`
//!   (compares the contract's own address, not the caller). See
//!   `docs/ACCESS_CONTROL_MATRIX.md`.
//! - **Keeper**: `liquidate` — intended for any external liquidator, no auth check.
//! - **User**: `mint`, `redeem`, `deposit_stability_pool`, `withdraw_stability_pool` —
//!   none of these call `require_auth()` on the acting address (`to`/`from`/`depositor`).
//! - **Auction**: `configure_fee_auction` requires `admin.require_auth()` against the
//!   stored admin; `bid_stability_fee` requires `bidder.require_auth()`. `start_fee_auction`
//!   and `settle_fee_auction` are permissionless keepers.

use soroban_sdk::{contract, contractimpl, Address, Env, Map, String as SorobanString, Symbol, Vec, unwrap::UnwrapOptimized};
use soroban_sdk::{contract, contractimpl, contracttype, Address, Env, String, Symbol, Vec, Map, unwrap::UnwrapOptimized};
use soroban_token_sdk::{Token, TokenInterface};
use crate::contracts::oracle_manager::OracleManagerContractClient;
use crate::types::{
    stablecoin::{Auction, AuctionKind, CollateralInfo, CollateralType, VaultPosition, StabilityPoolInfo, OraclePrice},
    token::TokenInfo,
};

// ─── Constants ───────────────────────────────────────────────────────────────

/// Minimum collateral ratio (110%)
const MIN_COLLATERAL_RATIO: u64 = 11000;
/// Maximum collateral ratio (500%)
const MAX_COLLATERAL_RATIO: u64 = 50000;
/// Default collateral ratio (150%)
const DEFAULT_COLLATERAL_RATIO: u64 = 15000;
/// Stability pool reward rate (5% annually)
const STABILITY_REWARD_RATE_BPS: u32 = 500;
/// Liquidation penalty (10%)
const LIQUIDATION_PENALTY_BPS: u32 = 1000;
/// Minimum debt per vault (100 stablecoins)
const MIN_DEBT: u64 = 100_000_000; // 100 USD with 7 decimals
/// Maximum debt per vault (10,000 stablecoins)
const MAX_DEBT: u64 = 10_000_000_000; // 10,000 USD with 7 decimals
const SURPLUS_AUCTION_THRESHOLD: u64 = 100_000_000;
const MIN_AUCTION_BID: u64 = 1_000_000;
const AUCTION_DURATION: u64 = 60 * 60;

/// Stability fee applied before the first auction settles (5%)
const DEFAULT_STABILITY_FEE_BPS: u32 = 500;
/// Absolute hard cap on any stability fee (100%)
const MAX_STABILITY_FEE_BPS: u32 = 10_000;
// ─── Storage Keys ─────────────────────────────────────────────────────────────

const ADMIN: Symbol = Symbol::short("ADMIN");
const PAUSED: Symbol = Symbol::short("PAUSED");
const TOTAL_SUPPLY: Symbol = Symbol::short("TSUPPLY");
const TOTAL_COLLATERAL: Symbol = Symbol::short("TCOLLAT");
const STABILITY_POOL: Symbol = Symbol::short("STABPOOL");
const ORACLE: Symbol = Symbol::short("ORACLE");
const COLLATERALS: Symbol = Symbol::short("COLLATLS");
const VAULTS: Symbol = Symbol::short("VAULTS");
const MINTING_FEE_BPS: Symbol = Symbol::short("MFEE");
const REDEMPTION_FEE_BPS: Symbol = Symbol::short("RFEE");
const FEE_SURPLUS: Symbol = Symbol::short("FSURPLUS");
const BAD_DEBT: Symbol = Symbol::short("BADDEBT");
const INSURANCE_FUND: Symbol = Symbol::short("INSURANCE");
const SURPLUS_AUCTION: Symbol = Symbol::short("SURAUCT");
const DEBT_AUCTION: Symbol = Symbol::short("DEBTAUCT");
const FEE_AUCTION_CONFIG: Symbol = Symbol::short("FACONF");
const ACTIVE_FEE_AUCTION: Symbol = Symbol::short("FEAUCT");
const FEE_AUCTION_HISTORY: Symbol = Symbol::short("FAHIST");
const NEXT_AUCTION_ID: Symbol = Symbol::short("FANEXT");
const STABILITY_FEE_BPS: Symbol = Symbol::short("SFEE");
const FEE_PERIOD_END: Symbol = Symbol::short("SFEEND");
const TREASURY_PROCEEDS: Symbol = Symbol::short("TPROCDS");

// ─── Auction Types ────────────────────────────────────────────────────────────

/// Bounds and timing for stability fee auctions.
#[derive(Clone, Debug)]
#[contracttype]
pub struct FeeAuctionConfig {
    /// Account credited with the winning bid proceeds
    pub treasury: Address,
    /// Lowest fee rate that may be bid, in basis points
    pub min_fee_bps: u32,
    /// Highest fee rate that may be bid, in basis points
    pub max_fee_bps: u32,
    /// How long an auction stays open, in seconds
    pub auction_duration: u64,
    /// How long the winning rate stays in effect, in seconds
    pub fee_period: u64,
    /// Smallest accepted bid
    pub minimum_bid: u64,
}

/// A single stability fee auction and its current best bid.
#[derive(Clone, Debug)]
#[contracttype]
pub struct StabilityFeeAuction {
    /// Unique auction identifier
    pub auction_id: u64,
    /// Current highest bidder, or `None` before the first bid
    pub bidder: Option<Address>,
    /// Stability fee proposed by the current highest bidder, in basis points
    pub fee_bps: u32,
    /// Amount of the current highest bid
    pub bid_amount: u64,
    /// When the auction opened
    pub start_time: u64,
    /// When the auction closes
    pub end_time: u64,
    /// Whether the auction has been settled
    pub settled: bool,
}

// ─── Stablecoin Contract ─────────────────────────────────────────────────────

/// Over-collateralized stablecoin contract
#[contract]
pub struct StablecoinContract;

#[contractimpl]
impl StablecoinContract {
    /// Initialize the stablecoin contract
    /// 
    /// # Arguments
    /// * `admin` - Admin address for governance
    /// * `name` - Token name (e.g., "Stable USD")
    /// * `symbol` - Token symbol (e.g., "SUSD")
    /// * `oracle` - Price oracle contract address
    pub fn initialize(
        env: Env,
        admin: Address,
        name: SorobanString,
        symbol: SorobanString,
        oracle: Address,
    ) {
        if env.storage().instance().has(&ADMIN) {
            panic!("Already initialized");
        }

        env.storage().instance().set(&ADMIN, &admin);
        env.storage().instance().set(&PAUSED, &false);
        env.storage().instance().set(&TOTAL_SUPPLY, &0u64);
        env.storage().instance().set(&TOTAL_COLLATERAL, &0u64);
        env.storage().instance().set(&ORACLE, &oracle);
        env.storage().instance().set(&MINTING_FEE_BPS, &50u32); // 0.5%
        env.storage().instance().set(&REDEMPTION_FEE_BPS, &50u32); // 0.5%
        env.storage().instance().set(&FEE_SURPLUS, &0u64);
        env.storage().instance().set(&BAD_DEBT, &0u64);
        env.storage().instance().set(&INSURANCE_FUND, &0u64);

        // Initialize the stability fee auction state. A conservative default rate
        // stays in force until the first auction settles.
        env.storage().instance().set(&STABILITY_FEE_BPS, &DEFAULT_STABILITY_FEE_BPS);
        env.storage().instance().set(&FEE_PERIOD_END, &0u64);
        env.storage().instance().set(&NEXT_AUCTION_ID, &1u64);
        env.storage().instance().set(&TREASURY_PROCEEDS, &0u64);
        env.storage().instance().set(
            &FEE_AUCTION_HISTORY,
            &Map::<u64, StabilityFeeAuction>::new(&env),
        );

        // Initialize stability pool
        let stability_pool = StabilityPoolInfo {
            total_deposits: 0,
            reward_per_share: 0,
            last_update: env.ledger().timestamp(),
        };
        env.storage().instance().set(&STABILITY_POOL, &stability_pool);

        // Initialize empty collaterals map
        let collaterals: Map<Address, CollateralInfo> = Map::new(&env);
        env.storage().instance().set(&COLLATERALS, &collaterals);

        // Initialize empty vaults map
        let vaults: Map<Address, VaultPosition> = Map::new(&env);
        env.storage().instance().set(&VAULTS, &vaults);
    }

    /// Mint stablecoins against collateral
    /// 
    /// # Arguments
    /// * `to` - Address to receive minted stablecoins
    /// * `collateral_address` - Address of collateral token
    /// * `collateral_amount` - Amount of collateral to deposit
    /// * `stablecoin_amount` - Amount of stablecoins to mint
    pub fn mint(
        env: Env,
        to: Address,
        collateral_address: Address,
        collateral_amount: u64,
        stablecoin_amount: u64,
    ) {
        Self::require_not_paused(&env);
        
        if stablecoin_amount < MIN_DEBT {
            panic!("Minimum debt not met");
        }
        
        if stablecoin_amount > MAX_DEBT {
            panic!("Maximum debt exceeded");
        }

        // Get or create vault position
        let mut vault = Self::get_vault_position(&env, to.clone());
        
        // Get collateral info
        let collateral_info = Self::get_collateral_info(&env, collateral_address.clone());
        
        // Get collateral price from oracle
        let collateral_price = Self::get_price(&env, collateral_address.clone());
        
        // Calculate collateral value in USD
        let collateral_value_usd = Self::calculate_usd_value(collateral_amount, collateral_price);
        
        // Update vault position
        vault.collateral_deposits = vault.collateral_deposits
            .get(collateral_address.clone())
            .unwrap_or(0) + collateral_amount;
        vault.debt_amount += stablecoin_amount;
        vault.last_update = env.ledger().timestamp();
        
        // Check collateral ratio
        let current_ratio = Self::calculate_collateral_ratio(&env, &vault);
        if current_ratio < collateral_info.min_collateral_ratio {
            panic!("Insufficient collateral ratio");
        }
        
        // Calculate and deduct minting fee
        let minting_fee_bps = env.storage().instance().get(&MINTING_FEE_BPS).unwrap();
        let minting_fee = (stablecoin_amount * minting_fee_bps as u64) / 10000;
        let mint_amount = stablecoin_amount - minting_fee;
        Self::accrue_fee_surplus(&env, minting_fee);
        
        // Update storage
        Self::set_vault_position(&env, to.clone(), vault);
        
        // Update totals
        let mut total_supply = env.storage().instance().get(&TOTAL_SUPPLY).unwrap();
        total_supply += mint_amount;
        env.storage().instance().set(&TOTAL_SUPPLY, &total_supply);
        
        let mut total_collateral = env.storage().instance().get(&TOTAL_COLLATERAL).unwrap();
        total_collateral += collateral_amount;
        env.storage().instance().set(&TOTAL_COLLATERAL, &total_collateral);
        
        // In production: Transfer collateral from user to this contract
        // In production: Mint stablecoins to user
        // For now, we'll just emit events
        env.events().publish(
            (Symbol::short("MINT"), to.clone()),
            (collateral_address, collateral_amount, mint_amount),
        );
    }

    /// Burn stablecoins and return collateral
    /// 
    /// # Arguments
    /// * `from` - Address burning stablecoins
    /// * `collateral_address` - Address of collateral token to withdraw
    /// * `stablecoin_amount` - Amount of stablecoins to burn
    /// * `collateral_amount` - Amount of collateral to withdraw
    pub fn redeem(
        env: Env,
        from: Address,
        collateral_address: Address,
        stablecoin_amount: u64,
        collateral_amount: u64,
    ) {
        Self::require_not_paused(&env);
        
        // Get vault position
        let mut vault = Self::get_vault_position(&env, from.clone());
        
        if vault.debt_amount < stablecoin_amount {
            panic!("Insufficient debt");
        }
        
        let deposited_collateral = vault.collateral_deposits
            .get(collateral_address.clone())
            .unwrap_or(0);
            
        if deposited_collateral < collateral_amount {
            panic!("Insufficient collateral");
        }
        
        // Calculate redemption fee
        let redemption_fee_bps = env.storage().instance().get(&REDEMPTION_FEE_BPS).unwrap();
        let redemption_fee = (stablecoin_amount * redemption_fee_bps as u64) / 10000;
        let burn_amount = stablecoin_amount + redemption_fee;
        Self::accrue_fee_surplus(&env, redemption_fee);
        
        // Update vault position
        vault.debt_amount -= stablecoin_amount;
        if vault.debt_amount == 0 {
            vault.collateral_deposits.remove(collateral_address.clone());
        } else {
            vault.collateral_deposits.set(collateral_address.clone(), deposited_collateral - collateral_amount);
        }
        vault.last_update = env.ledger().timestamp();
        
        // Check collateral ratio after redemption
        if vault.debt_amount > 0 {
            let current_ratio = Self::calculate_collateral_ratio(&env, &vault);
            let collateral_info = Self::get_collateral_info(&env, collateral_address.clone());
            if current_ratio < collateral_info.min_collateral_ratio {
                panic!("Collateral ratio would be too low");
            }
        }
        
        // Update storage
        Self::set_vault_position(&env, from.clone(), vault);
        
        // Update totals
        let mut total_supply = env.storage().instance().get(&TOTAL_SUPPLY).unwrap();
        total_supply -= stablecoin_amount;
        env.storage().instance().set(&TOTAL_SUPPLY, &total_supply);
        
        let mut total_collateral = env.storage().instance().get(&TOTAL_COLLATERAL).unwrap();
        total_collateral -= collateral_amount;
        env.storage().instance().set(&TOTAL_COLLATERAL, &total_collateral);
        
        // In production: Burn stablecoins from user
        // In production: Transfer collateral to user
        env.events().publish(
            (Symbol::short("REDEEM"), from.clone()),
            (collateral_address, collateral_amount, stablecoin_amount),
        );
    }

    /// Liquidate an undercollateralized vault
    /// 
    /// # Arguments
    /// * `liquidator` - Address performing liquidation
    /// * `vault_owner` - Address of vault to liquidate
    /// * `collateral_address` - Address of collateral to liquidate
    /// * `stablecoin_amount` - Amount of stablecoins to repay
    pub fn liquidate(
        env: Env,
        liquidator: Address,
        vault_owner: Address,
        collateral_address: Address,
        stablecoin_amount: u64,
    ) {
        Self::require_not_paused(&env);
        
        // Get vault position
        let mut vault = Self::get_vault_position(&env, vault_owner.clone());
        
        if vault.debt_amount == 0 {
            panic!("No debt to liquidate");
        }
        
        // Check if vault is undercollateralized
        let current_ratio = Self::calculate_collateral_ratio(&env, &vault);
        let collateral_info = Self::get_collateral_info(&env, collateral_address.clone());
        
        if current_ratio >= collateral_info.min_collateral_ratio {
            panic!("Vault is not undercollateralized");
        }
        
        // Calculate collateral to liquidate (with penalty)
        let collateral_price = Self::get_price(&env, collateral_address.clone());
        let collateral_value_needed = Self::calculate_usd_value(stablecoin_amount, collateral_price);
        let penalty_multiplier = 10000 + LIQUIDATION_PENALTY_BPS;
        let collateral_to_liquidate = (collateral_value_needed * penalty_multiplier) / 10000;
        
        let deposited_collateral = vault.collateral_deposits
            .get(collateral_address.clone())
            .unwrap_or(0);
            
        if deposited_collateral < collateral_to_liquidate {
            panic!("Insufficient collateral for liquidation");
        }
        
        // Update vault position
        vault.debt_amount -= stablecoin_amount;
        if vault.debt_amount == 0 {
            vault.collateral_deposits.remove(collateral_address.clone());
        } else {
            vault.collateral_deposits.set(
                collateral_address.clone(), 
                deposited_collateral - collateral_to_liquidate
            );
        }
        vault.last_update = env.ledger().timestamp();
        
        // Update storage
        Self::set_vault_position(&env, vault_owner.clone(), vault);
        
        // Update totals
        let mut total_supply = env.storage().instance().get(&TOTAL_SUPPLY).unwrap();
        total_supply -= stablecoin_amount;
        env.storage().instance().set(&TOTAL_SUPPLY, &total_supply);
        
        let mut total_collateral = env.storage().instance().get(&TOTAL_COLLATERAL).unwrap();
        total_collateral -= collateral_to_liquidate;
        env.storage().instance().set(&TOTAL_COLLATERAL, &total_collateral);
        
        // In production: Handle liquidation rewards and transfers
        env.events().publish(
            (Symbol::short("LIQUIDATE"), vault_owner.clone()),
            (liquidator, collateral_address, collateral_to_liquidate, stablecoin_amount),
        );
    }

    /// Deposit stablecoins into stability pool
    /// 
    /// # Arguments
    /// * `depositor` - Address depositing stablecoins
    /// * `amount` - Amount to deposit
    pub fn deposit_stability_pool(env: Env, depositor: Address, amount: u64) {
        Self::require_not_paused(&env);
        
        if amount == 0 {
            panic!("Amount must be greater than 0");
        }
        
        let mut stability_pool = Self::get_stability_pool(&env);
        
        // Update rewards first
        Self::update_stability_rewards(&env, &mut stability_pool);
        
        // Add deposit
        stability_pool.total_deposits += amount;
        stability_pool.last_update = env.ledger().timestamp();
        
        // Update storage
        env.storage().instance().set(&STABILITY_POOL, &stability_pool);
        
        // Track user deposit (would need separate storage for per-user tracking)
        
        env.events().publish(
            (Symbol::short("STABILITY_DEPOSIT"), depositor.clone()),
            amount,
        );
    }

    /// Withdraw from stability pool
    /// 
    /// # Arguments
    /// * `depositor` - Address withdrawing
    /// * `amount` - Amount to withdraw
    pub fn withdraw_stability_pool(env: Env, depositor: Address, amount: u64) {
        Self::require_not_paused(&env);
        
        let mut stability_pool = Self::get_stability_pool(&env);
        
        if stability_pool.total_deposits < amount {
            panic!("Insufficient stability pool balance");
        }
        
        // Update rewards first
        Self::update_stability_rewards(&env, &mut stability_pool);
        
        // Withdraw
        stability_pool.total_deposits -= amount;
        stability_pool.last_update = env.ledger().timestamp();
        
        // Update storage
        env.storage().instance().set(&STABILITY_POOL, &stability_pool);
        
        env.events().publish(
            (Symbol::short("STABILITY_WITHDRAW"), depositor.clone()),
            amount,
        );
    }

    // ─── Recapitalization Auctions ────────────────────────────────────────────

    /// Contribute to the insurance fund. The contributor authorizes the amount.
    pub fn contribute_insurance(env: Env, contributor: Address, amount: u64) {
        if amount == 0 {
            panic!("Amount must be greater than zero");
        }
        contributor.require_auth();

        let insurance: u64 = env.storage().instance().get(&INSURANCE_FUND).unwrap();
        env.storage().instance().set(&INSURANCE_FUND, &(insurance + amount));
        env.events().publish((Symbol::short("INSFUND"), contributor), amount);
        Self::refresh_debt_auction(&env);
    }

    /// Record bad debt and open an auction for any amount beyond insurance.
    pub fn record_bad_debt(env: Env, amount: u64) {
        if amount == 0 {
            panic!("Amount must be greater than zero");
        }
        let admin: Address = env.storage().instance().get(&ADMIN).unwrap();
        admin.require_auth();

        let bad_debt: u64 = env.storage().instance().get(&BAD_DEBT).unwrap();
        env.storage().instance().set(&BAD_DEBT, &(bad_debt + amount));
        Self::refresh_debt_auction(&env);
    }

    /// Bid stablecoins for the governance-token lot in the active debt auction.
    pub fn bid_debt_auction(env: Env, bidder: Address, bid_amount: u64) {
        bidder.require_auth();
        let auction = Self::get_active_auction(&env, &DEBT_AUCTION);
        let price = Self::auction_price(&auction, env.ledger().timestamp());
        Self::validate_bid(&auction, bid_amount, price, &env);

        env.storage().instance().remove(&DEBT_AUCTION);
        let bad_debt: u64 = env.storage().instance().get(&BAD_DEBT).unwrap();
        env.storage().instance().set(&BAD_DEBT, &bad_debt.saturating_sub(price));
        env.events().publish(
            (Symbol::short("DEBTBID"), bidder),
            (auction.lot_amount, bid_amount, price),
        );
        Self::maybe_start_debt_auction(&env);
    }

    /// Bid governance tokens for the stablecoin lot in the active surplus auction.
    pub fn bid_surplus_auction(env: Env, bidder: Address, bid_amount: u64) {
        bidder.require_auth();
        let auction = Self::get_active_auction(&env, &SURPLUS_AUCTION);
        let price = Self::auction_price(&auction, env.ledger().timestamp());
        Self::validate_bid(&auction, bid_amount, price, &env);

        env.storage().instance().remove(&SURPLUS_AUCTION);
        let surplus: u64 = env.storage().instance().get(&FEE_SURPLUS).unwrap();
        env.storage().instance().set(&FEE_SURPLUS, &(surplus - auction.lot_amount));
        env.events().publish(
            (Symbol::short("SURPBID"), bidder),
            (auction.lot_amount, bid_amount, price),
        );
        Self::maybe_start_surplus_auction(&env);
    }

    /// Close an expired surplus auction so the remaining surplus can be relisted.
    pub fn expire_surplus_auction(env: Env) {
        Self::expire_auction(&env, &SURPLUS_AUCTION);
        Self::maybe_start_surplus_auction(&env);
    }

    /// Close an expired debt auction and relist any remaining uncovered debt.
    pub fn expire_debt_auction(env: Env) {
        Self::expire_auction(&env, &DEBT_AUCTION);
        Self::maybe_start_debt_auction(&env);
    }

    pub fn get_surplus_auction(env: Env) -> Option<Auction> {
        env.storage().instance().get(&SURPLUS_AUCTION)
    }

    pub fn get_debt_auction(env: Env) -> Option<Auction> {
        env.storage().instance().get(&DEBT_AUCTION)
    }

    pub fn surplus_auction_price(env: Env) -> Option<u64> {
        env.storage()
            .instance()
            .get::<_, Auction>(&SURPLUS_AUCTION)
            .map(|auction| Self::auction_price(&auction, env.ledger().timestamp()))
    }

    pub fn debt_auction_price(env: Env) -> Option<u64> {
        env.storage()
            .instance()
            .get::<_, Auction>(&DEBT_AUCTION)
            .map(|auction| Self::auction_price(&auction, env.ledger().timestamp()))
    }

    pub fn fee_surplus(env: Env) -> u64 {
        env.storage().instance().get(&FEE_SURPLUS).unwrap()
    }

    pub fn bad_debt(env: Env) -> u64 {
        env.storage().instance().get(&BAD_DEBT).unwrap()
    }

    pub fn insurance_fund(env: Env) -> u64 {
        env.storage().instance().get(&INSURANCE_FUND).unwrap()
    // ─── Stability Fee Auction ─────────────────────────────────────────────────

    /// Configure the stability fee auction (admin only).
    ///
    /// Bounds are enforced on every bid and again at settlement, so a malformed
    /// bid can never install a rate outside `[min_fee_bps, max_fee_bps]`.
    pub fn configure_fee_auction(
        env: Env,
        admin: Address,
        treasury: Address,
        min_fee_bps: u32,
        max_fee_bps: u32,
        auction_duration: u64,
        fee_period: u64,
        minimum_bid: u64,
    ) {
        Self::require_admin_auth(&env, &admin);
        Self::require_not_paused(&env);

        if min_fee_bps >= max_fee_bps || max_fee_bps > MAX_STABILITY_FEE_BPS {
            panic!("Invalid fee bounds");
        }
        if auction_duration == 0 || fee_period == 0 {
            panic!("Auction periods must be positive");
        }
        if minimum_bid == 0 {
            panic!("Minimum bid must be positive");
        }

        let config = FeeAuctionConfig {
            treasury: treasury.clone(),
            min_fee_bps,
            max_fee_bps,
            auction_duration,
            fee_period,
            minimum_bid,
        };
        env.storage().instance().set(&FEE_AUCTION_CONFIG, &config);

        env.events().publish(
            (Symbol::new(&env, "FEE_AUCTION_CONFIGURED"), treasury),
            (min_fee_bps, max_fee_bps, auction_duration, fee_period),
        );
    }

    /// Open a new auction. Callable by any keeper while none is active.
    pub fn start_fee_auction(env: Env) -> u64 {
        Self::require_not_paused(&env);

        let config = Self::load_fee_auction_config(&env);
        if env.storage().instance().has(&ACTIVE_FEE_AUCTION) {
            panic!("Auction already active");
        }

        let auction_id: u64 = env.storage().instance().get(&NEXT_AUCTION_ID).unwrap();
        let start_time = env.ledger().timestamp();
        let auction = StabilityFeeAuction {
            auction_id,
            bidder: None,
            fee_bps: 0,
            bid_amount: 0,
            start_time,
            end_time: start_time + config.auction_duration,
            settled: false,
        };

        env.storage().instance().set(&ACTIVE_FEE_AUCTION, &auction);
        env.storage().instance().set(&NEXT_AUCTION_ID, &(auction_id + 1));

        env.events().publish(
            (Symbol::new(&env, "FEE_AUCTION_STARTED"), auction_id),
            (config.min_fee_bps, config.max_fee_bps, auction.end_time),
        );
        auction_id
    }

    /// Submit a bid for a stability fee rate. The highest bid at settlement wins.
    ///
    /// Bids must be within the configured bounds and strictly larger than the
    /// current best bid. The winning amount is credited to the treasury on settlement.
    pub fn bid_stability_fee(env: Env, bidder: Address, fee_bps: u32, bid_amount: u64) {
        bidder.require_auth();
        Self::require_not_paused(&env);

        let config = Self::load_fee_auction_config(&env);
        let mut auction = Self::load_active_auction(&env);

        if env.ledger().timestamp() >= auction.end_time {
            panic!("Auction has ended");
        }
        if fee_bps < config.min_fee_bps || fee_bps > config.max_fee_bps {
            panic!("Fee out of bounds");
        }
        if bid_amount < config.minimum_bid {
            panic!("Bid below minimum");
        }
        if bid_amount <= auction.bid_amount {
            panic!("Bid must exceed current bid");
        }

        auction.bidder = Some(bidder.clone());
        auction.fee_bps = fee_bps;
        auction.bid_amount = bid_amount;
        env.storage().instance().set(&ACTIVE_FEE_AUCTION, &auction);

        env.events().publish(
            (Symbol::new(&env, "FEE_AUCTION_BID"), bidder),
            (auction.auction_id, fee_bps, bid_amount),
        );
    }

    /// Close an expired auction, install the winning fee for the configured
    /// period, and credit the winning bid to the treasury.
    pub fn settle_fee_auction(env: Env) -> u32 {
        Self::require_not_paused(&env);

        let config = Self::load_fee_auction_config(&env);
        let mut auction = Self::load_active_auction(&env);
        let now = env.ledger().timestamp();

        if now < auction.end_time {
            panic!("Auction is still open");
        }

        let winner = auction
            .bidder
            .clone()
            .unwrap_or_else(|| panic!("No bids placed"));
        if auction.fee_bps < config.min_fee_bps || auction.fee_bps > config.max_fee_bps {
            panic!("Winning fee out of bounds");
        }

        auction.settled = true;
        let period_end = now + config.fee_period;
        env.storage().instance().set(&STABILITY_FEE_BPS, &auction.fee_bps);
        env.storage().instance().set(&FEE_PERIOD_END, &period_end);

        let proceeds: u64 = env.storage().instance().get(&TREASURY_PROCEEDS).unwrap();
        env.storage().instance().set(&TREASURY_PROCEEDS, &(proceeds + auction.bid_amount));

        let mut history: Map<u64, StabilityFeeAuction> =
            env.storage().instance().get(&FEE_AUCTION_HISTORY).unwrap();
        history.set(auction.auction_id, auction.clone());
        env.storage().instance().set(&FEE_AUCTION_HISTORY, &history);
        env.storage().instance().remove(&ACTIVE_FEE_AUCTION);

        env.events().publish(
            (Symbol::new(&env, "FEE_AUCTION_SETTLED"), winner),
            (auction.auction_id, auction.fee_bps, auction.bid_amount, config.treasury),
        );
        env.events().publish(
            (Symbol::new(&env, "STABILITY_FEE_UPDATED"), auction.auction_id),
            (auction.fee_bps, period_end),
        );

        auction.fee_bps
    }

    /// Discard an active auction without changing the stability fee (admin only).
    pub fn cancel_fee_auction(env: Env, admin: Address) {
        Self::require_admin_auth(&env, &admin);
        let auction = Self::load_active_auction(&env);
        env.storage().instance().remove(&ACTIVE_FEE_AUCTION);
        env.events().publish(
            (Symbol::new(&env, "FEE_AUCTION_CANCELLED"), admin),
            auction.auction_id,
        );
    }

    // ─── Admin Functions ───────────────────────────────────────────────────────

    /// Add a new collateral type (admin only)
    pub fn add_collateral(
        env: Env,
        collateral_address: Address,
        collateral_type: CollateralType,
        min_collateral_ratio: u64,
        max_collateral_ratio: u64,
    ) {
        Self::require_admin(&env);
        
        if min_collateral_ratio < MIN_COLLATERAL_RATIO {
            panic!("Minimum ratio too low");
        }
        
        if max_collateral_ratio > MAX_COLLATERAL_RATIO {
            panic!("Maximum ratio too high");
        }
        
        let collateral_info = CollateralInfo {
            collateral_type,
            min_collateral_ratio,
            max_collateral_ratio,
            enabled: true,
            added_at: env.ledger().timestamp(),
        };
        
        let mut collaterals = Self::get_collaterals(&env);
        collaterals.set(collateral_address, collateral_info);
        env.storage().instance().set(&COLLATERALS, &collaterals);
        
        env.events().publish(
            (Symbol::short("COLLATERAL_ADDED"), collateral_address.clone()),
            (collateral_type, min_collateral_ratio, max_collateral_ratio),
        );
    }

    /// Pause the contract (admin only)
    pub fn pause(env: Env) {
        Self::require_admin(&env);
        env.storage().instance().set(&PAUSED, &true);
        env.events().publish(Symbol::short("PAUSED"), true);
    }

    /// Unpause the contract (admin only)
    pub fn unpause(env: Env) {
        Self::require_admin(&env);
        env.storage().instance().set(&PAUSED, &false);
        env.events().publish(Symbol::short("PAUSED"), false);
    }

    /// Emergency shutdown (admin only)
    pub fn emergency_shutdown(env: Env) {
        Self::require_admin(&env);
        
        // Pause all operations
        env.storage().instance().set(&PAUSED, &true);
        
        // In a real implementation, this would:
        // 1. Disable all minting/redeeming
        // 2. Allow only collateral withdrawals at fair market value
        // 3. Handle stability pool distributions
        // 4. Set a redemption timeline
        
        env.events().publish(Symbol::short("EMERGENCY_SHUTDOWN"), env.ledger().timestamp());
    }

    /// Update minting fee (admin only)
    pub fn set_minting_fee(env: Env, fee_bps: u32) {
        Self::require_admin(&env);
        if fee_bps > 1000 {
            panic!("Fee too high"); // Max 10%
        }
        env.storage().instance().set(&MINTING_FEE_BPS, &fee_bps);
    }

    /// Update redemption fee (admin only)
    pub fn set_redemption_fee(env: Env, fee_bps: u32) {
        Self::require_admin(&env);
        if fee_bps > 1000 {
            panic!("Fee too high"); // Max 10%
        }
        env.storage().instance().set(&REDEMPTION_FEE_BPS, &fee_bps);
    }

    // ─── View Functions ────────────────────────────────────────────────────────

    /// Get total supply of stablecoins
    pub fn total_supply(env: Env) -> u64 {
        env.storage().instance().get(&TOTAL_SUPPLY).unwrap()
    }

    /// Get total collateral locked
    pub fn total_collateral(env: Env) -> u64 {
        env.storage().instance().get(&TOTAL_COLLATERAL).unwrap()
    }

    /// Get vault position for an address
    pub fn get_vault(env: Env, owner: Address) -> VaultPosition {
        Self::get_vault_position(&env, owner)
    }

    /// Get collateral ratio for a vault
    pub fn get_collateral_ratio(env: Env, owner: Address) -> u64 {
        let vault = Self::get_vault_position(&env, owner);
        Self::calculate_collateral_ratio(&env, &vault)
    }

    /// Get stability pool info
    pub fn get_stability_pool_info(env: Env) -> StabilityPoolInfo {
        Self::get_stability_pool(&env)
    }

    /// Get the current auction configuration
    pub fn get_fee_auction_config(env: Env) -> FeeAuctionConfig {
        Self::load_fee_auction_config(&env)
    }

    /// Get the active auction, if one is open
    pub fn get_active_fee_auction(env: Env) -> Option<StabilityFeeAuction> {
        env.storage().instance().get(&ACTIVE_FEE_AUCTION)
    }

    /// Get a settled auction by id
    pub fn get_fee_auction(env: Env, auction_id: u64) -> StabilityFeeAuction {
        let history: Map<u64, StabilityFeeAuction> =
            env.storage().instance().get(&FEE_AUCTION_HISTORY).unwrap();
        history.get(auction_id).unwrap_or_else(|| panic!("Auction not found"))
    }

    /// Stability fee currently in force, in basis points
    pub fn get_current_stability_fee(env: Env) -> u32 {
        env.storage().instance().get(&STABILITY_FEE_BPS).unwrap()
    }

    /// Timestamp at which the current fee period ends
    pub fn get_stability_fee_period_end(env: Env) -> u64 {
        env.storage().instance().get(&FEE_PERIOD_END).unwrap()
    }

    /// Total bid proceeds credited to the treasury so far
    pub fn get_treasury_fee_proceeds(env: Env) -> u64 {
        env.storage().instance().get(&TREASURY_PROCEEDS).unwrap()
    }

    /// Get token info
    pub fn get_token_info(env: Env) -> TokenInfo {
        TokenInfo {
            name: String::from_str(&env, "Stable USD"),
            symbol: String::from_str(&env, "SUSD"),
            total_supply: Self::total_supply(env),
            decimals: 7,
        }
    }

    // ─── Internal Helpers ───────────────────────────────────────────────────────

    fn require_admin(env: &Env) {
        let admin = env.storage().instance().get(&ADMIN).unwrap_optimized();
        if env.current_contract_address() != admin {
            panic!("Not authorized");
        }
    }

    fn require_not_paused(env: &Env) {
        let paused = env.storage().instance().get(&PAUSED).unwrap();
        if paused {
            panic!("Contract is paused");
        }
    }

    fn require_admin_auth(env: &Env, admin: &Address) {
        admin.require_auth();
        let expected: Address = env.storage().instance().get(&ADMIN).unwrap();
        if *admin != expected {
            panic!("Not authorized");
        }
    }

    fn load_fee_auction_config(env: &Env) -> FeeAuctionConfig {
        env.storage()
            .instance()
            .get(&FEE_AUCTION_CONFIG)
            .unwrap_or_else(|| panic!("Fee auction not configured"))
    }

    fn load_active_auction(env: &Env) -> StabilityFeeAuction {
        env.storage()
            .instance()
            .get(&ACTIVE_FEE_AUCTION)
            .unwrap_or_else(|| panic!("No active auction"))
    }

    fn get_vault_position(env: &Env, owner: Address) -> VaultPosition {
        let vaults: Map<Address, VaultPosition> = env.storage().instance().get(&VAULTS).unwrap();
        vaults.get(owner).unwrap_or(VaultPosition {
            owner,
            collateral_deposits: Map::new(env),
            debt_amount: 0,
            last_update: env.ledger().timestamp(),
        })
    }

    fn set_vault_position(env: &Env, owner: Address, vault: VaultPosition) {
        let mut vaults: Map<Address, VaultPosition> = env.storage().instance().get(&VAULTS).unwrap();
        if vault.debt_amount == 0 && vault.collateral_deposits.is_empty() {
            vaults.remove(owner);
        } else {
            vaults.set(owner, vault);
        }
        env.storage().instance().set(&VAULTS, &vaults);
    }

    fn get_collaterals(env: &Env) -> Map<Address, CollateralInfo> {
        env.storage().instance().get(&COLLATERALS).unwrap()
    }

    fn get_collateral_info(env: &Env, collateral_address: Address) -> CollateralInfo {
        let collaterals = Self::get_collaterals(env);
        collaterals.get(collateral_address).unwrap_optimized()
    }

    fn get_stability_pool(env: &Env) -> StabilityPoolInfo {
        env.storage().instance().get(&STABILITY_POOL).unwrap()
    }

    fn get_price(env: &Env, asset_address: Address) -> OraclePrice {
        let oracle_address: Address = env.storage().instance().get(&ORACLE).unwrap();
        let oracle = OracleManagerContractClient::new(env, &oracle_address);
        let osm_price = oracle.get_osm_price(&asset_address);
        let price = osm_price
            .current_price
            .unwrap_or_else(|| panic!("OSM price is not yet available"));

        OraclePrice {
            asset_address,
            price,
            decimals: osm_price.current_decimals,
            last_update: osm_price.current_updated_at,
        }
    }

    fn calculate_usd_value(amount: u64, price: OraclePrice) -> u64 {
        (amount * price.price) / (10_u64.pow(price.decimals as u32))
    }

    fn calculate_collateral_ratio(env: &Env, vault: &VaultPosition) -> u64 {
        if vault.debt_amount == 0 {
            return MAX_COLLATERAL_RATIO; // Infinite ratio when no debt
        }

        let mut total_collateral_value = 0u64;
        
        for (collateral_address, amount) in vault.collateral_deposits.iter() {
            let price = Self::get_price(env, collateral_address);
            let value = Self::calculate_usd_value(amount, price);
            total_collateral_value += value;
        }

        (total_collateral_value * 10000) / vault.debt_amount
    }

    fn update_stability_rewards(env: &Env, stability_pool: &mut StabilityPoolInfo) {
        let current_time = env.ledger().timestamp();
        let time_elapsed = current_time - stability_pool.last_update;
        
        if time_elapsed > 0 && stability_pool.total_deposits > 0 {
            // Calculate rewards (simplified)
            let rewards = (stability_pool.total_deposits * STABILITY_REWARD_RATE_BPS as u64 * time_elapsed) / (10000 * 365 * 24 * 3600);
            stability_pool.reward_per_share += rewards / stability_pool.total_deposits;
            stability_pool.last_update = current_time;
        }
    }

    fn accrue_fee_surplus(env: &Env, amount: u64) {
        if amount == 0 {
            return;
        }
        let surplus: u64 = env.storage().instance().get(&FEE_SURPLUS).unwrap();
        let surplus = surplus + amount;
        env.storage().instance().set(&FEE_SURPLUS, &surplus);
        Self::maybe_start_surplus_auction(env);
    }

    fn maybe_start_surplus_auction(env: &Env) {
        let surplus: u64 = env.storage().instance().get(&FEE_SURPLUS).unwrap();
        if surplus >= SURPLUS_AUCTION_THRESHOLD
            && !env.storage().instance().has(&SURPLUS_AUCTION)
        {
            Self::start_auction(env, AuctionKind::Surplus, surplus);
        }
    }

    fn maybe_start_debt_auction(env: &Env) {
        let bad_debt: u64 = env.storage().instance().get(&BAD_DEBT).unwrap();
        let insurance: u64 = env.storage().instance().get(&INSURANCE_FUND).unwrap();
        if bad_debt > insurance && !env.storage().instance().has(&DEBT_AUCTION) {
            Self::start_auction(env, AuctionKind::Debt, bad_debt - insurance);
        }
    }

    fn refresh_debt_auction(env: &Env) {
        if env.storage().instance().has(&DEBT_AUCTION) {
            env.storage().instance().remove(&DEBT_AUCTION);
            env.events().publish(Symbol::short("DEBTCAN"), env.ledger().timestamp());
        }
        Self::maybe_start_debt_auction(env);
    }

    fn start_auction(env: &Env, kind: AuctionKind, lot_amount: u64) {
        let start_price = ((lot_amount as u128 * 12_000) / 10_000)
            .min(u64::MAX as u128) as u64;
        let minimum_price = (((lot_amount as u128 * 8_000) / 10_000).max(1)) as u64;
        let auction = Auction {
            kind: kind.clone(),
            lot_amount,
            start_price,
            minimum_price,
            minimum_bid: MIN_AUCTION_BID.min(minimum_price),
            started_at: env.ledger().timestamp(),
            duration: AUCTION_DURATION,
        };
        let key = match kind {
            AuctionKind::Surplus => &SURPLUS_AUCTION,
            AuctionKind::Debt => &DEBT_AUCTION,
        };
        env.storage().instance().set(key, &auction);
        let event = match auction.kind {
            AuctionKind::Surplus => Symbol::short("SURPSTART"),
            AuctionKind::Debt => Symbol::short("DEBTSTART"),
        };
        env.events().publish(
            event,
            (
                auction.lot_amount,
                auction.start_price,
                auction.minimum_price,
                auction.minimum_bid,
                auction.started_at,
                auction.duration,
            ),
        );
    }

    fn get_active_auction(env: &Env, key: &Symbol) -> Auction {
        match env.storage().instance().get(key) {
            Some(auction) => auction,
            None => panic!("No active auction"),
        }
    }

    fn auction_price(auction: &Auction, now: u64) -> u64 {
        let elapsed = now.saturating_sub(auction.started_at).min(auction.duration);
        let price_drop = ((auction.start_price - auction.minimum_price) as u128
            * elapsed as u128
            / auction.duration as u128) as u64;
        auction.start_price - price_drop
    }

    fn validate_bid(auction: &Auction, bid_amount: u64, price: u64, env: &Env) {
        if env.ledger().timestamp() > auction.started_at.saturating_add(auction.duration) {
            panic!("Auction has expired");
        }
        if bid_amount < auction.minimum_bid {
            panic!("Bid below minimum");
        }
        if bid_amount < price {
            panic!("Bid below current auction price");
        }
    }

    fn expire_auction(env: &Env, key: &Symbol) {
        let auction = Self::get_active_auction(env, key);
        if env.ledger().timestamp() <= auction.started_at.saturating_add(auction.duration) {
            panic!("Auction has not expired");
        }
        env.storage().instance().remove(key);
        env.events().publish(
            Symbol::short("AUCTEXP"),
            (auction.kind, auction.lot_amount, env.ledger().timestamp()),
        );
    }
}
