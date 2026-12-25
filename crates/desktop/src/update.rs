//! Only the window in a release bundle uses Sparkle. The background service
//! runs a copy of this binary outside the bundle, so it cannot link to it.

use gpui_kit::{App, Global};
use objc2::msg_send;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::AnyObject;
use objc2_foundation::{NSBundle, ns_string};

gpui_kit::actions!([CheckForUpdates]);

pub struct Updater(Retained<AnyObject>);

impl Global for Updater {}

pub fn init(cx: &mut App) {
    let app = NSBundle::mainBundle();
    if app
        .objectForInfoDictionaryKey(ns_string!("SUFeedURL"))
        .is_none()
    {
        return;
    }
    let Some(controller) = start(&app) else {
        eprintln!("Could not load the update checker.");
        return;
    };
    cx.set_global(Updater(controller));
    cx.on_action(|_: &CheckForUpdates, cx| {
        let controller = &*cx.global::<Updater>().0;
        // SAFETY: GPUI dispatches menu actions on the main thread. The
        // standard controller accepts a nil sender and owns its updater.
        unsafe {
            let updater: Retained<AnyObject> = msg_send![controller, updater];
            let ready: bool = msg_send![&*updater, canCheckForUpdates];
            if ready {
                let _: () = msg_send![controller, checkForUpdates: None::<&AnyObject>];
            }
        }
    });
}

fn start(app: &NSBundle) -> Option<Retained<AnyObject>> {
    let path = app
        .privateFrameworksPath()?
        .stringByAppendingPathComponent(ns_string!("Sparkle.framework"));
    let sparkle = NSBundle::bundleWithPath(&path)?;
    // SAFETY: load only the framework shipped in the app. Its standard
    // controller starts on the main thread and needs neither delegate.
    unsafe {
        if !sparkle.load() {
            return None;
        }
        let class = sparkle.classNamed(ns_string!("SPUStandardUpdaterController"))?;
        let controller: Allocated<AnyObject> = msg_send![class, alloc];
        Some(msg_send![controller,
            initWithUpdaterDelegate: None::<&AnyObject>,
            userDriverDelegate: None::<&AnyObject>
        ])
    }
}
