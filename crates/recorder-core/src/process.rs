//! Stopping a helper process together with everything it started.
//!
//! Package managers on Windows (Chocolatey, Scoop) install `ffmpeg.exe` as a
//! small launcher that runs the real ffmpeg as a child. Killing only the
//! launcher leaves ffmpeg running and holding our pipes open, so reader threads
//! never see EOF. On Windows every helper is therefore placed in a job object
//! that kills the whole tree when it is terminated or dropped.

use std::process::Child;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Kills a child process and its descendants.
pub struct ProcessTree {
    #[cfg(windows)]
    job: Option<win::Job>,
}

impl ProcessTree {
    /// Start tracking `child` (call right after spawning it).
    pub fn track(child: &Child) -> Self {
        #[cfg(windows)]
        {
            let job = win::Job::for_child(child)
                .map_err(|e| log::warn!("could not create job object for helper process: {e}"))
                .ok();
            Self { job }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Self {}
        }
    }

    /// Kill `child` and anything it started, then reap it.
    pub fn kill(&mut self, child: &mut Child) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Join `threads`, giving up after `timeout` so a stuck pipe can never hang the
/// caller (threads still running are detached and end when their pipe closes).
pub fn join_bounded(threads: Vec<JoinHandle<()>>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    for t in threads {
        while !t.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if t.is_finished() {
            let _ = t.join();
        } else {
            log::warn!("helper thread did not stop in time; detaching it");
        }
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct Job(HANDLE);

    // The handle is only used for terminate/close, which are thread-safe.
    unsafe impl Send for Job {}

    impl Job {
        pub fn for_child(child: &Child) -> windows::core::Result<Self> {
            unsafe {
                let job = Job(CreateJobObjectW(None, PCWSTR::null())?);
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )?;
                AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle()))?;
                Ok(job)
            }
        }

        pub fn terminate(&self) {
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // KILL_ON_JOB_CLOSE: closing the last handle kills anything left.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}
