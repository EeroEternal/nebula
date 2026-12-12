use anyhow::Result;

pub mod args;
pub mod metrics;
pub mod online_pd_planner;
pub mod pd_rebalance_loop;
mod planner;
mod reconcile;
mod runner;
pub mod scale;
mod util;

pub use online_pd_planner::{
    OnlinePdPlanner, OnlinePdPlannerConfig, PdSplitDecision, PdThroughputSlice,
};
pub use pd_rebalance_loop::{pd_rebalance_loop, PdAutoRebalancer, PdRebalanceLoopConfig};
pub use runner::{run, run_from_args};

#[derive(Debug, Default)]
pub struct Scheduler {}

impl Scheduler {
    pub fn new() -> Self {
        Self {}
    }

    pub fn tick(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod reconcile_test;
