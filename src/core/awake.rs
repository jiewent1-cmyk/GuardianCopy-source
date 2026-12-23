//! Keeps the Mac from falling asleep while a task runs.

use std::process::{Child, Command};

/// Idle sleep is off until this is dropped. Closing the lid still puts the Mac to sleep.
pub struct StayAwake(Option<Child>);

impl StayAwake {
    pub fn new() -> Self {
        // `-w` ends caffeinate together with this process, even after a crash.
        let pid = std::process::id().to_string();
        Self(Command::new("/usr/bin/caffeinate").args(["-i", "-m", "-w", &pid]).spawn().ok())
    }

    pub fn is_active(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for StayAwake {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
