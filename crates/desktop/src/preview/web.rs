//! The web view that a page of an agent's is shown in.
//!
//! It opens by itself, and an agent may have read anything before it wrote the
//! page, so nothing may come of looking at it: it reaches no network, no file
//! and nothing of the app's. The policy in the page has it load nothing. Where
//! it goes to is not in that, nor what WebKit does without asking it, as for
//! `preconnect` and WebRTC. The view is told of those itself.

use std::cell::Cell;
use std::path::Path;
use std::ptr::{NonNull, from_ref};

use block2::Block;
use gpui_kit::{App, NativeView, Window};
use objc2::ffi::{OBJC_ASSOCIATION_RETAIN, objc_setAssociatedObject};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject};
use objc2::{
    DefinedClass as _, MainThreadMarker, MainThreadOnly, class, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSWorkspace,
    NSWorkspaceOpenConfiguration,
};
use objc2_foundation::{NSArray, NSRect, NSSet, NSString, NSURL, ns_string};

#[link(name = "WebKit", kind = "framework")]
unsafe extern "C" {}

/// Where the text we give the view is, as WebKit has it.
const HERE: &str = "about:blank";

/// What WebKit is told of where a page wants to go.
const STAY: isize = 0;
const GO: isize = 1;

pub struct Web {
    shown: NativeView,
    view: Retained<AnyObject>,
    guard: Retained<Guard>,
    dark: Cell<Option<bool>>,
}

impl Web {
    /// None if this macOS has none that keeps a page cut off.
    pub fn new(window: &mut Window, cx: &mut App) -> Option<Self> {
        let guard = Guard::new(MainThreadMarker::new()?);
        // SAFETY: this is the main thread, and each is sent what WebKit
        // declares that it takes.
        let view: Retained<AnyObject> = unsafe {
            let set: Retained<AnyObject> = msg_send![class!(WKWebViewConfiguration), new];
            let more: Retained<AnyObject> = msg_send![&*set, preferences];
            // WebKit does not promise that it keeps these two.
            let there = set.class().responds_to(sel!(_setAllowedNetworkHosts:))
                && more.class().responds_to(sel!(_setPeerConnectionEnabled:));
            if !there {
                return None;
            }
            let _: () = msg_send![&*set, _setAllowedNetworkHosts: &*NSSet::<NSString>::new()];
            let _: () = msg_send![&*more, _setPeerConnectionEnabled: false];
            let forgets: Retained<AnyObject> =
                msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore];
            let _: () = msg_send![&*set, setWebsiteDataStore: &*forgets];
            let view: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
            let view: Retained<AnyObject> =
                msg_send![view, initWithFrame: NSRect::ZERO, configuration: &*set];
            let _: () = msg_send![&*view, setNavigationDelegate: &*guard];
            // WebKit does not keep it, and lets a page go anywhere without
            // one. The window can still have the view once this is dropped.
            static KEPT: u8 = 0;
            objc_setAssociatedObject(
                Retained::as_ptr(&view).cast_mut(),
                from_ref(&KEPT).cast(),
                Retained::as_ptr(&guard).cast_mut().cast(),
                OBJC_ASSOCIATION_RETAIN,
            );
            // A firm press on a link would load where it leads to.
            let _: () = msg_send![&*view, setAllowsLinkPreview: false];
            view
        };
        // SAFETY: a web view is an `NSView`, and this one is nowhere yet.
        let shown = unsafe { NativeView::new(NonNull::from(&*view).cast(), window, cx) }.ok()?;
        Some(Self {
            shown,
            view,
            guard,
            dark: Cell::default(),
        })
    }

    /// Show `page`, all of its HTML, from its beginning.
    pub fn load(&self, page: &str) {
        self.guard.ivars().set(true);
        let nowhere: Option<&NSURL> = None;
        // SAFETY: as in `new`.
        unsafe {
            let _: Option<Retained<AnyObject>> = msg_send![
                &*self.view,
                loadHTMLString: &*NSString::from_str(page),
                baseURL: nowhere,
            ];
        }
    }

    /// Have pages that come in both looks be dark or light, as the app is.
    pub fn look(&self, dark: bool) {
        if self.dark.replace(Some(dark)) == Some(dark) {
            return;
        }
        // SAFETY: AppKit has both for good, and a view takes any or none.
        unsafe {
            let look = NSAppearance::appearanceNamed(match dark {
                true => NSAppearanceNameDarkAqua,
                false => NSAppearanceNameAqua,
            });
            let _: () = msg_send![&*self.view, setAppearance: look.as_deref()];
        }
    }

    pub fn view(&self) -> NativeView {
        self.shown.clone()
    }
}

define_class!(
    /// Keeps the view at the page it was given. Whether that is still to come
    /// is what it holds.
    // SAFETY: `NSObject` asks nothing of what is made from it, and this is not
    // dropped in any way of its own.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<bool>]
    struct Guard;

    impl Guard {
        // SAFETY: this is how WebKit declares it.
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide(&self, _: &AnyObject, action: &AnyObject, decide: &Block<dyn Fn(isize)>) {
            // SAFETY: `action` is a `WKNavigationAction`, which has these.
            let (url, frame) = unsafe {
                let request: Retained<AnyObject> = msg_send![action, request];
                let url: Option<Retained<NSURL>> = msg_send![&*request, URL];
                let frame: Option<Retained<AnyObject>> = msg_send![action, targetFrame];
                let main = frame.map(|frame| -> bool { msg_send![&*frame, isMainFrame] });
                (url.and_then(|url| url.absoluteString()), main)
            };
            let url = url.map(|url| url.to_string()).unwrap_or_default();
            let given = frame == Some(true) && url == HERE && self.ivars().take();
            let may = given || stays(&url, frame);
            decide.call((if may { GO } else { STAY },));
        }
    }
);

impl Guard {
    fn new(main: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(Cell::new(false));
        // SAFETY: that is all `NSObject` needs.
        unsafe { msg_send![super(this), init] }
    }
}

/// Whether the page stays where it is if it goes to `url`: to a place in it, or
/// for a `frame` in it, that is not its main one, to nothing. None is a window
/// of its own.
fn stays(url: &str, frame: Option<bool>) -> bool {
    match frame {
        Some(true) => url
            .strip_prefix(HERE)
            .is_some_and(|rest| rest.starts_with('#')),
        Some(false) => url.starts_with("about:"),
        None => false,
    }
}

/// Open `file` in the user's browser. What opens HTML files may be an editor.
pub fn open(file: &Path, cx: &App) {
    let system = NSWorkspace::sharedWorkspace();
    let browser = NSURL::URLWithString(ns_string!("https://example.com"))
        .and_then(|page| system.URLForApplicationToOpenURL(&page));
    match browser.zip(NSURL::from_file_path(file)) {
        Some((browser, file)) => system
            .openURLs_withApplicationAtURL_configuration_completionHandler(
                &NSArray::from_retained_slice(&[file]),
                &browser,
                &NSWorkspaceOpenConfiguration::configuration(),
                None,
            ),
        None => cx.open_with_system(file),
    }
}

#[cfg(test)]
mod tests {
    use super::stays;

    #[test]
    fn a_page_goes_nowhere_but_to_places_in_it() {
        let (main, inner, new) = (Some(true), Some(false), None);
        assert!(stays("about:blank#plans", main));
        assert!(stays("about:srcdoc", inner));
        assert!(stays("about:blank", inner));
        for (url, frame) in [
            // It would be empty then.
            ("about:blank", main),
            ("about:blankets#a", main),
            ("https://example.com/#about:blank#", main),
            ("https://example.com", inner),
            ("file:///etc/hosts", inner),
            ("data:text/html,x", main),
            ("javascript:1", main),
            ("about:blank#plans", new),
            ("", main),
        ] {
            assert!(!stays(url, frame), "{url}");
        }
    }
}
