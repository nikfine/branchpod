/// On Windows `bp up` refuses to start services in the job of `cargo test`, which kills what is in
/// it. Only the innermost job counts, so this process enters a harmless one and `bp` inherits it.
#[cfg(windows)]
pub fn enter_harmless_job() {
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    static ENTERED: std::sync::Once = std::sync::Once::new();
    ENTERED.call_once(|| {
        // SAFETY: plain calls. The handle is left to the system, which closes it when this process
        // ends; a job without limits does nothing then.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            assert!(!job.is_null());
            assert!(AssignProcessToJobObject(job, GetCurrentProcess()) != 0);
        }
    });
}

#[cfg(not(windows))]
pub fn enter_harmless_job() {}
