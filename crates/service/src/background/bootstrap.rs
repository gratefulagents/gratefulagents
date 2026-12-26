//! Commands inherit the helper's Mach bootstrap port. If its session goes
//! away, even an unsandboxed child can no longer ask macOS to resolve names.

#[cfg(target_os = "macos")]
pub(super) fn lost() -> bool {
    const TASK_BOOTSTRAP_PORT: i32 = 4;
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_get_special_port(task: u32, which: i32, port: *mut u32) -> i32;
        fn mach_port_deallocate(task: u32, port: u32) -> i32;
    }

    let mut port = 0;
    // SAFETY: this is our own task and the kernel writes one mach_port_t.
    // Ask for what a child would inherit, not libSystem's cached port name.
    unsafe {
        if task_get_special_port(mach_task_self_, TASK_BOOTSTRAP_PORT, &mut port) != 0 {
            // An inconclusive check is not a reason to restart.
            return false;
        }
        if matches!(port, 0 | u32::MAX) {
            return true; // MACH_PORT_NULL or MACH_PORT_DEAD
        }
        // The getter gave us one send right.
        mach_port_deallocate(mach_task_self_, port);
    }
    false
}

#[cfg(not(target_os = "macos"))]
pub(super) fn lost() -> bool {
    false
}
