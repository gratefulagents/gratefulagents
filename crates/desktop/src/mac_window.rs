//! ScreenCaptureKit belongs to the app, not the background copy that runs the
//! model. Only this process has the user's picker grant and Accessibility.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use runner_core::computer;
use runner_core::event::{Answer, Call};
use runner_core::picture::{MAX_FILE, Picture};
use serde_json::Value;
use service::Service;

unsafe extern "C" {
    fn ga_window_available() -> bool;
    fn ga_window_open(name: *const c_char, error: *mut *mut c_char) -> bool;
    fn ga_window_pick(control: bool, error: *mut *mut c_char) -> *mut c_void;
    fn ga_window_name(window: *mut c_void) -> *mut c_char;
    fn ga_window_stopped(window: *mut c_void) -> bool;
    fn ga_window_stop(window: *mut c_void);
    fn ga_window_close(window: *mut c_void);
    fn ga_window_step(
        window: *mut c_void,
        args: *const c_char,
        length: *mut usize,
        error: *mut *mut c_char,
    ) -> *mut u8;
    fn free(ptr: *mut c_void);
}

pub fn available() -> bool {
    // SAFETY: an availability check only. No prompts or capture.
    unsafe { ga_window_available() }
}

/// All strings returned by the bridge are owned, zero-terminated copies.
unsafe fn take(text: *mut c_char) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: the bridge uses strdup and gives us sole ownership.
    unsafe {
        let value = CStr::from_ptr(text).to_string_lossy().into_owned();
        free(text.cast());
        value
    }
}

pub async fn answer(
    service: Service,
    run: String,
    call: Call,
    seq: i64,
    control: bool,
) -> Result<()> {
    ensure!(available(), "Window sharing needs macOS 15.2 or later.");
    if call.name == computer::SHARE {
        service.check_window_request(&run, seq, &call).await?;
        return share(service, run, call, seq, control).await;
    }
    if call.name == computer::OPEN {
        let app = computer::app_name(&call)?.to_owned();
        service.check_window_request(&run, seq, &call).await?;
        if let Err(error) = open(app).await {
            service
                .answer_window_request(&run, seq, &call, Answer::No)
                .await?;
            return Err(error);
        }
    }
    service
        .answer_window_request(&run, seq, &call, Answer::Once)
        .await
}

async fn open(name: String) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let name = CString::new(name)?;
        let mut error = ptr::null_mut();
        // SAFETY: open copies the name before returning, and writes one error on failure.
        unsafe {
            ensure!(ga_window_open(name.as_ptr(), &mut error), "{}", take(error));
        }
        Ok(())
    })
    .await?
}

struct Window(*mut c_void);

// SAFETY: a retained session. The bridge serializes steps, dispatches UI to
// the main thread, and exposes an atomic stop flag to other threads.
unsafe impl Send for Window {}
unsafe impl Sync for Window {}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: only the last Arc releases the session, after any in-flight step.
        unsafe { ga_window_close(self.0) }
    }
}

impl Window {
    fn pick(control: bool) -> Result<Option<Self>> {
        let mut error = ptr::null_mut();
        // SAFETY: pick returns one retained session, cancellation, or a copied error.
        unsafe {
            let window = ga_window_pick(control, &mut error);
            if !error.is_null() {
                bail!("{}", take(error));
            }
            Ok((!window.is_null()).then(|| Self(window)))
        }
    }

    fn step(&self, args: Value) -> Result<Vec<u8>> {
        let args = CString::new(serde_json::to_vec(&args)?)?;
        let mut error = ptr::null_mut();
        let mut len = 0;
        // SAFETY: self retains the handle. A non-null result is a new allocation of len bytes.
        unsafe {
            let bytes = ga_window_step(self.0, args.as_ptr(), &mut len, &mut error);
            if bytes.is_null() {
                bail!("{}", take(error));
            }
            let data =
                (len as u64 <= MAX_FILE).then(|| std::slice::from_raw_parts(bytes, len).to_vec());
            free(bytes.cast());
            data.ok_or_else(|| anyhow::anyhow!("The window image was too large."))
        }
    }
}

async fn share(service: Service, run: String, call: Call, seq: i64, control: bool) -> Result<()> {
    let picked = tokio::task::spawn_blocking(move || Window::pick(control)).await??;
    let Some(picked) = picked else {
        return service
            .answer_window_request(&run, seq, &call, Answer::No)
            .await;
    };
    let window = Arc::new(picked);
    // SAFETY: the handle is live until after the connection is closed.
    let name = unsafe { take(ga_window_name(window.0)) };
    let serve = service.share_window(&run, seq, name, control, |args| {
        let window = window.clone();
        async move {
            let bytes = tokio::task::spawn_blocking(move || window.step(args)).await??;
            let (picture, (width, height)) = Picture::make(bytes).await?;
            ensure!(
                (picture.image.width, picture.image.height) == (width, height),
                "The image size changed. Share a smaller window."
            );
            Ok(picture)
        }
    });
    let stopped = async {
        // SAFETY: the window stays retained during the poll.
        while !unsafe { ga_window_stopped(window.0) } {
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
    };
    let result = tokio::select! {
        result = serve => result,
        () = stopped => Ok(()),
    };
    // SAFETY: also interrupt a blocking step still holding its own Arc.
    unsafe { ga_window_stop(window.0) };
    result
}
