#[cfg(target_os = "linux")]
mod linux {
    use std::{
        mem,
        sync::atomic::{AtomicBool, Ordering},
    };

    const NO_WAYLAND_DISPLAY: &str = "alvr-no-wayland";

    static EXIT_SIGNAL_RECEIVED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_exit_signal(_: libc::c_int) {
        if EXIT_SIGNAL_RECEIVED.swap(true, Ordering::Relaxed) {
            // _exit() is async-signal-safe, unlike std::process::exit()
            unsafe { libc::_exit(1) };
        }

        alvr_client_openxr::request_exit();
    }

    pub fn main() {
        unsafe {
            let mut action: libc::sigaction = mem::zeroed();
            action.sa_sigaction = on_exit_signal as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);

            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                if libc::sigaction(signal, &action, std::ptr::null_mut()) == -1 {
                    eprintln!(
                        "Cannot handle signal {signal}, it will not end the session cleanly: {}",
                        std::io::Error::last_os_error()
                    );
                }
            }
        }

        // Without a window system wgpu uses EGL's surfaceless platform, which supports the
        // renderer's pbuffer, unlike Mesa's Wayland platform. libwayland connects to "wayland-0"
        // when WAYLAND_DISPLAY is unset, so it is set to a socket that does not exist.
        // Safety: no other thread exists yet.
        unsafe {
            std::env::set_var("WAYLAND_DISPLAY", NO_WAYLAND_DISPLAY);
            std::env::remove_var("DISPLAY");
        }

        if let Err(e) = alvr_client_openxr::entry_point() {
            alvr_common::error!("{e:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("alvr_client_linux only runs on Linux");
    std::process::exit(1);
}
