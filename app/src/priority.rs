//! Scheduling priority. Hug UI runs alongside games: it asks for the CPU
//! after them, except for the sound, which must never wait (a late buffer is
//! a crackle in the recording).

/// Let other programs (a game) run first when they want the same CPU.
pub fn below_games() {
    #[cfg(windows)]
    // SAFETY: changes this process's own priority class.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS};
        if SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) == 0 {
            log::debug!("could not lower the process priority");
        }
    }
}

/// Run the calling thread ahead of everything else: for the sound mixer.
pub fn audio_thread() {
    #[cfg(windows)]
    // SAFETY: changes the calling thread's own priority.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
        if SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) == 0 {
            log::debug!("could not raise the audio thread's priority");
        }
    }
}
