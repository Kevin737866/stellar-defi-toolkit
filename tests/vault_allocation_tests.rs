//! Integration tests for multi-strategy vault allocation (issue #144).

use soroban_sdk::testutils::Address as _;
use soroban_sdk::{Address, Env, Symbol, Vec};
use stellar_defi_toolkit::contracts::vault::YieldVaultContract;
use stellar_defi_toolkit::types::vault::{StrategyAllocation, StrategyType, VaultStrategy};

struct Setup {
    env: Env,
    id: Address,
    admin: Address,
    user: Address,
}

fn setup() -> Setup {
    let env = Env::default();
    env.mock_all_auths();
    let id = env.register_contract(None, YieldVaultContract);
    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let asset = Address::generate(&env);
    let share = Address::generate(&env);
    let user = Address::generate(&env);

    env.as_contract(&id, || {
        YieldVaultContract::initialize(
            env.clone(),
            admin.clone(),
            treasury,
            asset,
            share,
            1_000,
        )
    });

    Setup {
        env,
        id,
        admin,
        user,
    }
}

impl Setup {
    fn add_strategy(&self, name: &str, apy_bps: u32) -> u32 {
        let strategy = VaultStrategy {
            name: Symbol::new(&self.env, name),
            contract_address: Address::generate(&self.env),
            strategy_type: StrategyType::Lending,
            estimated_apy_bps: apy_bps,
            allocated_amount: 0,
            active: true,
        };
        self.env.as_contract(&self.id, || {
            YieldVaultContract::add_strategy(self.env.clone(), self.admin.clone(), strategy)
        })
    }

    fn deposit(&self, amount: u64) {
        self.env.as_contract(&self.id, || {
            YieldVaultContract::deposit(self.env.clone(), self.user.clone(), amount)
        });
    }

    fn set_allocations(&self, weights: &[(u32, u32)]) {
        let mut allocations = Vec::new(&self.env);
        for (index, weight) in weights.iter() {
            allocations.push_back(StrategyAllocation {
                strategy_index: *index,
                weight_bps: *weight,
                target_amount: 0,
            });
        }
        self.env.as_contract(&self.id, || {
            YieldVaultContract::set_allocations(
                self.env.clone(),
                self.admin.clone(),
                allocations,
            )
        });
    }

    fn allocations(&self) -> Vec<StrategyAllocation> {
        self.env
            .as_contract(&self.id, || YieldVaultContract::get_allocations(self.env.clone()))
    }

    fn strategies(&self) -> Vec<VaultStrategy> {
        self.env
            .as_contract(&self.id, || YieldVaultContract::list_strategies(self.env.clone()))
    }

    fn rebalance(&self, threshold_bps: u32) -> bool {
        self.env.as_contract(&self.id, || {
            YieldVaultContract::rebalance(self.env.clone(), self.admin.clone(), threshold_bps)
        })
    }
}

fn target_sum(allocations: &Vec<StrategyAllocation>) -> u64 {
    let mut sum = 0u64;
    for allocation in allocations.iter() {
        sum += allocation.target_amount;
    }
    sum
}

#[test]
fn first_strategy_owns_the_vault_by_default() {
    let s = setup();
    s.add_strategy("A", 500);

    let allocations = s.allocations();
    assert_eq!(allocations.len(), 1);
    let entry = allocations.get(0).unwrap();
    assert_eq!(entry.strategy_index, 0);
    assert_eq!(entry.weight_bps, 10_000);
    assert_eq!(entry.target_amount, 0);
}

#[test]
fn admin_can_split_weights_and_targets_follow_tvl() {
    let s = setup();
    s.add_strategy("A", 500);
    s.add_strategy("B", 900);
    s.deposit(1_000);

    s.set_allocations(&[(0, 5_000), (1, 5_000)]);

    let allocations = s.allocations();
    assert_eq!(allocations.len(), 2);
    assert_eq!(allocations.get(0).unwrap().target_amount, 500);
    assert_eq!(allocations.get(1).unwrap().target_amount, 500);
    assert_eq!(target_sum(&allocations), 1_000);

    // Weights are visible to depositors through list_strategies too.
    let strategies = s.strategies();
    assert_eq!(strategies.get(0).unwrap().allocated_amount, 500);
    assert_eq!(strategies.get(1).unwrap().allocated_amount, 500);
}

#[test]
fn deposit_and_withdraw_keep_allocations_in_sync() {
    let s = setup();
    s.add_strategy("A", 500);
    s.add_strategy("B", 500);
    s.set_allocations(&[(0, 5_000), (1, 5_000)]);

    s.deposit(1_000);
    assert_eq!(target_sum(&s.allocations()), 1_000);

    // Raise the queue threshold so the withdrawal executes immediately.
    s.env.as_contract(&s.id, || {
        YieldVaultContract::set_queue_config(s.env.clone(), s.admin.clone(), 10_000, 3_600)
    });

    let shares = s.env.as_contract(&s.id, || {
        YieldVaultContract::balance_of(s.env.clone(), s.user.clone())
    });
    s.env.as_contract(&s.id, || {
        YieldVaultContract::withdraw(s.env.clone(), s.user.clone(), shares / 2)
    });
    assert_eq!(target_sum(&s.allocations()), 500);
}

#[test]
#[should_panic(expected = "weights must sum to 10000 bps")]
fn weights_must_sum_to_10000() {
    let s = setup();
    s.add_strategy("A", 500);
    s.add_strategy("B", 500);
    s.set_allocations(&[(0, 4_000), (1, 4_000)]);
}

#[test]
#[should_panic(expected = "duplicate strategy allocation")]
fn duplicate_indices_are_rejected() {
    let s = setup();
    s.add_strategy("A", 500);
    s.add_strategy("B", 500);
    s.set_allocations(&[(0, 5_000), (0, 5_000)]);
}

#[test]
#[should_panic(expected = "strategy index out of bounds")]
fn unknown_index_is_rejected() {
    let s = setup();
    s.add_strategy("A", 500);
    s.set_allocations(&[(0, 5_000), (9, 5_000)]);
}

#[test]
#[should_panic(expected = "caller is not the admin")]
fn only_admin_can_set_allocations() {
    let s = setup();
    s.add_strategy("A", 500);
    let stranger = Address::generate(&s.env);
    let mut allocations = Vec::new(&s.env);
    allocations.push_back(StrategyAllocation {
        strategy_index: 0,
        weight_bps: 10_000,
        target_amount: 0,
    });
    s.env.as_contract(&s.id, || {
        YieldVaultContract::set_allocations(s.env.clone(), stranger, allocations)
    });
}

#[test]
fn rebalance_moves_to_higher_yield_above_threshold() {
    let s = setup();
    s.add_strategy("Low", 500);
    s.add_strategy("High", 1_500);
    s.deposit(1_000);
    s.set_allocations(&[(0, 5_000), (1, 5_000)]);

    assert!(s.rebalance(200), "500 bps yield delta must cross 200 bps");

    let allocations = s.allocations();
    assert_eq!(allocations.len(), 1);
    let entry = allocations.get(0).unwrap();
    assert_eq!(entry.strategy_index, 1);
    assert_eq!(entry.weight_bps, 10_000);
    assert_eq!(entry.target_amount, 1_000);

    // Total value is preserved by rebalancing.
    let totals = s.env.as_contract(&s.id, || {
        YieldVaultContract::get_stats(s.env.clone())
    });
    assert_eq!(totals.total_assets, 1_000);
    assert_eq!(target_sum(&allocations), 1_000);
}

#[test]
fn rebalance_is_a_noop_below_threshold() {
    let s = setup();
    s.add_strategy("A", 500);
    s.add_strategy("B", 550);
    s.deposit(1_000);
    s.set_allocations(&[(0, 5_000), (1, 5_000)]);

    assert!(!s.rebalance(1_000), "small delta must not rebalance");
    assert_eq!(s.allocations().len(), 2);
}

#[test]
fn rebalance_requires_a_registered_strategy() {
    let s = setup();
    assert!(!s.rebalance(0));
}
