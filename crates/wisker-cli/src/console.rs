//! Platform console setup. On Windows the console code page is switched to UTF-8 for
//! the lifetime of the process (so child output decodes cleanly) and restored on exit.

pub struct Console {
    #[cfg(windows)]
    saved: Option<(u32, u32)>,
}

impl Console {
    pub fn setup() -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Console::{GetConsoleCP, GetConsoleOutputCP, SetConsoleCP, SetConsoleOutputCP};
            const UTF8: u32 = 65001;
            // SAFETY: plain Win32 calls without pointers; failures are reported as 0.
            let saved = unsafe {
                let (input, output) = (GetConsoleCP(), GetConsoleOutputCP());
                if input != 0 && output != 0 && (input != UTF8 || output != UTF8) {
                    SetConsoleCP(UTF8);
                    SetConsoleOutputCP(UTF8);
                    Some((input, output))
                } else {
                    None
                }
            };
            Self { saved }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some((input, output)) = self.saved {
            use windows_sys::Win32::System::Console::{SetConsoleCP, SetConsoleOutputCP};
            // SAFETY: as above.
            unsafe {
                SetConsoleCP(input);
                SetConsoleOutputCP(output);
            }
        }
    }
}
