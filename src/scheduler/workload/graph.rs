//! Runs a workload without batches: a step starts once the steps it waits for are done.
//!
//! It can also be done for a part of the workload, the other batches run one after the other around it.
//!
//! The batches are still planned, they give the order of the steps.
//! Two steps keep that order when one was declared after the other. Other steps that can't run
//! together either keep it too ([`Execution::Pinned`](crate::scheduler::Execution)) or only stay apart ([`Execution::Declared`](crate::scheduler::Execution)).

use super::create_workload::{check_conflict, is_thread_bound};
use crate::ShipHashMap;
use crate::error;
use crate::scheduler::info::{BatchInfo, OccurrenceRef, Predecessor, TypeInfo};
use crate::scheduler::{Batches, Step};
use crate::storage::StorageId;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicU32, AtomicUsize};

/// Steps of consecutive batches and what each one waits for.
pub(crate) struct StepGraph {
    /// The batches these steps come from.
    pub(crate) range: Range<usize>,
    /// In the order of the batches, edges always point forward.
    pub(crate) nodes: Vec<GraphNode>,
    pub(crate) declared: Edges,
    pub(crate) pinned: Edges,
    /// For each node, the nodes it can't run together with. `words` words per node.
    pub(crate) conflicts: Vec<u64>,
    pub(crate) words: usize,
}

pub(crate) struct GraphNode {
    pub(crate) step: Step,
    /// Index into `systems_run_if`, `usize::MAX` without a condition.
    pub(crate) run_if: usize,
    pub(crate) thread_bound: bool,
}

#[derive(Default)]
pub(crate) struct Edges {
    pub(crate) successors: Vec<Vec<u32>>,
    /// How many nodes each node waits for.
    pub(crate) waits_for: Vec<u32>,
    /// Time from the start of each node to the end of the workload, in the unit of `Batches::costs`.
    pub(crate) ranks: Vec<AtomicU32>,
    /// How many times these edges were run, `ranks` are only updated once in a while.
    pub(crate) runs: AtomicUsize,
}

pub(crate) fn set(bits: &mut [u64], index: usize) {
    bits[index / 64] |= 1 << (index % 64);
}

pub(crate) fn unset(bits: &mut [u64], index: usize) {
    bits[index / 64] &= !(1 << (index % 64));
}

pub(crate) fn has(bits: &[u64], index: usize) -> bool {
    bits[index / 64] & (1 << (index % 64)) != 0
}

pub(crate) fn overlap(a: &[u64], b: &[u64]) -> bool {
    a.iter().zip(b).any(|(a, b)| a & b != 0)
}

impl StepGraph {
    /// Makes a graph for each run of batches whose systems are all `non_batch`, indexed by occurrence.
    pub(super) fn split(
        batches: &Batches,
        batches_info: &[BatchInfo],
        non_batch: &[bool],
        ordered_reads: &[StorageId],
    ) -> Result<Vec<StepGraph>, error::AddWorkload> {
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for (batch, info) in batches_info.iter().enumerate() {
            let count = info.systems().count();
            let free = info
                .systems()
                .filter(|system| non_batch[system.occurrence.id])
                .count();
            if free == 0 {
                continue;
            }
            if free != count {
                return Err(error::AddWorkload::MixedBatch(
                    info.systems()
                        .map(|system| alloc::format!("{:?}", system.name))
                        .collect(),
                ));
            }
            // Batches of regroups between two parts belong to them.
            match ranges.last_mut() {
                Some(last)
                    if batches_info[last.end..batch]
                        .iter()
                        .all(|info| info.systems().next().is_none()) =>
                {
                    last.end = batch + 1;
                }
                _ => ranges.push(batch..batch + 1),
            }
        }

        Ok(ranges
            .into_iter()
            .map(|range| StepGraph::new(batches, batches_info, range, ordered_reads))
            .collect())
    }

    /// `ordered_reads` are the storages whose readers keep their order too when pinned.
    fn new(
        batches: &Batches,
        batches_info: &[BatchInfo],
        range: Range<usize>,
        ordered_reads: &[StorageId],
    ) -> StepGraph {
        // What each step borrows and waits for.
        let mut systems: ShipHashMap<usize, (&[TypeInfo], &[Predecessor])> = ShipHashMap::new();
        let mut regroups: ShipHashMap<usize, (&[TypeInfo], &[Predecessor])> = ShipHashMap::new();
        for info in batches_info {
            for system in info.systems() {
                let occurrence = &system.occurrence;
                systems.insert(occurrence.id, (&occurrence.footprint, &occurrence.after));
            }
            for regroup in &info.regroups {
                regroups.insert(
                    regroup.occurrence.id,
                    (&regroup.borrow, &regroup.occurrence.after),
                );
            }
        }

        let mut nodes = Vec::new();
        let mut planned = Vec::new();
        let mut indexes: ShipHashMap<(bool, usize), usize> = ShipHashMap::new();
        let batches = batches
            .parallel
            .iter()
            .zip(&batches.parallel_run_if)
            .zip(&batches.parallel_occurrences);
        for (batch, ((single, others), (single_run_if, run_ifs))) in batches
            .clone()
            .map(|(steps, _)| steps)
            .enumerate()
            .skip(range.start)
            .take(range.len())
        {
            let (_, (single_occurrence, occurrences)) = batches.clone().nth(batch).unwrap();
            let steps = single
                .iter()
                .map(|step| (*step, *single_run_if, *single_occurrence))
                .chain(
                    others
                        .iter()
                        .zip(run_ifs)
                        .zip(occurrences)
                        .map(|((step, run_if), occurrence)| (*step, *run_if, *occurrence)),
                );
            for (step, run_if, occurrence) in steps {
                let (key, (footprint, after)) = match step {
                    Step::System(_) => ((true, occurrence), systems[&occurrence]),
                    Step::Regroup(index) => ((false, index), regroups[&index]),
                };
                indexes.insert(key, nodes.len());
                planned.push((batch, footprint, after));
                nodes.push(GraphNode {
                    step,
                    run_if,
                    thread_bound: is_thread_bound(footprint),
                });
            }
        }

        let words = nodes.len().div_ceil(64);
        let mut conflicts = vec![0; words * nodes.len()];
        let mut declared = Vec::new();
        let mut pinned = Vec::new();
        for (node, &(batch, footprint, after)) in planned.iter().enumerate() {
            let mut waits = vec![0; words];
            for predecessor in after {
                let key = match predecessor.occurrence {
                    OccurrenceRef::System(id) => (true, id),
                    OccurrenceRef::Regroup(id) => (false, id),
                };
                // Batches before this part are done when it starts.
                let Some(&before) = indexes.get(&key) else {
                    continue;
                };
                assert!(
                    before < node,
                    "a step is planned after the ones it waits for"
                );
                set(&mut waits, before);
            }
            declared.push(waits.clone());

            for (before, &(before_batch, before_footprint, _)) in
                planned.iter().enumerate().take(node)
            {
                let conflict = check_conflict(footprint, 0, before_footprint).is_some();
                if conflict {
                    set(&mut conflicts[before * words..][..words], node);
                    set(&mut conflicts[node * words..][..words], before);
                }
                let borrows = |footprint: &[TypeInfo], storage: &StorageId| {
                    footprint.iter().any(|info| info.storage_id == *storage)
                };
                if before_batch != batch
                    && (conflict
                        || ordered_reads.iter().any(|storage| {
                            borrows(footprint, storage) && borrows(before_footprint, storage)
                        }))
                {
                    set(&mut waits, before);
                }
            }
            pinned.push(waits);
        }

        StepGraph {
            range,
            nodes,
            declared: Edges::new(&declared),
            pinned: Edges::new(&pinned),
            conflicts,
            words,
        }
    }

    pub(crate) fn conflicts(&self, node: usize) -> &[u64] {
        &self.conflicts[node * self.words..][..self.words]
    }
}

impl Edges {
    /// Keeps the edges that aren't implied by others.
    fn new(waits: &[Vec<u64>]) -> Edges {
        let mut edges = Edges {
            successors: vec![Vec::new(); waits.len()],
            waits_for: vec![0; waits.len()],
            ranks: waits.iter().map(|_| AtomicU32::new(0)).collect(),
            runs: AtomicUsize::new(0),
        };
        let mut all_before: Vec<Vec<u64>> = Vec::new();
        for (node, waits) in waits.iter().enumerate() {
            let mut before = vec![0; waits.len()];
            for other in (0..node).rev().filter(|&other| has(waits, other)) {
                if !has(&before, other) {
                    edges.successors[other].push(node as u32);
                    edges.waits_for[node] += 1;
                    set(&mut before, other);
                    for (word, other) in before.iter_mut().zip(&all_before[other]) {
                        *word |= other;
                    }
                }
            }
            all_before.push(before);
        }

        edges
    }
}
