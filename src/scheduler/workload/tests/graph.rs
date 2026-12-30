//! Workloads run without batches.

use super::pending::{read_a, write_a};
use super::*;
use crate::error;
use crate::scheduler::Execution;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Mutex;
use std::time::Instant;

const ORDERS: [Execution; 2] = [Execution::Pinned, Execution::Declared];

/// Waits until `count` jobs arrived, returns `false` if they don't within `limit`.
fn meet(arrived: &AtomicUsize, count: usize, limit: Duration) -> bool {
    arrived.fetch_add(1, Ordering::SeqCst);
    let start = Instant::now();
    while arrived.load(Ordering::SeqCst) < count {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

/// Asserts that a system runs alongside one of an earlier batch it has no reason to wait for.
#[test]
fn starts_next_to_an_earlier_batch() {
    for (execution, together) in [
        (Execution::Batches, false),
        (Execution::LongestFirst, false),
        (Execution::Pinned, true),
        (Execution::Declared, true),
    ] {
        let world = World::new();
        let arrived = Arc::new(AtomicUsize::new(0));
        let met = Arc::new(AtomicUsize::new(0));
        let limit = if together { 5000 } else { 50 };
        let job = |arrived: &Arc<AtomicUsize>, met: &Arc<AtomicUsize>| {
            let (arrived, met) = (arrived.clone(), met.clone());
            move || {
                let limit = Duration::from_millis(limit);
                met.fetch_add(meet(&arrived, 2, limit) as usize, Ordering::SeqCst);
            }
        };
        let (first, third) = (job(&arrived, &met), job(&arrived, &met));
        Workload::new("w")
            .with_system(move |_: ViewMut<'_, A>| first())
            .with_system(|_: ViewMut<'_, B>| {})
            .with_system(move |_: ViewMut<'_, B>, _: View<'_, C>| third())
            .without_batches()
            .add_to_world(&world)
            .unwrap();
        world.run_workload_as("w", execution).unwrap();
        assert_eq!(met.load(Ordering::SeqCst) == 2, together, "{execution:?}");
    }
}

/// Asserts that systems without constraints run after the ones listed before them that they conflict with.
#[test]
fn keeps_order_and_conflicts() {
    type Log = Arc<Mutex<Vec<(usize, bool)>>>;
    fn system(workload: Workload, log: &Log, id: usize) -> Workload {
        let log = log.clone();
        let run = move || {
            log.lock().unwrap().push((id, true));
            for _ in 0..(id * 37 % 11) * 200 {
                core::hint::spin_loop();
            }
            log.lock().unwrap().push((id, false));
        };
        macro_rules! add {
            ($($view: ty),*) => {
                workload.with_system(move |$(_: $view),*| run())
            };
        }
        match id {
            0 => add!(ViewMut<'_, A>),
            1 => add!(ViewMut<'_, B>),
            2 => add!(View<'_, A>, ViewMut<'_, C>),
            3 => add!(View<'_, A>, View<'_, B>),
            4 => add!(View<'_, C>, ViewMut<'_, D>),
            _ => add!(AllStoragesViewMut<'_>),
        }
    }

    for execution in ORDERS {
        let world = World::new();
        let log: Log = Default::default();
        let mut workload = Workload::new("w");
        for id in 0..6 {
            workload = system(workload, &log, id);
        }
        workload.without_batches().add_to_world(&world).unwrap();
        for _ in 0..500 {
            log.lock().unwrap().clear();
            world.run_workload_as("w", execution).unwrap();
            let log = log.lock().unwrap();
            assert_eq!(log.len(), 12);
            let at = |id, start| log.iter().position(|entry| *entry == (id, start)).unwrap();
            // Without tags every conflict has an order: the one the systems are listed in.
            for (before, after) in [
                (0, 2),
                (0, 3),
                (1, 3),
                (2, 4),
                (0, 5),
                (1, 5),
                (3, 5),
                (4, 5),
            ] {
                assert!(
                    at(before, false) < at(after, true),
                    "{before} {after} {log:?}"
                );
            }
        }
    }
}

/// Asserts that systems without an order between them never run together when they conflict,
/// and that `Pinned` keeps the order of the batches.
#[test]
fn undeclared_conflicts_stay_apart() {
    for execution in ORDERS {
        let world = World::new();
        let running = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut workload = Workload::new("w").with_system((|| {}).tag("first"));
        macro_rules! add {
            ($($id: literal)*) => {$({
                let (running, order) = (running.clone(), order.clone());
                // Having a constraint takes a system out of the implicit order.
                workload = workload.with_system((move |_: ViewMut<'_, A>| {
                    assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0);
                    std::thread::sleep(Duration::from_micros(20 * (8 - $id)));
                    order.lock().unwrap().push($id);
                    running.fetch_sub(1, Ordering::SeqCst);
                }).after_all("first"));
            })*};
        }
        add!(0 1 2 3 4 5 6 7);
        workload.without_batches().add_to_world(&world).unwrap();
        for _ in 0..200 {
            world.run_workload_as("w", execution).unwrap();
            let mut order = core::mem::take(&mut *order.lock().unwrap());
            if execution == Execution::Declared {
                order.sort();
            }
            assert_eq!(order, [0, 1, 2, 3, 4, 5, 6, 7]);
        }
    }
}

/// Asserts that `ordered_reads` keeps the order readers get from the batches.
#[test]
fn ordered_reads_keep_their_order() {
    let world = World::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let log = |id: usize, wait: u64| {
        let order = order.clone();
        move || {
            std::thread::sleep(Duration::from_millis(wait));
            order.lock().unwrap().push(id);
        }
    };
    let (slow, quick) = (log(0, 5), log(1, 0));
    Workload::new("w")
        .with_system(|_: ViewMut<'_, B>| {})
        .with_system(move |_: View<'_, A>| slow())
        .with_system(move |_: View<'_, A>, _: ViewMut<'_, B>| quick())
        .without_batches()
        .ordered_reads::<A>()
        .add_to_world(&world)
        .unwrap();
    for _ in 0..20 {
        order.lock().unwrap().clear();
        world.run_workload("w").unwrap();
        assert_eq!(*order.lock().unwrap(), [0, 1]);
    }
}

/// Asserts that an error is returned and nothing waiting for the failed system runs.
#[test]
fn error_stops_the_workload() {
    for execution in ORDERS {
        let world = World::new();
        let after = Arc::new(AtomicUsize::new(0));
        let ran = after.clone();
        Workload::new("w")
            .with_system(|_: ViewMut<'_, A>| -> Result<(), error::SystemError> { Err("no".into()) })
            .with_system(|_: ViewMut<'_, B>| {})
            .with_system(move |_: View<'_, A>| {
                ran.fetch_add(1, Ordering::SeqCst);
            })
            .without_batches()
            .add_to_world(&world)
            .unwrap();
        for _ in 0..100 {
            let err = world.run_workload_as("w", execution).unwrap_err();
            assert!(matches!(err, error::RunWorkload::Run(_)));
        }
        assert_eq!(after.load(Ordering::SeqCst), 0);
    }
}

/// Asserts that a panic reaches the caller, and that the workload runs again after it.
#[test]
fn panic_reaches_the_caller() {
    for execution in ORDERS {
        let world = World::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let count = runs.clone();
        Workload::new("w")
            .with_system(|_: ViewMut<'_, B>| {})
            .with_system(|_: ViewMut<'_, C>| {})
            .with_system(move |_: ViewMut<'_, A>| {
                assert!(count.fetch_add(1, Ordering::SeqCst) % 2 == 1, "expected");
            })
            .with_system(|_: ViewMut<'_, A>| {})
            .without_batches()
            .add_to_world(&world)
            .unwrap();
        for _ in 0..20 {
            let run = || world.run_workload_as("w", execution);
            assert!(std::panic::catch_unwind(core::panic::AssertUnwindSafe(run)).is_err());
            run().unwrap();
        }
    }
}

/// Asserts that systems using rayon inside, on workers and on the calling thread, all finish.
#[test]
fn systems_with_parallel_work_inside() {
    use rayon::prelude::*;

    for execution in ORDERS {
        let world = World::new();
        let total = Arc::new(AtomicUsize::new(0));
        let work = |count: usize| {
            let total = total.clone();
            move || {
                let sum: usize = (0..count).into_par_iter().map(|i| i % 3).sum();
                total.fetch_add(sum.min(1), Ordering::SeqCst);
            }
        };
        let (a, b, c, d, e, f) = (
            work(9000),
            work(500),
            work(3000),
            work(20000),
            work(50),
            work(4000),
        );
        Workload::new("w")
            .with_system(move |_: ViewMut<'_, A>| a())
            .with_system(move |_: ViewMut<'_, B>| b())
            .with_system(move |_: ViewMut<'_, C>| c())
            .with_system(move |_: View<'_, A>, _: ViewMut<'_, D>| d())
            .with_system(move |_: AllStoragesViewMut<'_>| e())
            .with_system(move |_: View<'_, A>, _: View<'_, B>| f())
            .without_batches()
            .add_to_world(&world)
            .unwrap();
        for _ in 0..2000 {
            world.run_workload_as("w", execution).unwrap();
        }
        assert_eq!(total.load(Ordering::SeqCst), 12000);
    }
}

#[test]
fn into_non_batch_workload_runs_everything() {
    let world = World::new();
    world.add_workload(|| (write_a, read_a).into_non_batch_workload());
    world.run_default_workload().unwrap();
}

/// Asserts that only the nested workload runs without batches, between the ones around it.
#[test]
fn nested_workload_without_batches() {
    for (execution, together) in [
        (Execution::Batches, false),
        (Execution::Pinned, true),
        (Execution::Declared, true),
    ] {
        let world = World::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        let arrived: [Arc<AtomicUsize>; 2] = Default::default();
        let met: [Arc<AtomicUsize>; 2] = Default::default();
        // `first` and `third` of a part only run together without batches.
        macro_rules! part {
            ($index: literal, $wait: expr) => {{
                let (index, wait) = ($index, $wait);
                let job = |step: usize| {
                    let (log, arrived, met) =
                        (log.clone(), arrived[index].clone(), met[index].clone());
                    move || {
                        if step != 1 {
                            let limit = Duration::from_millis(if wait { 5000 } else { 50 });
                            met.fetch_add(meet(&arrived, 2, limit) as usize, Ordering::SeqCst);
                        }
                        log.lock().unwrap().push(index);
                    }
                };
                let (first, second, third) = (job(0), job(1), job(2));
                Workload::new(if index == 0 { "outer" } else { "inner" })
                    .with_system(move |_: ViewMut<'_, A>| first())
                    .with_system(move |_: ViewMut<'_, B>| second())
                    .with_system(move |_: ViewMut<'_, B>, _: View<'_, C>| third())
            }};
        }
        let outer = part!(0, false);
        let inner = part!(1, together).without_batches();
        let last = log.clone();
        (outer, inner, move || last.lock().unwrap().push(2))
            .into_sequential_workload()
            .rename("w")
            .add_to_world(&world)
            .unwrap();
        world.run_workload_as("w", execution).unwrap();
        assert_eq!(*log.lock().unwrap(), [0, 0, 0, 1, 1, 1, 2], "{execution:?}");
        let met = met.map(|met| met.load(Ordering::SeqCst) == 2);
        assert_eq!(met, [false, together], "{execution:?}");
    }
}

/// Asserts that a nested workload without batches has to be ordered with the systems around it.
#[test]
fn mixed_batch_is_an_error() {
    let world = World::new();
    let err = Workload::new("w")
        .with_system(|_: ViewMut<'_, A>| {})
        .with_workload((|_: ViewMut<'_, B>| {}).into_non_batch_workload())
        .add_to_world(&world)
        .unwrap_err();
    assert!(matches!(err, error::AddWorkload::MixedBatch(systems) if systems.len() == 2));
}
