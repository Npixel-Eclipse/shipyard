use super::run_batches::DepthGuard;
use crate::error;
use crate::scheduler::graph::{Edges, StepGraph, overlap, set, unset};
use crate::scheduler::{Batches, Execution, Step};
use crate::world::World;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{
    AtomicU32, AtomicUsize,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::Mutex;

/// Longest step a thread takes while one of its own steps is waiting, in the unit of `Batches::costs`.
const NESTED_LIMIT: u32 = 20 * 16;

/// Stack a job taken while waiting inside of another one uses at least, in bytes.
const NESTED_STACK: usize = 256;

std::thread_local! {
    /// Highest stack address a job of this thread started at.
    static STACK_TOP: Cell<usize> = const { Cell::new(0) };
}

/// Returns `true` when this job was taken by a thread waiting for something else.
///
/// Such a thread is deeper in its stack than one looking for its next job.
/// Being wrong only changes which step runs.
#[inline(never)]
fn is_nested() -> bool {
    let marker = 0u8;
    let address = core::hint::black_box(&raw const marker) as usize;
    let nested = STACK_TOP.with(|top| {
        top.set(top.get().max(address));
        address + NESTED_STACK < top.get()
    });

    nested || DepthGuard::depth() > 0
}

struct State {
    /// Steps that don't wait for anything, the one to start first at the end.
    ready: Vec<(u32, u32)>,
    waits_for: Vec<u32>,
    /// One bit per step.
    running: Vec<u64>,
    running_count: usize,
    /// Steps that aren't done.
    left: usize,
    /// Jobs spawned that didn't look for a step yet.
    spawned: usize,
    /// The calling thread is looking for a step.
    caller_idle: bool,
    error: Option<error::RunWorkload>,
    panicked: bool,
}

impl State {
    fn stopped(&self) -> bool {
        self.error.is_some() || self.panicked
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Taker {
    /// The thread that runs the workload.
    Caller,
    Worker,
    /// A worker waiting inside of another step.
    Nested,
}

struct Runner<'a, F> {
    graph: &'a StepGraph,
    edges: &'a Edges,
    /// Steps have to check that they can run next to the running ones, no edge keeps them apart.
    check_conflicts: bool,
    costs: &'a [AtomicU32],
    threads: usize,
    run: F,
    state: Mutex<State>,
    /// Changes each time a step ends.
    version: AtomicUsize,
}

/// Ends a step even when it panics, so the calling thread stops waiting for it.
struct Running<'a, 'b, F>(&'a Runner<'b, F>, usize);
impl<F> Drop for Running<'_, '_, F> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut state = self.0.state.lock().unwrap();
            state.panicked = true;
            unset(&mut state.running, self.1);
            state.running_count -= 1;
            drop(state);
            self.0.version.fetch_add(1, Release);
        }
    }
}

impl<F: Fn(Step, usize) -> Result<(), error::RunWorkload> + Sync> Runner<'_, F> {
    fn cost(&self, node: usize) -> u32 {
        match self.graph.nodes[node].step {
            Step::System(index) => self.costs[index].load(Relaxed),
            Step::Regroup(_) => 0,
        }
    }

    fn insert_ready(&self, state: &mut State, node: usize) {
        let entry = (self.edges.ranks[node].load(Relaxed), node as u32);
        let position = state.ready.partition_point(|other| *other < entry);
        state.ready.insert(position, entry);
    }

    fn fits(&self, node: usize, running: &[u64]) -> bool {
        !self.check_conflicts || !overlap(self.graph.conflicts(node), running)
    }

    fn take(&self, state: &mut State, taker: Taker) -> Option<usize> {
        if state.stopped() {
            return None;
        }
        let position = state.ready.iter().rposition(|&(_, node)| {
            let node = node as usize;
            (taker == Taker::Caller || !self.graph.nodes[node].thread_bound)
                && (taker != Taker::Nested || self.cost(node) <= NESTED_LIMIT)
                && self.fits(node, &state.running)
        })?;
        let node = state.ready.remove(position).1 as usize;
        set(&mut state.running, node);
        state.running_count += 1;

        Some(node)
    }

    /// Returns how many jobs to spawn so every step that can start does.
    fn missing_jobs(&self, state: &mut State) -> usize {
        if state.stopped() || state.ready.is_empty() {
            return 0;
        }
        let present = state.spawned + usize::from(state.caller_idle);
        let room = (self.threads + 1).saturating_sub(state.running_count);
        let mut startable = 0;
        if self.check_conflicts {
            let mut running = state.running.clone();
            for &(_, node) in state.ready.iter().rev() {
                let node = node as usize;
                if startable == room {
                    break;
                }
                if !self.graph.nodes[node].thread_bound && self.fits(node, &running) {
                    set(&mut running, node);
                    startable += 1;
                }
            }
        } else {
            startable = room.min(
                state
                    .ready
                    .iter()
                    .filter(|&&(_, node)| !self.graph.nodes[node as usize].thread_bound)
                    .count(),
            );
        }
        let missing = startable.saturating_sub(present);
        state.spawned += missing;

        missing
    }

    fn finish(&self, state: &mut State, node: usize, result: Result<(), error::RunWorkload>) {
        unset(&mut state.running, node);
        state.running_count -= 1;
        state.left -= 1;
        if let Err(err) = result {
            state.error.get_or_insert(err);
        }
        for &successor in &self.edges.successors[node] {
            let successor = successor as usize;
            state.waits_for[successor] -= 1;
            if state.waits_for[successor] == 0 {
                self.insert_ready(state, successor);
            }
        }
    }

    fn spawn<'scope>(&'scope self, scope: &rayon::Scope<'scope>, jobs: usize) {
        for _ in 0..jobs {
            scope.spawn(move |scope| {
                let taker = if is_nested() {
                    Taker::Nested
                } else {
                    Taker::Worker
                };
                let next = {
                    let mut state = self.state.lock().unwrap();
                    state.spawned -= 1;
                    self.take(&mut state, taker)
                };
                if let Some(node) = next {
                    self.run_from(scope, node, taker);
                }
            });
        }
    }

    /// Runs `node`, then the steps that can start after it.
    fn run_from<'scope>(&'scope self, scope: &rayon::Scope<'scope>, node: usize, taker: Taker) {
        let mut next = Some(node);
        while let Some(node) = next {
            let step = &self.graph.nodes[node];
            let result = {
                let _running = Running(self, node);
                (self.run)(step.step, step.run_if)
            };

            let jobs = {
                let mut state = self.state.lock().unwrap();
                self.finish(&mut state, node, result);
                // The step this thread is waiting inside of has to go on.
                next = if taker == Taker::Nested {
                    None
                } else {
                    self.take(&mut state, taker)
                };
                self.missing_jobs(&mut state)
            };
            self.version.fetch_add(1, Release);
            self.spawn(scope, jobs);
        }
    }

    fn run_caller<'scope>(&'scope self, scope: &rayon::Scope<'scope>) {
        let jobs = {
            let mut state = self.state.lock().unwrap();
            state.caller_idle = true;
            self.missing_jobs(&mut state)
        };
        self.spawn(scope, jobs);

        loop {
            let version = self.version.load(Acquire);
            let (next, jobs) = {
                let mut state = self.state.lock().unwrap();
                if state.left == 0 || (state.stopped() && state.running_count == 0) {
                    return;
                }
                let next = self.take(&mut state, Taker::Caller);
                state.caller_idle = next.is_none();
                // The step the caller was expected to take may still be there.
                let jobs = self.missing_jobs(&mut state);
                (next, jobs)
            };
            self.spawn(scope, jobs);
            if let Some(node) = next {
                self.run_from(scope, node, Taker::Caller);
                self.state.lock().unwrap().caller_idle = true;
                continue;
            }
            // Steps are short, staying awake is cheaper than being woken up.
            while self.version.load(Acquire) == version {
                if !matches!(rayon::yield_now(), Some(rayon::Yield::Executed)) {
                    core::hint::spin_loop();
                }
            }
        }
    }
}

/// Updates how long the workload lasts after each step starts.
fn update_ranks(graph: &StepGraph, edges: &Edges, cost: impl Fn(Step) -> u32) {
    for (node, successors) in edges.successors.iter().enumerate().rev() {
        let after = successors
            .iter()
            .map(|&successor| edges.ranks[successor as usize].load(Relaxed))
            .max()
            .unwrap_or(0);
        // Longer chains come first even before anything was measured.
        let cost = cost(graph.nodes[node].step) + 1;
        edges.ranks[node].store(after.saturating_add(cost), Relaxed);
    }
}

impl World {
    /// Runs the steps without batches, each one as soon as it can start.
    pub(super) fn run_graph(
        &self,
        batches: &Batches,
        execution: Execution,
        costs: &[AtomicU32],
        run: &(impl Fn(Step, usize) -> Result<(), error::RunWorkload> + Sync),
    ) -> Result<(), error::RunWorkload> {
        let graph = batches
            .graph
            .as_ref()
            .expect("the workload wasn't built to run without batches");
        let declared = execution == Execution::Declared;
        let edges = if declared {
            &graph.declared
        } else {
            &graph.pinned
        };
        if edges.runs.fetch_add(1, Relaxed) % 64 == 0 {
            update_ranks(graph, edges, |step| match step {
                Step::System(index) => costs[index].load(Relaxed),
                Step::Regroup(_) => 0,
            });
        }

        let runner = Runner {
            graph,
            edges,
            check_conflicts: declared,
            costs,
            threads: self
                .thread_pool
                .as_ref()
                .map_or_else(rayon::current_num_threads, |pool| {
                    pool.current_num_threads()
                }),
            run,
            state: Mutex::new(State {
                ready: Vec::new(),
                waits_for: edges.waits_for.clone(),
                running: vec![0; graph.words],
                running_count: 0,
                left: graph.nodes.len(),
                spawned: 0,
                caller_idle: false,
                error: None,
                panicked: false,
            }),
            version: AtomicUsize::new(0),
        };
        {
            let mut state = runner.state.lock().unwrap();
            for (node, &waits_for) in edges.waits_for.iter().enumerate() {
                if waits_for == 0 {
                    runner.insert_ready(&mut state, node);
                }
            }
        }
        self.in_place_scope(|scope| runner.run_caller(scope));

        match runner.state.into_inner().unwrap().error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}
