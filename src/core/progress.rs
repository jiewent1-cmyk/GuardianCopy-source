use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Pending = 0,
    Writing = 1,
    Verifying = 2,
    Done = 3,
    Failed = 4,
    Cancelled = 5,
    /// The target is unplugged; it goes on when it comes back.
    Offline = 6,
}

/// Live counters for one target. The copy threads write them and the UI polls them,
/// so reporting progress never blocks the pipeline.
#[derive(Debug, Default)]
pub struct TargetProgress {
    /// Bytes of the current file written / read back in the current attempt.
    file_written: AtomicU64,
    file_verified: AtomicU64,
    /// Everything ever written / read back, retries included. Used for throughput.
    total_written: AtomicU64,
    total_verified: AtomicU64,
    /// Bytes of the files that are finished: verified copies and failures.
    good: AtomicU64,
    bad: AtomicU64,
    phase: AtomicU8,
    succeeded: AtomicUsize,
    failed: AtomicUsize,
}

impl TargetProgress {
    pub fn begin_attempt(&self) {
        self.file_written.store(0, Ordering::Relaxed);
        self.file_verified.store(0, Ordering::Relaxed);
        self.set_phase(Phase::Writing);
    }

    pub fn add_written(&self, bytes: u64) {
        self.file_written.fetch_add(bytes, Ordering::Relaxed);
        self.total_written.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_verified(&self, bytes: u64) {
        self.file_verified.fetch_add(bytes, Ordering::Relaxed);
        self.total_verified.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn set_phase(&self, phase: Phase) {
        self.phase.store(phase as u8, Ordering::Relaxed);
    }

    /// Closes the current file. A cancelled file is not counted as progress.
    pub fn settle(&self, phase: Phase, file_bytes: u64) {
        if phase != Phase::Cancelled {
            self.file_written.store(0, Ordering::Relaxed);
            self.file_verified.store(0, Ordering::Relaxed);
            let settled = if phase == Phase::Done { &self.good } else { &self.bad };
            settled.fetch_add(file_bytes, Ordering::Relaxed);
        }
        match phase {
            Phase::Done => self.succeeded.fetch_add(1, Ordering::Relaxed),
            Phase::Failed => self.failed.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
        self.set_phase(phase);
    }

    /// Drops the current file without counting it: it will be copied again later.
    pub fn rewind(&self, phase: Phase) {
        self.file_written.store(0, Ordering::Relaxed);
        self.file_verified.store(0, Ordering::Relaxed);
        self.set_phase(phase);
    }

    /// Takes back a finished file that turned out to be missing.
    pub fn reopen(&self, file_bytes: u64) {
        self.good.fetch_sub(file_bytes, Ordering::Relaxed);
        self.succeeded.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::Relaxed) {
            1 => Phase::Writing,
            2 => Phase::Verifying,
            3 => Phase::Done,
            4 => Phase::Failed,
            5 => Phase::Cancelled,
            6 => Phase::Offline,
            _ => Phase::Pending,
        }
    }

    pub fn file_written(&self) -> u64 {
        self.file_written.load(Ordering::Relaxed)
    }
    pub fn file_verified(&self) -> u64 {
        self.file_verified.load(Ordering::Relaxed)
    }
    pub fn total_written(&self) -> u64 {
        self.total_written.load(Ordering::Relaxed)
    }
    pub fn total_verified(&self) -> u64 {
        self.total_verified.load(Ordering::Relaxed)
    }
    pub fn succeeded(&self) -> usize {
        self.succeeded.load(Ordering::Relaxed)
    }
    pub fn failed(&self) -> usize {
        self.failed.load(Ordering::Relaxed)
    }
    pub fn written_overall(&self) -> u64 {
        self.good.load(Ordering::Relaxed) + self.file_written()
    }
    pub fn verified_overall(&self) -> u64 {
        self.good.load(Ordering::Relaxed) + self.file_verified()
    }
    /// Bytes of the files that failed. They never count as written or verified.
    pub fn failed_bytes(&self) -> u64 {
        self.bad.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_restarts_the_file_but_keeps_throughput_totals() {
        let p = TargetProgress::default();
        p.begin_attempt();
        p.add_written(70);
        p.begin_attempt();
        p.add_written(100);
        assert_eq!(p.file_written(), 100);
        assert_eq!(p.total_written(), 170);
        p.settle(Phase::Done, 100);
        assert_eq!(p.written_overall(), 100);
        assert_eq!(p.succeeded(), 1);
    }

    #[test]
    fn failed_file_does_not_count_as_written() {
        let p = TargetProgress::default();
        p.begin_attempt();
        p.add_written(100);
        p.settle(Phase::Failed, 100);
        assert_eq!((p.written_overall(), p.verified_overall()), (0, 0));
        assert_eq!(p.failed_bytes(), 100);
    }

    #[test]
    fn cancelled_file_is_not_counted_as_settled() {
        let p = TargetProgress::default();
        p.begin_attempt();
        p.add_written(40);
        p.settle(Phase::Cancelled, 100);
        assert_eq!(p.written_overall(), 40);
        assert_eq!(p.verified_overall(), 0);
        assert_eq!(p.succeeded() + p.failed(), 0);
    }
}
