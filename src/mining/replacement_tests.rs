use super::*;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(5);

// The same single-solution fixture as tools/check_worker_replacement.py.
fn template() -> BlockTemplate {
    let mut pre_hash = [0; 32];
    pre_hash[31] = 4;
    let target = hash_nonce(&pre_hash, 46);
    BlockTemplate {
        pre_hash,
        target,
        ..Default::default()
    }
}

fn pending(block: BlockTemplate) -> (MiningJob, ShareSender) {
    let (send, shares) = ShareSender::channel(1, block.target);
    let job = MiningJob {
        id: 8,
        shares,
        block,
        stopped: send.stopped.clone(),
        started_at: Instant::now(),
        lanes: vec![],
        pause: send.pause.clone(),
    };
    (job, send)
}

// Hold host readback after the GPU command has been issued. This forces
// replacement to start with an empty queue, independently of device speed.
#[cfg(any(
    all(target_os = "macos", feature = "metal-gpu"),
    all(any(windows, target_os = "linux"), feature = "amd-opencl"),
    all(
        feature = "nvidia-cuda",
        target_arch = "x86_64",
        any(windows, target_os = "linux")
    )
))]
pub(crate) async fn check_in_flight_solution(backend: &Backend) {
    let (launched, dispatched) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let hold = Box::new(move || {
        launched.send(()).unwrap();
        wait.recv_timeout(DEADLINE)
            .expect("readback was not released");
    });
    match backend {
        #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
        Backend::Amd { gpu, .. } => gpu.lock().unwrap().after_dispatch = Some(hold),
        #[cfg(all(
            feature = "nvidia-cuda",
            target_arch = "x86_64",
            any(windows, target_os = "linux")
        ))]
        Backend::Nvidia { gpu, .. } => gpu.lock().unwrap().after_dispatch = Some(hold),
        #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
        Backend::Metal { gpu, .. } => gpu.lock().unwrap().after_dispatch = Some(hold),
        Backend::Cpu { .. } => unreachable!(),
    }
    let block = template();
    let mut job = MiningJob::start(
        8,
        block,
        [255; 32],
        0..=127,
        backend,
        Instant::now(),
        Duration::ZERO,
    );
    timeout(DEADLINE, dispatched).await.unwrap().unwrap();
    assert!(job.shares.is_empty());
    {
        let candidate = job.final_candidate(&block);
        tokio::pin!(candidate);
        assert!(futures_util::poll!(&mut candidate).is_pending());
        release.send(()).unwrap();
        assert_eq!(timeout(DEADLINE, candidate).await.unwrap(), Some(46));
    }
    assert_eq!(
        timeout(DEADLINE, job.finish())
            .await
            .unwrap()
            .unwrap()
            .hashes,
        128
    );
}

// Also called by each GPU's hardware test. 65 hits cannot all fit in the
// 64-slot queue, even if the producer finishes the batch before we run.
pub(crate) async fn check_queued_solution(backend: &Backend) {
    let block = template();
    let mut job = MiningJob::start(
        8,
        block,
        [255; 32],
        0..=64,
        backend,
        Instant::now(),
        Duration::ZERO,
    );
    timeout(DEADLINE, async {
        while job.shares.len() < job.shares.max_capacity() {
            assert!(!job.shares.is_closed());
            tokio::task::yield_now().await;
        }
        assert_eq!(job.final_candidate(&block).await, Some(46));
        assert!(job.shares.is_closed());
        assert_eq!(job.finish().await.unwrap().hashes, 65);
    })
    .await
    .expect("replacement stalled with a full queue");
}

#[tokio::test]
async fn cpu_preserves_queued_block_and_counts_each_lane_once() {
    for (threads, hash) in [
        (1, CpuHash::Sha2),
        (4, CpuHash::Sha2),
        (1, CpuHash::Prefix8),
        (4, CpuHash::Prefix8),
    ] {
        let completed = Arc::new(AtomicU64::new(0));
        let mut control = CpuControl::default();
        control.hash = hash;
        check_queued_solution(&Backend::Cpu {
            threads: NonZeroUsize::new(threads).unwrap(),
            control: Arc::new(control),
            completed: completed.clone(),
        })
        .await;
        assert_eq!(completed.load(Ordering::Relaxed), 65);
    }
}

#[tokio::test]
async fn replacement_releases_a_blocked_solution_sender() {
    let block = template();
    let (mut job, send) = pending(block);
    send.tx.try_send(0).unwrap();
    let (ready, blocked) = tokio::sync::oneshot::channel();
    job.lanes.push(tokio::spawn(async move {
        let solution = send.tx.send(46);
        tokio::pin!(solution);
        assert!(futures_util::poll!(&mut solution).is_pending());
        ready.send(()).unwrap();
        solution.await.unwrap();
        Ok(2)
    }));
    blocked.await.unwrap();
    assert_eq!(
        timeout(DEADLINE, job.final_candidate(&block))
            .await
            .unwrap(),
        Some(46)
    );
    assert_eq!(job.finish().await.unwrap().hashes, 2);
}

#[tokio::test]
async fn last_gpu_batch_returns_after_cancellation_and_only_queues_the_block() {
    let block = template();
    let (mut job, send) = pending(block);
    // Start the replacement while no result is available yet.
    let candidate = job.final_candidate(&block);
    tokio::pin!(candidate);
    assert!(futures_util::poll!(&mut candidate).is_pending());
    assert!(send.stopped());
    let producer = tokio::task::spawn_blocking(move || {
        // A one-slot queue can finish without a reader only if ordinary
        // shares on both sides of the solution are skipped.
        send.submit_gpu_batch(&block.pre_hash, &[255; 32], 40, 12, &[0, 6, 11])
    });
    assert!(timeout(DEADLINE, producer).await.unwrap().unwrap().unwrap());
    assert_eq!(timeout(DEADLINE, candidate).await.unwrap(), Some(46));
}

#[tokio::test]
async fn empty_queue_ordinary_share_and_already_sent_solution_do_not_submit_again() {
    let block = template();
    for queued in [None, Some(0), Some(46)] {
        let (mut job, send) = pending(block);
        if let Some(nonce) = queued {
            send.tx.try_send(nonce).unwrap();
            if nonce == 46 {
                assert_eq!(job.shares.recv().await, Some(46));
            }
        }
        drop(send);
        assert_eq!(
            timeout(DEADLINE, job.final_candidate(&block))
                .await
                .unwrap(),
            None
        );
    }
}

#[tokio::test]
async fn changed_template_or_hard_stop_discards_pending_results() {
    let block = template();
    for next in [
        Some(BlockTemplate {
            pre_hash: [1; 32],
            ..block
        }),
        Some(BlockTemplate {
            target: [255; 32],
            ..block
        }),
        Some(BlockTemplate {
            parent: [1; 32],
            ..block
        }),
        Some(BlockTemplate { height: 2, ..block }),
        Some(BlockTemplate {
            not_before: 1,
            ..block
        }),
        None, // Idle or disconnect
    ] {
        let (mut job, send) = pending(block);
        send.tx.try_send(46).unwrap();
        if let Some(next) = next {
            assert_eq!(
                timeout(DEADLINE, job.final_candidate(&next)).await.unwrap(),
                None
            );
        }
        job.finish().await.unwrap();
        assert!(send.stopped() && send.tx.is_closed());
    }
}

#[test]
fn gpu_results_are_still_checked_during_replacement() {
    let block = template();
    let (job, send) = pending(block);
    job.stopped.store(true, Ordering::Relaxed);
    assert!(
        send.submit_gpu_batch(&block.pre_hash, &[255; 32], 0, 1, &[1])
            .is_err()
    );
    assert!(
        send.submit_gpu_batch(&block.pre_hash, &[0; 32], 0, 1, &[0])
            .is_err()
    );
}
