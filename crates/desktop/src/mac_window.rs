//! ScreenCaptureKit belongs to the app, not the background copy that runs the
//! model. Only this process has the user's picker grant and Accessibility.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use runner_core::computer;
use runner_core::event::{Answer, Call};
use runner_core::picture::{MAX_FILE, Picture};
use serde_json::{Value, json};
use service::{ComputerUse, Service, WindowTurn};

unsafe extern "C" {
    fn ga_window_available() -> bool;
    fn ga_window_recording() -> bool;
    fn ga_window_accessibility() -> bool;
    fn ga_window_listening() -> bool;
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

pub struct Permissions {
    pub recording: bool,
    pub accessibility: bool,
    pub listening: bool,
}

pub fn permissions() -> Permissions {
    // SAFETY: the three preflight checks neither prompt nor open a session.
    unsafe {
        Permissions {
            recording: ga_window_recording(),
            accessibility: ga_window_accessibility(),
            listening: ga_window_listening(),
        }
    }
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
        let Some(window) = pick(service.clone(), control).await? else {
            return service
                .answer_window_request(&run, seq, &call, Answer::No)
                .await;
        };
        let serve =
            service.share_window(&run, seq, window.name(), control, |args| window.frame(args));
        return window.until_stopped(serve).await;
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

pub struct Window(*mut c_void, bool);

// macOS allows this app only one picker at a time. Never keep a share alive
// just to let Settings stop it.
static ACTIVE: Mutex<Weak<Window>> = Mutex::new(Weak::new());

pub fn restrict(limit: ComputerUse) {
    if let Some(window) = ACTIVE.lock().unwrap().upgrade()
        && limit.check(window.1).is_err()
    {
        // SAFETY: the Arc retains the window while the bridge marks it stopped.
        unsafe { ga_window_stop(window.0) };
    }
}

pub async fn pick(service: Service, control: bool) -> Result<Option<Arc<Window>>> {
    service.computer_use().check(control)?;
    let picked = tokio::task::spawn_blocking(move || Window::pick(control)).await??;
    let Some(window) = picked.map(Arc::new) else {
        return Ok(None);
    };
    *ACTIVE.lock().unwrap() = Arc::downgrade(&window);
    // Settings may have changed while the picker was up.
    service.computer_use().check(control)?;
    Ok(Some(window))
}

pub async fn test(service: Service) -> Result<bool> {
    let Some(window) = pick(service, false).await? else {
        return Ok(false);
    };
    window.frame(json!({"action":"view"})).await?;
    Ok(true)
}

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
            Ok((!window.is_null()).then(|| Self(window, control)))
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

    fn name(&self) -> String {
        // SAFETY: the handle is retained until this Window is dropped.
        unsafe { take(ga_window_name(self.0)) }
    }

    async fn frame(self: &Arc<Self>, args: Value) -> Result<Picture> {
        let window = self.clone();
        let bytes = tokio::task::spawn_blocking(move || window.step(args)).await??;
        let (picture, (width, height)) = Picture::make(bytes).await?;
        ensure!(
            (picture.image.width, picture.image.height) == (width, height),
            "The image size changed. Share a smaller window."
        );
        Ok(picture)
    }

    pub async fn send(
        self: Arc<Self>,
        service: Service,
        run: Option<String>,
        folder: Option<std::path::PathBuf>,
        model: String,
        message: runner_core::picture::Message,
    ) -> Result<String> {
        let frame = self.frame(json!({"action":"view"})).await?;
        // SAFETY: the handle remains retained through the first frame.
        ensure!(
            !unsafe { ga_window_stopped(self.0) },
            "Window sharing stopped."
        );
        let (run, session) = service
            .start_window(WindowTurn {
                run,
                folder,
                model,
                message,
                frame,
                app: self.name(),
                control: self.1,
            })
            .await?;
        // The composer can show the run now. Losing the connection ends
        // sharing and stops the run in the background process.
        tokio::spawn(async move {
            let _ = self
                .until_stopped(session.serve(|args| self.frame(args)))
                .await;
        });
        Ok(run)
    }

    async fn until_stopped(&self, serve: impl Future<Output = Result<()>>) -> Result<()> {
        let stopped = async {
            // SAFETY: the window stays retained during the poll.
            while !unsafe { ga_window_stopped(self.0) } {
                tokio::time::sleep(Duration::from_millis(75)).await;
            }
        };
        let result = tokio::select! {
            result = serve => result,
            () = stopped => Ok(()),
        };
        // SAFETY: also interrupt a blocking step still holding its own Arc.
        unsafe { ga_window_stop(self.0) };
        result
    }
}
