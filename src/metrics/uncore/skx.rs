use std::collections::BTreeMap;

pub use super::{mask_counter, wrapping_delta};
use crate::metal;
use crate::metal::topology::{CpuTopology, TopologyLevelKind};

pub const SKX_IIO_STACK_COUNT: usize = 6;
pub const SKX_UNCORE_COUNTER_WIDTH: u32 = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkxIioStack {
    CbdmaDmi,
    Pcie0,
    Pcie1,
    Pcie2,
    Mcp0,
    Mcp1,
}

impl SkxIioStack {
    pub const ALL: [Self; SKX_IIO_STACK_COUNT] = [
        Self::CbdmaDmi,
        Self::Pcie0,
        Self::Pcie1,
        Self::Pcie2,
        Self::Mcp0,
        Self::Mcp1,
    ];

    pub const fn id(self) -> usize {
        match self {
            Self::CbdmaDmi => 0,
            Self::Pcie0 => 1,
            Self::Pcie1 => 2,
            Self::Pcie2 => 3,
            Self::Mcp0 => 4,
            Self::Mcp1 => 5,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::CbdmaDmi => "cbdma_dmi",
            Self::Pcie0 => "pcie0",
            Self::Pcie1 => "pcie1",
            Self::Pcie2 => "pcie2",
            Self::Mcp0 => "mcp0",
            Self::Mcp1 => "mcp1",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct UncoreScope {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_group_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub die_id: Option<u32>,
    pub package_id: u32,
}

impl UncoreScope {
    fn from_topology(topology: &CpuTopology) -> Result<Self, String> {
        Ok(Self {
            die_group_id: topology.level_id(TopologyLevelKind::DieGroup),
            die_id: topology.level_id(TopologyLevelKind::Die),
            package_id: topology
                .level_id(TopologyLevelKind::Package)
                .ok_or_else(|| "CPU topology is missing package level".to_string())?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct UncoreLeader {
    pub cpu: u32,
    pub scope: UncoreScope,
}

pub fn uncore_leaders() -> Result<Vec<UncoreLeader>, String> {
    let mut leaders = BTreeMap::new();

    for topology in metal::topology::cpu_topologies()? {
        leaders
            .entry(UncoreScope::from_topology(&topology)?)
            .or_insert(topology.cpu);
    }

    if leaders.is_empty() {
        return Err("failed to discover any uncore scope leaders".to_string());
    }

    Ok(leaders
        .into_iter()
        .map(|(scope, cpu)| UncoreLeader { cpu, scope })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_counter_width() {
        assert_eq!(mask_counter((1_u64 << 50) | 7, SKX_UNCORE_COUNTER_WIDTH), 7);
    }

    #[test]
    fn counter_limits_and_rollover_include_full_width() {
        for (width, max) in [(36, 0xf_ffff_ffff), (48, 0xffff_ffff_ffff), (64, u64::MAX)] {
            assert_eq!(mask_counter(u64::MAX, width), max);
            assert_eq!(mask_counter(max.wrapping_add(1), width), 0);
            assert_eq!(wrapping_delta(0, max, width), max);
            assert_eq!(wrapping_delta(max, 0, width), 1);
            assert_eq!(wrapping_delta(max - 2, 3, width), 6);
        }
    }
}
