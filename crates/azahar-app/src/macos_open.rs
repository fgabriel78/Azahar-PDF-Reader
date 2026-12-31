//! macOS "Open With" / double-click support.
//!
//! Finder does not pass documents on the command line: it sends an "open documents" Apple
//! Event that AppKit forwards to the application delegate's `application:openURLs:`. winit
//! owns the delegate (and panics if it is replaced) but does not implement that method, so
//! macOS reports that the app "cannot open files in the PDF document format".
//!
//! When `NSApplicationWillFinishLaunchingNotification` fires, winit's delegate exists and
//! launch-time documents have not been dispatched yet, so we add `application:openURLs:` to
//! the delegate's class at runtime. Opened paths are forwarded through the same channel the
//! single-instance server uses.

use std::cell::{OnceCell, RefCell};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSApplicationWillFinishLaunchingNotification,
    NSEventMask,
};
use objc2_foundation::{
    NSArray, NSDate, NSDefaultRunLoopMode, NSNotification, NSNotificationCenter, NSObject, NSURL,
};

struct Target {
    tx: Sender<Option<PathBuf>>,
    wake_ctx: Arc<Mutex<Option<egui::Context>>>,
}

thread_local! {
    static TARGET: RefCell<Option<Target>> = const { RefCell::new(None) };
    // NSNotificationCenter does not retain observers, so keep ours alive for the process.
    static OBSERVER: OnceCell<Retained<LaunchObserver>> = const { OnceCell::new() };
    // Launch documents gathered by `collect_launch_documents`; `None` until AppKit reports
    // either the documents or that the app was launched without any.
    static COLLECTED: RefCell<Option<Vec<PathBuf>>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AzaharLaunchCollector"]
    struct LaunchCollector;

    unsafe impl NSObjectProtocol for LaunchCollector {}

    unsafe impl NSApplicationDelegate for LaunchCollector {
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) {
            let paths: Vec<PathBuf> = urls.iter().filter_map(|u| u.to_file_path()).collect();
            COLLECTED.with(|c| c.borrow_mut().get_or_insert_with(Vec::new).extend(paths));
        }

        // Sent instead of `application:openURLs:` when launched without documents.
        #[unsafe(method(applicationShouldOpenUntitledFile:))]
        fn should_open_untitled(&self, _app: &NSApplication) -> bool {
            COLLECTED.with(|c| {
                c.borrow_mut().get_or_insert_with(Vec::new);
            });
            false
        }
    }
);

/// Return the documents Finder ("Open With", double-click) asked this process to open.
///
/// Used only by a process that will forward its documents to an already running instance
/// and exit without starting winit: it installs a throwaway app delegate and pumps AppKit
/// until the launch "open documents" event arrives (or `timeout` elapses).
pub fn collect_launch_documents(timeout: Duration) -> Vec<PathBuf> {
    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let app = NSApplication::sharedApplication(mtm);
    let collector: Retained<LaunchCollector> =
        unsafe { msg_send![LaunchCollector::alloc(mtm), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*collector)));
    app.finishLaunching();

    let deadline = Instant::now() + timeout;
    while COLLECTED.with(|c| c.borrow().is_none()) && Instant::now() < deadline {
        let until = NSDate::dateWithTimeIntervalSinceNow(0.05);
        // SAFETY: called on the main thread with a valid run loop mode.
        let event = unsafe {
            app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&until),
                NSDefaultRunLoopMode,
                true,
            )
        };
        if let Some(event) = event {
            app.sendEvent(&event);
        }
    }
    app.setDelegate(None);
    COLLECTED.with(|c| c.borrow_mut().take()).unwrap_or_default()
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "AzaharLaunchObserver"]
    struct LaunchObserver;

    impl LaunchObserver {
        #[unsafe(method(azaharWillFinishLaunching:))]
        fn will_finish_launching(&self, _notification: &NSNotification) {
            let app = NSApplication::sharedApplication(self.mtm());
            if let Some(delegate) = app.delegate() {
                let obj: &AnyObject = delegate.as_ref();
                add_open_urls_method(obj.class());
            }
        }
    }
);

fn add_open_urls_method(cls: &AnyClass) {
    let sel = sel!(application:openURLs:);
    if cls.responds_to(sel) {
        return;
    }
    type OpenUrlsFn = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut NSArray<NSURL>);
    let imp: OpenUrlsFn = open_urls;
    // SAFETY: `imp` matches the `v@:@@` signature of `application:openURLs:`, and adding a
    // method that the class does not implement yet is permitted at any time.
    unsafe {
        objc2::ffi::class_addMethod(
            cls as *const AnyClass as *mut AnyClass,
            sel,
            std::mem::transmute::<OpenUrlsFn, Imp>(imp),
            c"v@:@@".as_ptr(),
        );
    }
}

unsafe extern "C-unwind" fn open_urls(
    _this: *mut AnyObject,
    _cmd: Sel,
    _app: *mut AnyObject,
    urls: *mut NSArray<NSURL>,
) {
    // SAFETY: AppKit passes a valid NSArray<NSURL> for the duration of the call.
    let Some(urls) = (unsafe { urls.as_ref() }) else {
        return;
    };
    TARGET.with(|t| {
        let t = t.borrow();
        let Some(target) = t.as_ref() else { return };
        for url in urls.iter() {
            if let Some(path) = url.to_file_path() {
                let _ = target.tx.send(Some(path));
            }
        }
        let ctx = target.wake_ctx.lock().ok().and_then(|g| g.clone());
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    });
}

/// Must be called on the main thread before the eframe event loop starts.
pub fn install(tx: Sender<Option<PathBuf>>, wake_ctx: Arc<Mutex<Option<egui::Context>>>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    TARGET.with(|t| *t.borrow_mut() = Some(Target { tx, wake_ctx }));
    let observer: Retained<LaunchObserver> =
        unsafe { msg_send![LaunchObserver::alloc(mtm), init] };
    // SAFETY: the observer lives for the whole process (`OBSERVER`) and the selector matches
    // the method defined above.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
            &observer,
            sel!(azaharWillFinishLaunching:),
            Some(NSApplicationWillFinishLaunchingNotification),
            None,
        );
    }
    OBSERVER.with(|cell| {
        let _ = cell.set(observer);
    });
}
