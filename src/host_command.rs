//! Serializes the Windows inheritable-handle window for every host launch.
#[cfg(not(windows))]
pub(crate) use std::process::Command;

#[cfg(windows)]
use std::sync::{Mutex, MutexGuard};
#[cfg(windows)]
static INHERITANCE_LOCK: Mutex<()> = Mutex::new(());
#[cfg(all(windows, test))]
#[path = "host_command_telemetry.rs"]
pub(crate) mod telemetry;
#[cfg(windows)]
pub(crate) fn inheritance_lock() -> MutexGuard<'static, ()> {
    let guard = INHERITANCE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    guard
}
/// `None` means another launch owns the window at this very attempt.
#[cfg(all(windows, test))]
fn try_inheritance_lock() -> Option<MutexGuard<'static, ()>> {
    match INHERITANCE_LOCK.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(poison)) => Some(poison.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}
#[cfg(all(windows, test))]
pub(crate) fn inheritance_is_locked() -> bool {
    INHERITANCE_LOCK.try_lock().is_err()
}

#[cfg(windows)]
#[derive(Debug)]
pub(crate) struct Command {
    inner: std::process::Command,
    explicit_stdio: [bool; 3],
}

#[cfg(windows)]
impl Command {
    pub(crate) fn new(program: impl AsRef<std::ffi::OsStr>) -> Self {
        Self {
            inner: std::process::Command::new(program),
            explicit_stdio: [false; 3],
        }
    }
    pub(crate) fn arg(&mut self, arg: impl AsRef<std::ffi::OsStr>) -> &mut Self {
        self.inner.arg(arg);
        self
    }
    pub(crate) fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.inner.args(args);
        self
    }
    pub(crate) fn env(
        &mut self,
        key: impl AsRef<std::ffi::OsStr>,
        value: impl AsRef<std::ffi::OsStr>,
    ) -> &mut Self {
        self.inner.env(key, value);
        self
    }
    pub(crate) fn env_remove(&mut self, key: impl AsRef<std::ffi::OsStr>) -> &mut Self {
        self.inner.env_remove(key);
        self
    }
    #[cfg(test)]
    pub(crate) fn env_clear(&mut self) -> &mut Self {
        self.inner.env_clear();
        self
    }
    pub(crate) fn current_dir(&mut self, dir: impl AsRef<std::path::Path>) -> &mut Self {
        self.inner.current_dir(dir);
        self
    }
    pub(crate) fn stdin(&mut self, io: std::process::Stdio) -> &mut Self {
        self.explicit_stdio[0] = true;
        self.inner.stdin(io);
        self
    }
    pub(crate) fn stdout(&mut self, io: std::process::Stdio) -> &mut Self {
        self.explicit_stdio[1] = true;
        self.inner.stdout(io);
        self
    }
    pub(crate) fn stderr(&mut self, io: std::process::Stdio) -> &mut Self {
        self.explicit_stdio[2] = true;
        self.inner.stderr(io);
        self
    }
    pub(crate) fn creation_flags(&mut self, flags: u32) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.inner.creation_flags(flags);
        self
    }
    fn defaults(&mut self, capture: bool) {
        use std::process::Stdio;
        if !self.explicit_stdio[0] {
            self.inner.stdin(if capture {
                Stdio::null()
            } else {
                Stdio::inherit()
            });
        }
        if !self.explicit_stdio[1] {
            self.inner.stdout(if capture {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        }
        if !self.explicit_stdio[2] {
            self.inner.stderr(if capture {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        }
    }
    pub(crate) fn spawn(&mut self) -> std::io::Result<std::process::Child> {
        self.defaults(false);
        #[cfg(not(test))]
        let _guard = inheritance_lock();
        #[cfg(test)]
        let _guard = telemetry::acquire("command_spawn");
        self.inner.spawn()
    }
    pub(crate) fn output(&mut self) -> std::io::Result<std::process::Output> {
        self.defaults(true);
        let child = {
            #[cfg(not(test))]
            let _guard = inheritance_lock();
            #[cfg(test)]
            let _guard = telemetry::acquire("command_output");
            self.inner.spawn()?
        };
        // Waiting under the launch lock can deadlock a child calling the host.
        child.wait_with_output()
    }
    #[cfg(test)]
    pub(crate) fn status(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.spawn()?.wait()
    }
}

// Read-only access preserves the standard inspection APIs without exposing a
// mutable Command through which a caller could bypass guarded creation.
#[cfg(windows)]
impl std::ops::Deref for Command {
    type Target = std::process::Command;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(any(not(windows), test))]
pub(crate) fn spawn_shared(command: &mut Command) -> std::io::Result<shared_child::SharedChild> {
    #[cfg(windows)]
    {
        command.defaults(false);
        let _guard = telemetry::acquire("shared_child_spawn");
        shared_child::SharedChild::spawn(&mut command.inner)
    }
    #[cfg(not(windows))]
    shared_child::SharedChild::spawn(command)
}

#[cfg(all(windows, test))]
pub(crate) fn reference_output(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Output> {
    // These two differential fixtures use the standard capture defaults.
    // Call std directly for quoting/environment/resolution, never hold the
    // inheritance lock while collecting even a supposedly short output.
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = {
        let _guard = telemetry::acquire("reference_output");
        command.spawn()?
    };
    child.wait_with_output()
}
